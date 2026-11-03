//! PostgreSQL 实现的记忆存储（Core 的 `MemoryStore` 端口）。
//!
//! 它曾经是一个"兼容适配器"：一头写 Core 的表、一头往 legacy 的 `kovi_bot_memories`
//! 投一份副本，并用 `MemoryManager` 的进程内锁串行化两边的清理。legacy 库退役后
//! 那些都拆掉了——**这里现在是唯一一份记忆存储**，作用域、向量、保留期全在 Core。

use super::embedding::{EmbeddingClient, cosine, vector_from_bytes, vector_to_bytes};
use super::identity_store::PostgresIdentityStore;
use super::owner_lock::{self, DurableOwner};
use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgPool, Postgres};
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;
use yunxi_core::{
    MAX_MEMORY_CONTENT_BYTES, MAX_MEMORY_IMPORTANCE, MAX_MEMORY_SUBJECT_BYTES, Memory, MemoryDraft,
    MemoryId, MemoryKind, MemoryQuery, MemoryScope, MemoryScopeKind, MemoryStore, MemoryStoreError,
    MemoryStoreFuture, MindSource, RetrievalPolicy, SEMANTIC_RETRIEVAL_POLICY, discovery_terms,
    latest_by_fact_key, lexical_terms, query_is_uninformative, select_memories,
};

/// 建表语句：**白名单与边界全部由 Core 拼出来**。
///
/// 这段 SQL 曾经逐字抄 Core 的 kind 列表与限额（审计 A9）：Core 加一种 `MemoryKind`，
/// 建表语句会安静地落后，症状是"新类别第一次写入被 CHECK 拒掉"——编译、clippy、单测都不报。
/// 现在拼写与数目都插值自 Core 的穷举表，文本层面不可能漂开。
///
/// 老库的约束只随建表生成一次（`CREATE TABLE IF NOT EXISTS`），所以库上**已有**的约束
/// 由 `every_core_memory_kind_and_boundary_value_is_accepted_by_the_schema` 逐条比对：
/// 加了新类别而没写迁移，那条用例会在真库上变红。
fn core_memory_table_ddl() -> String {
    let kinds = MemoryKind::ALL
        .iter()
        .map(|kind| format!("'{}'", kind.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let scope_kinds = MemoryScopeKind::ALL
        .iter()
        .map(|kind| format!("'{}'", kind.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"CREATE TABLE IF NOT EXISTS yunxi_memories (
                id UUID PRIMARY KEY,
                scope_kind TEXT NOT NULL CHECK (scope_kind IN ({scope_kinds})),
                scope_id UUID,
                kind TEXT NOT NULL CHECK (kind IN ({kinds})),
                content TEXT NOT NULL CHECK (octet_length(content) BETWEEN 1 AND {max_content}),
                importance SMALLINT NOT NULL CHECK (importance BETWEEN 0 AND {max_importance}),
                tags JSONB NOT NULL DEFAULT '[]'::jsonb,
                subject TEXT,
                -- 这条记忆从哪来。可空：历史行与手工改过的行都是 NULL = 未知，
                -- 不拿某一档冒充（见 `MemoryDraft::source`）。
                source TEXT,
                occurred_at TIMESTAMPTZ NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                CHECK ((scope_kind = '{global}' AND scope_id IS NULL) OR (scope_kind <> '{global}' AND scope_id IS NOT NULL))
            )"#,
        max_content = MAX_MEMORY_CONTENT_BYTES,
        max_importance = MAX_MEMORY_IMPORTANCE,
        global = MemoryScopeKind::Global.as_str(),
    )
}
/// 保留期只删**低于** Core 那条保护阈值的记忆。数值本身归 Core 定义
/// （`MEMORY_PROTECTED_IMPORTANCE`），这里只把它转成列类型。
fn protected_importance() -> i16 {
    i16::from(yunxi_core::MEMORY_PROTECTED_IMPORTANCE)
}

/// Keep a row under the `max_entries` runaway cap?
///
/// Rank is 1-based in importance-then-recency order. Protected rows
/// (`importance >= MEMORY_PROTECTED_IMPORTANCE`) stay even when they fall
/// past the cap — recency alone must not drop a standing requirement.
#[cfg(test)]
pub(crate) const fn keeps_under_capacity_cap(
    retention_rank: usize,
    importance: u8,
    max_entries: usize,
    protected: u8,
) -> bool {
    retention_rank <= max_entries || importance >= protected
}
/// Core 记忆向量表。与记忆明细分表：换模型时可以整表重算而不动记忆本身。
///
/// 主键是 `(memory_id, model)` 而不是 `memory_id`：legacy 那张表按主键只留一个模型，
/// 换模型时旧向量被就地覆盖，于是"回填到一半换模型"会让一半记忆的向量与另一半不同维，
/// 而且旧模型还能用的向量直接没了。Core 侧按模型分版本，读取侧只认当前模型的向量。
const EMBEDDING_TABLE: &str = "yunxi_memory_embeddings";

#[derive(Clone)]
pub(crate) struct PostgresMemoryStore {
    #[allow(dead_code)]
    identities: Arc<PostgresIdentityStore>,
    pool: PgPool,
    /// 召回用的嵌入客户端覆盖项，仅供测试注入进程内假服务。
    ///
    /// 生产一律走 `EmbeddingClient::from_config()`；留这个接缝是为了让"语义那一路
    /// 真的并进了召回结果"能在**整条 recall 路径**上被断言，而不是只测到 SQL 那半截。
    #[cfg(test)]
    embedding_override: Option<EmbeddingClient>,
}

impl PostgresMemoryStore {
    pub(crate) fn new(identities: Arc<PostgresIdentityStore>, pool: PgPool) -> Self {
        Self {
            identities,
            pool,
            #[cfg(test)]
            embedding_override: None,
        }
    }

    /// 用指定嵌入端点替掉配置里的那一个（测试用）。
    #[cfg(test)]
    pub(crate) fn with_embedding_endpoint(mut self, endpoint: &str, model: &str) -> Self {
        self.embedding_override = Some(EmbeddingClient::with_endpoint(endpoint, model));
        self
    }

    /// 召回时用的嵌入客户端：生产按配置，测试可注入。
    fn recall_embedding_client(&self) -> Option<EmbeddingClient> {
        #[cfg(test)]
        if let Some(client) = &self.embedding_override {
            return Some(client.clone());
        }
        EmbeddingClient::from_config()
    }

    /// Additive Core memory table. Legacy rows remain untouched during the
    /// migration; the table is ready for dual-read/dual-write rollout.
    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(&core_memory_table_ddl())
            .execute(&mut *transaction)
            .await?;
        // 附加式迁移（2026-09-17）：`subject` 是一类长期要求的稳定键。老库走
        // `ADD COLUMN IF NOT EXISTS`，新库在上面那张表里已经带上；两边**同一个形状**，
        // 所以部署顺序不敏感——先跑迁移还是先上新二进制都可以。
        for statement in [
            "ALTER TABLE yunxi_memories ADD COLUMN IF NOT EXISTS subject TEXT",
            // **长期强度最后被抬过的时刻。** 没有它，衰减只能拿 `created_at`
            // 当计时起点，而被强化过的老记忆会在下一次结算时按全部年龄一次性
            // 掉光——强化等于白做。
            //
            // 加列而不是建表：这是本表已有的做法（`subject` / `tags` 都这么来的），
            // `IF NOT EXISTS` + 可空默认值，对老行完全无破坏。
            "ALTER TABLE yunxi_memories ADD COLUMN IF NOT EXISTS strength_updated_at TIMESTAMPTZ",
            "ALTER TABLE yunxi_memories ADD COLUMN IF NOT EXISTS tags JSONB NOT NULL DEFAULT '[]'::jsonb",
            // **这条记忆从哪来。** 可空：老行没有这一项，NULL 表示"未知"，消费侧
            // 必须回退到最保守的那一档，不许当"用户明说"。同 `subject` 一样走
            // 附加式迁移，部署顺序不敏感。
            "ALTER TABLE yunxi_memories ADD COLUMN IF NOT EXISTS source TEXT",
        ] {
            query(statement).execute(&mut *transaction).await?;
        }
        // 约束用 pg_constraint 判存在再建（`ADD CONSTRAINT IF NOT EXISTS` Postgres 没有）。
        query(&format!(
            r#"
            DO $$
            BEGIN
                IF NOT EXISTS (
                    SELECT 1 FROM pg_constraint
                     WHERE conrelid = 'yunxi_memories'::regclass
                       AND conname = 'yunxi_memories_subject_check'
                ) THEN
                    -- `NOT VALID`：新写入照样校验，但**不在这里全表扫描**——
                    -- 启动路径上加一个要验证既有行的约束，等于把一次全表扫描塞进开机，
                    -- 大表上会阻塞启动与写入。历史行由 Rust 侧的收口和读取时的兜底负责
                    -- （见 `core_memory_from_row`）。
                    ALTER TABLE yunxi_memories
                        ADD CONSTRAINT yunxi_memories_subject_check
                        CHECK (subject IS NULL OR octet_length(subject) BETWEEN 1 AND {max_subject})
                        NOT VALID;
                END IF;
            END $$;
            "#,
            max_subject = MAX_MEMORY_SUBJECT_BYTES,
        ))
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_memories_scope_idx
             ON yunxi_memories (scope_kind, scope_id, occurred_at DESC)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_memories_retention_idx
             ON yunxi_memories (importance DESC, occurred_at DESC, created_at DESC, id DESC)",
        )
        .execute(&mut *transaction)
        .await?;
        // Core 的语义检索表：`kovi_bot_memory_embeddings` 是 legacy 库的一部分，
        // 随 `MemoryManager` 一起退役，所以向量必须有 Core 自己的一份，
        // 否则退役完召回就只剩词面（2026-09-16 用户口径 3）。
        query(&format!(
            r#"CREATE TABLE IF NOT EXISTS {EMBEDDING_TABLE} (
                memory_id UUID NOT NULL REFERENCES yunxi_memories(id) ON DELETE CASCADE,
                model TEXT NOT NULL,
                dim INTEGER NOT NULL CHECK (dim > 0),
                vector BYTEA NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (memory_id, model)
            )"#
        ))
        .execute(&mut *transaction)
        .await?;
        // 语义那一路按"当前模型 + 作用域内最近的 N 条"取向量：模型上的索引让
        // 换模型后旧向量不参与扫描，也保证回填只找缺当前模型向量的记忆。
        query(&format!(
            "CREATE INDEX IF NOT EXISTS yunxi_memory_embeddings_model_idx
             ON {EMBEDDING_TABLE} (model, memory_id)"
        ))
        .execute(&mut *transaction)
        .await?;
        // 召回账本（P0）：**必须在记忆表之后建**——它按 `memory_id` 外键级联删除，
        // 删除屏障由库保证。理由与字段含义见 `memory_recall_log` 的模块文档。
        query(&super::memory_recall_log::ddl())
            .execute(&mut *transaction)
            .await?;
        for statement in super::memory_recall_log::COLUMN_MIGRATIONS {
            query(statement).execute(&mut *transaction).await?;
        }
        for statement in super::memory_recall_log::INDEXES {
            query(statement).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Apply the same retention (and runaway-guard) policy to the canonical
    /// Core table that the legacy MemoryManager already applies to its cache.
    ///
    /// 去留由保留期决定：原始记忆是事实来源，让它自然老去，而不是数到第 N 条就删
    /// （那是"按一个数字遗忘"）。`max_entries` 退化为失控保护——正常永远不该触发，
    /// 触发了就打日志。Cleanup is quiet when nothing changed; the maintenance loop
    /// reports only actual removals.
    pub(crate) async fn cleanup(&self, now: DateTime<Utc>) -> Result<u64, MemoryStoreError> {
        let config = crate::config::get().memory().clone();
        self.cleanup_with_limits(now, config.retention_days(), config.max_entries())
            .await
    }

    pub(crate) async fn cleanup_with_limits(
        &self,
        now: DateTime<Utc>,
        retention_days: i64,
        max_entries: usize,
    ) -> Result<u64, MemoryStoreError> {
        if retention_days <= 0 || max_entries == 0 {
            return Err(MemoryStoreError::InvalidRequest {
                reason: "memory cleanup limits must be positive".to_owned(),
            });
        }
        // 召回账本自己有一条更短的保留期：它是训练数据，不是事实来源。
        // 清理失败只 WARN——维护轮不该因为记账表的清理而失败。
        let log_retention_days = crate::config::get().memory().recall_log_retention_days();
        if let Err(error) =
            super::memory_recall_log::prune(&self.pool, now, log_retention_days).await
        {
            kovi::log::warn!("召回账本清理失败（不影响记忆清理）: error={error}");
        }
        let max_entries =
            i64::try_from(max_entries).map_err(|_| MemoryStoreError::InvalidRequest {
                reason: "memory.max_entries exceeds PostgreSQL BIGINT".to_owned(),
            })?;
        let mut transaction = self.pool.begin().await.map_err(MemoryStoreError::storage)?;
        // Serialize global capacity cleanup with other bot processes.
        owner_lock::lock_memory_maintenance(&mut transaction)
            .await
            .map_err(MemoryStoreError::storage)?;
        // **先把这一段时间的衰减落到 `importance` 上，再按保留期删。**
        //
        // 顺序不能反：保留期那条判据是"低于保护线**且**太久没动"，而强度是
        // 会随时间自己掉的——不先落衰减就删，等于一条记忆永远停在入库那天的
        // 强度上，只有"出生时间"在推动它被删掉。
        //
        // **算式在 Core，不在这里。** 这条以前是 SQL 里的
        // `EXP(-ln2 × Δt / half_life)`：与 `decayed_strength` 逐字重复的第二个
        // owner，改一处就会让"读出来的强度"和"库里落的强度"走两条曲线。现在这里
        // 只做三件宿主该做的事——读出需要重算的行、调 Core 算、写回。
        self.settle_decayed_strength(&mut transaction, now).await?;
        let cutoff = now - chrono::Duration::days(retention_days);
        let expired = query(
            "DELETE FROM yunxi_memories
             WHERE occurred_at < $1 AND importance < $2",
        )
        .bind(cutoff)
        .bind(protected_importance())
        .execute(&mut *transaction)
        .await
        .map_err(MemoryStoreError::storage)?
        .rows_affected();
        // 容量保护：正常永远不该触发，触发了就吵一次。
        // 排序按重要性、再按新旧——不是按最近一条遗忘。保护档
        // （importance ≥ MEMORY_PROTECTED_IMPORTANCE）即使排到上限之外也不删：
        // 那是长期要求/档案，条数失控时先砍未保护的对话行。
        let capped = query(
            r#"
            WITH ranked AS (
                SELECT id, importance,
                       ROW_NUMBER() OVER (
                           ORDER BY importance DESC, occurred_at DESC,
                                    created_at DESC, id DESC
                       ) AS retention_rank
                FROM yunxi_memories
            ), evictable AS (
                SELECT id FROM ranked
                WHERE retention_rank > $1 AND importance < $2
            )
            DELETE FROM yunxi_memories AS memory
            USING evictable
            WHERE memory.id = evictable.id
            "#,
        )
        .bind(max_entries)
        .bind(protected_importance())
        .execute(&mut *transaction)
        .await
        .map_err(MemoryStoreError::storage)?
        .rows_affected();
        if capped > 0 {
            println!(
                "[WARN] Yunxi Core 记忆条数超过失控保护阈值 {max_entries}，按重要性淘汰 {capped} 条——\
                 正常情况不该走到这里，请检查写入速率"
            );
        }
        transaction
            .commit()
            .await
            .map_err(MemoryStoreError::storage)?;
        Ok(expired + capped)
    }

    /// **一批最多重算多少条记忆的强度。**
    ///
    /// 排序取 `strength_updated_at` 最早的那些，保证没有一条会被饿死；每批处理完
    /// 会把落过的行的时间戳推到 `now`，它们因此移到队尾——所以下一批读的是**另一
    /// 批行**，不会原地打转。
    const STRENGTH_SETTLE_BATCH: usize = 5_000;

    /// **一次维护最多跑几批。**
    ///
    /// 8 批 = 4 万行上限：够覆盖线上真实量级（配置上限 5 万，实际远小），又给这一轮
    /// 维护一个明确的天花板——维护是每天一轮的后台任务，不该出现"跑不完就不结束"。
    /// 没扫完的下一轮继续（排序保证最老的先被处理）。
    const STRENGTH_SETTLE_BATCHES: usize = 8;

    /// **把这一段时间的衰减落到 `importance` 上**（算式在 Core）。
    ///
    /// 宿主在这里只做 I/O：读出这一批需要重算的行、调
    /// [`yunxi_core::decayed_strength`] 算、写回。以前这条算式是 SQL 里的一份
    /// 副本（`EXP(-ln2 × Δt / half_life)`），与 Core 那份是两个 owner——漂开之后
    /// "读出来的强度"和"库里落的强度"会走两条曲线，而这件事在界面上看起来只是
    /// "她忘得有点快"。
    ///
    /// 只碰**低于保护线**的那些：保护线以上是"永远不该忘"，Core 的
    /// `decayed_strength` 对它们原样返回，这里就不必读进来。
    async fn settle_decayed_strength(
        &self,
        transaction: &mut sqlx_core::transaction::Transaction<'_, Postgres>,
        now: DateTime<Utc>,
    ) -> Result<u64, MemoryStoreError> {
        // 一轮多批：单批有上限，整体也有上限。中途没进展就停——那说明这一批读到的
        // 行都不需要重算（`decayed_strength` 原样返回），再读一次还是同一批。
        let mut settled_total = 0_u64;
        for _ in 0..Self::STRENGTH_SETTLE_BATCHES {
            let (read, settled) = self.settle_decayed_strength_batch(transaction, now).await?;
            settled_total += settled;
            if read < Self::STRENGTH_SETTLE_BATCH || settled == 0 {
                break;
            }
        }
        Ok(settled_total)
    }

    /// 一批：读出最老的那些、按 Core 的算式算、写回。返回（读了几行，写了几行）。
    async fn settle_decayed_strength_batch(
        &self,
        transaction: &mut sqlx_core::transaction::Transaction<'_, Postgres>,
        now: DateTime<Utc>,
    ) -> Result<(usize, u64), MemoryStoreError> {
        let tuning = yunxi_core::TraceTuning::default();
        let rows = query(
            "SELECT id, importance, COALESCE(strength_updated_at, created_at) AS baseline
             FROM yunxi_memories
             WHERE importance > 0 AND importance < $1
             ORDER BY baseline ASC
             LIMIT $2",
        )
        .bind(protected_importance())
        .bind(i64::try_from(Self::STRENGTH_SETTLE_BATCH).unwrap_or(i64::MAX))
        .fetch_all(&mut **transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        let read = rows.len();
        let mut ids = Vec::with_capacity(read);
        let mut importances = Vec::with_capacity(read);
        for row in rows {
            let baseline: DateTime<Utc> =
                row.try_get("baseline").map_err(MemoryStoreError::storage)?;
            let importance = u8::try_from(
                row.try_get::<i16, _>("importance")
                    .map_err(MemoryStoreError::storage)?
                    .max(0),
            )
            .unwrap_or(u8::MAX);
            let elapsed = now
                .signed_duration_since(baseline)
                .to_std()
                .unwrap_or_default();
            let decayed = yunxi_core::decayed_strength(importance, elapsed, tuning);
            // 没变的不写：一次维护不该把整张表都标成"刚动过"。
            if decayed == importance {
                continue;
            }
            ids.push(
                row.try_get::<uuid::Uuid, _>("id")
                    .map_err(MemoryStoreError::storage)?,
            );
            importances.push(i16::from(decayed));
        }
        if ids.is_empty() {
            return Ok((read, 0));
        }
        let settled = ids.len() as u64;
        query(
            "UPDATE yunxi_memories AS memory
             SET importance = settled.importance, strength_updated_at = $3
             FROM UNNEST($1::uuid[], $2::smallint[]) AS settled(id, importance)
             WHERE memory.id = settled.id",
        )
        .bind(&ids)
        .bind(&importances)
        .bind(now)
        .execute(&mut **transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        Ok((read, settled))
    }

    /// 强化一条已有记忆：先把这一段时间的衰减落下来，再抬一档。
    ///
    /// 两步的顺序有讲究：**先衰减、再强化**。反过来的话，一条放了半年的记忆
    /// 会在被抬起来之后立刻按全部年龄掉一次，强化等于白做。
    ///
    /// **算式在 Core，不在这里。** 这条以前把 `decayed_strength` 与
    /// `reinforced_strength` 各在 SQL 里重写了一遍（连同"保护线以上不衰减"
    /// 那条判据）——两份实现就是两条会分叉的曲线，而分叉的表现只是"她有时忘得
    /// 比该忘的快一点"。现在这里只做三件事：读出这一行、调 Core 的两个函数、
    /// 写回。
    ///
    /// 三个时刻的语义见 [`yunxi_core::decayed_strength`] 与 `MemoryStore::reinforce`
    /// 的文档：衰减一律按 `strength_updated_at` 算（缺失时回退 `created_at`），
    /// 绝不用 `occurred_at` 顶替。
    ///
    /// 作用域一起进 WHERE：`id` 是全局唯一的，但带上作用域能让"抬错人的记忆"
    /// 在 SQL 层面就不可能——那是 `MemoryStore` 端口的契约。
    ///
    /// # 代价（实测）
    ///
    /// "读一行 → Core 算 → 写回"比原来那条 SQL 多一次往返与一个事务。2026-09-17
    /// 在本机 PostgreSQL 18 上用 200 次强化实测（同一张表、同一批 fixture）：
    ///
    /// | 实现 | p50 | 平均 |
    /// |---|---|---|
    /// | 单条 SQL（算式在 SQL 里那份） | 222–248 µs | 243–290 µs |
    /// | 现在（读—算—写） | 347–351 µs | 376–414 µs |
    ///
    /// 即每次强化约 **+110 µs**。这条路只在"已经升格过的痕迹又出现"时走，而且
    /// 与它换来的东西（算式只有一个 owner）相比，这点开销在一次模型调用（数百
    /// 毫秒）面前可以忽略。真要省这一次往返，唯一的办法是把 `decayed_strength`
    /// 再写进 SQL——那正是这条改动要消掉的第二份算式。
    pub(crate) async fn reinforce(
        &self,
        scope: MemoryScope,
        id: MemoryId,
        gain: u8,
    ) -> Result<bool, MemoryStoreError> {
        let (scope_kind, scope_id) = super::schema::scope_parts(scope);
        let now = Utc::now();
        let mut transaction = self.pool.begin().await.map_err(MemoryStoreError::storage)?;
        let row = query(
            "SELECT importance, COALESCE(strength_updated_at, created_at) AS baseline
             FROM yunxi_memories
             WHERE id = $1 AND scope_kind = $2
               AND scope_id IS NOT DISTINCT FROM $3
             FOR UPDATE",
        )
        .bind(id.into_uuid())
        .bind(scope_kind)
        .bind(scope_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        let Some(row) = row else {
            // 作用域对不上（或这条已经被删）：端口契约要求如实返回"没抬到"。
            transaction
                .commit()
                .await
                .map_err(MemoryStoreError::storage)?;
            return Ok(false);
        };
        let importance = u8::try_from(
            row.try_get::<i16, _>("importance")
                .map_err(MemoryStoreError::storage)?
                .clamp(0, i16::from(yunxi_core::MAX_MEMORY_IMPORTANCE)),
        )
        .unwrap_or(0);
        let baseline: DateTime<Utc> = row.try_get("baseline").map_err(MemoryStoreError::storage)?;
        let elapsed = now
            .signed_duration_since(baseline)
            .to_std()
            .unwrap_or_default();
        let decayed =
            yunxi_core::decayed_strength(importance, elapsed, yunxi_core::TraceTuning::default());
        let raised = yunxi_core::reinforced_strength(decayed, gain);
        query(
            "UPDATE yunxi_memories
             SET importance = $2, strength_updated_at = $3
             WHERE id = $1",
        )
        .bind(id.into_uuid())
        .bind(i16::from(raised))
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        transaction
            .commit()
            .await
            .map_err(MemoryStoreError::storage)?;
        Ok(true)
    }

    /// **记忆总数**（Core 的表）。
    ///
    /// 健康检查用它做"超过配置上限了吗"的判据。legacy 那套数的是内存快照，
    /// 而真相在库里。
    pub(crate) async fn memory_count(&self) -> anyhow::Result<u64> {
        let count: i64 = sqlx_core::query_scalar::query_scalar::<Postgres, i64>(
            "SELECT COUNT(*) FROM yunxi_memories",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(u64::try_from(count.max(0)).unwrap_or(u64::MAX))
    }

    /// 记忆库占用的磁盘字节（表 + 索引 + TOAST）。
    ///
    /// 算上向量表：它按 `(记忆, 模型)` 存，换一次模型就多一整份，是这张库最容易
    /// 悄悄长大的一部分——容量看板不该漏掉它。
    pub(crate) async fn storage_size_bytes(&self) -> u64 {
        let size = sqlx_core::query_scalar::query_scalar::<Postgres, i64>(
            "SELECT pg_total_relation_size('yunxi_memories')
                  + COALESCE(pg_total_relation_size('yunxi_memory_embeddings'), 0)",
        )
        .fetch_one(&self.pool)
        .await;
        match size {
            Ok(size) => u64::try_from(size).unwrap_or(0),
            Err(error) => {
                kovi::log::warn!("读取 Core 记忆库容量失败: {error}");
                0
            }
        }
    }

    /// 回填缺失的记忆向量：一次最多 `embedding_backfill_batch` 条。
    ///
    /// 为什么必须有：向量是语义检索上线**之后**才有的，既有记忆一条都没有向量。
    /// 不回填的话，语义那一路只能看见新记忆——那等于"回忆起什么取决于她记下它的
    /// 时间"，是最难发现的一类静默偏差。迁移进 Core 的 3600 多条历史记忆尤其如此。
    ///
    /// 三条"什么也没做"的路径都留痕：真机上排查"回填为什么停在某个数字"时，
    /// 静默早返回只能靠猜。
    pub(crate) async fn backfill_embeddings(&self) -> anyhow::Result<usize> {
        let Some(client) = EmbeddingClient::from_config() else {
            warn!("记忆向量回填跳过：嵌入未启用或未配置端点");
            return Ok(0);
        };
        let batch = crate::config::get().memory().embedding_backfill_batch() as i64;
        let model = client.model().to_string();
        // 只挑"这条记忆还没有当前模型的向量"的，换模型后自然重算。
        let rows = query(&format!(
            r#"
            SELECT memory.id, memory.content
            FROM yunxi_memories AS memory
            LEFT JOIN {EMBEDDING_TABLE} AS embedding
              ON embedding.memory_id = memory.id AND embedding.model = $2
            WHERE embedding.memory_id IS NULL
              AND memory.content <> ''
            ORDER BY memory.occurred_at DESC, memory.id DESC
            LIMIT $1
            "#
        ))
        .bind(batch)
        .bind(&model)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| anyhow::anyhow!("查询待回填记忆失败: {error}"))?;
        // 每轮报一次候选数：这个数字"该有却没有"时，一眼就能看出来。
        println!(
            "[INFO] 记忆向量回填：本轮候选 {} 条（模型 {}）",
            rows.len(),
            model
        );
        if rows.is_empty() {
            return Ok(0);
        }
        let items: Vec<(Uuid, String)> = rows
            .iter()
            .map(|row| {
                Ok((
                    row.try_get::<Uuid, _>("id")?,
                    row.try_get::<String, _>("content")?,
                ))
            })
            .collect::<Result<Vec<_>, sqlx_core::error::Error>>()
            .map_err(|error| anyhow::anyhow!("解读待回填记忆失败: {error}"))?;
        let texts: Vec<String> = items.iter().map(|(_, content)| content.clone()).collect();
        let vectors = client.embed(&texts, false).await?;
        if vectors.len() != items.len() {
            return Err(anyhow::anyhow!(
                "回填：请求 {} 段却拿到 {} 条向量",
                items.len(),
                vectors.len()
            ));
        }
        let saved = self
            .save_memory_embeddings(&model, &items, &vectors)
            .await?;
        info!("记忆向量回填 {saved} 条（模型 {model}）");
        Ok(saved)
    }

    /// 写入记忆向量。同一 `(记忆, 模型)` 冲突就更新——换了模型重算时走这条路。
    async fn save_memory_embeddings(
        &self,
        model: &str,
        items: &[(Uuid, String)],
        vectors: &[Vec<f32>],
    ) -> anyhow::Result<usize> {
        let mut transaction = self.pool.begin().await?;
        let mut saved = 0_usize;
        for ((memory_id, _), vector) in items.iter().zip(vectors.iter()) {
            if vector.is_empty() {
                continue;
            }
            let bytes = vector_to_bytes(vector);
            // `INSERT ... SELECT ... WHERE EXISTS` 不是防御性编程：SELECT 与 INSERT
            // 之间那条记忆可能被并发的保留期清理删掉——真机上就是这么撞上外键的。
            // 用 EXISTS 把它变成"跳过这条"，而不是让整批回填失败。
            let affected = query(&format!(
                r#"
                INSERT INTO {EMBEDDING_TABLE} (memory_id, model, dim, vector, updated_at)
                SELECT $1, $2, $3, $4, NOW()
                WHERE EXISTS (SELECT 1 FROM yunxi_memories WHERE id = $1)
                ON CONFLICT (memory_id, model) DO UPDATE
                SET dim = EXCLUDED.dim,
                    vector = EXCLUDED.vector,
                    updated_at = NOW()
                "#
            ))
            .bind(memory_id)
            .bind(model)
            .bind(i32::try_from(vector.len()).unwrap_or(i32::MAX))
            .bind(&bytes)
            .execute(&mut *transaction)
            .await
            .map_err(|error| anyhow::anyhow!("写入记忆向量失败（{memory_id}）: {error}"))?
            .rows_affected();
            if affected == 0 {
                // 这条记忆在我们编码期间消失了，跳过即可——它已经不存在，没有向量也无所谓。
                continue;
            }
            saved += 1;
        }
        transaction.commit().await?;
        Ok(saved)
    }

    async fn write_core_memory(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        id: MemoryId,
        draft: &MemoryDraft,
    ) -> Result<(), MemoryStoreError> {
        let (scope_kind, scope_id) = crate::yunxi::schema::scope_parts(draft.scope());
        let tags = serde_json::to_value(draft.tags()).map_err(|error| {
            MemoryStoreError::InvalidRequest {
                reason: error.to_string(),
            }
        })?;
        query(
            "INSERT INTO yunxi_memories
                (id, scope_kind, scope_id, kind, content, importance, tags, subject, source, occurred_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.into_uuid())
        .bind(scope_kind)
        .bind(scope_id)
        .bind(draft.kind().as_str())
        .bind(draft.content())
        .bind(i16::from(draft.importance()))
        .bind(tags)
        .bind(draft.subject())
        .bind(draft.source().map(MindSource::as_str))
        .bind(draft.occurred_at())
        .execute(&mut **transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        Ok(())
    }

    /// 读 Core 的候选记忆：词面那一路 + **语义那一路**。
    ///
    /// 两条路都必须进候选，缺一条就会出现"某类记忆永远召不回"：
    /// - 词面路（`UNION` 的两支：按时间取一批、按重要度取一批）保证 SQL 里也能命中；
    /// - 语义路（`EMBEDDING_TABLE`）补上**词面完全不重叠但语义相关**的记忆——
    ///   那条正是独立于 legacy 保留 embedding 检索的理由（2026-09-16 口径 3）。
    ///
    /// 语义那一路是**加分项不是必需项**：嵌入没开、服务挂了、超时、维度不一致，
    /// 一律退回纯词面结果，绝不让主链路因为一个新依赖而失灵。候选集始终有界
    /// （`semantic_candidate_limit` 条），免得暴力余弦把整表拉进内存。
    ///
    /// 读到的候选与**这一轮算出的语义分数**一起返回。两者必须一起流动：候选集与排序
    /// 是同一件事的两半——只并进候选、排序却按重要度排，那"语义相关但不重要"的记忆
    /// 会被排在 `limit` 之后、等于没进来。分数只在这一趟算得出来（要编码查询向量 +
    /// 遍历候选向量），所以排序必须用这一份，不能在别处再算一遍（那是两倍嵌入开销，
    /// 还可能算出不同结果）。
    ///
    /// `backfill_to` 是候选的**下限**：不足这个条数时由 `backfill_recall_pool` 补满。
    /// 为什么需要它：**主路径的召回不是问答式检索**，而是"给我一批关于这个人的稳定
    /// 背景"（`limit = 32` 就是所需的背景预算）。一旦按查询词筛，候选会大幅缩小——
    /// 生产实测三个真实查询分别只剩 9 / 15 / 2 条（对照基线 32 条），那是**损失**而不是
    /// 改进。所以按相关性取到的候选不足时，用最近记忆补满，既拿到"语义相关的那几条"，
    /// 又保住"背景管够"。
    async fn read_core_memories(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        query_input: &MemoryQuery,
        embedding: Option<&EmbeddingClient>,
        backfill_to: usize,
        lexical_match: bool,
    ) -> Result<RecalledCandidates, MemoryStoreError> {
        let (scope_kind, scope_id) = crate::yunxi::schema::scope_parts(query_input.scope());
        let minimum = i16::from(query_input.min_importance().unwrap_or(0));
        // 类别过滤在**每一条**取数分支上都要应用（词面两支、语义那支、以及下面的补满），
        // 否则档案查询会被普通记忆稀释——那不是"少了几条"，是把别的类别当成档案注进去。
        let query_kinds: Vec<String> = query_input
            .kinds()
            .iter()
            .map(|kind| kind.as_str().to_owned())
            .collect();
        let require_subject = query_input.requires_subject();
        // Read a bounded candidate window before ranking. Fetching only the
        // requested number here lets recency in SQL hide an older, more
        // relevant memory from the merged candidate set.
        let search_text = normalize_search_text(query_input.text());
        // Semantic ranking leaves the full-query needle empty so recency /
        // importance stay windows (not STRPOS). Coverage still needs
        // distinctive tokens — emptying `$5` too is why planted facts never
        // entered the candidate pool. Use discovery terms, not CJK bigrams:
        // bigrams of「差一点」include「一点」.
        let (lexical_text, search_terms) = recall_lexical_probe(&search_text, lexical_match);
        let limits = candidate_limits(query_input.limit());
        let lexical_limit = i64::try_from(limits.lexical).unwrap_or(128);
        let total_limit = i64::try_from(limits.total).unwrap_or(384);

        // 语义候选在主查询之前算好：它要先把查询文本编码一次，然后只把命中的 id 传进
        // SQL。这样余弦相似度仍然只算一次、内存里只留 id；同时语义命中的记忆**不受**
        // 作用域候选窗口的排序影响，稳定的 id 顺序保留下来当排序信号。
        //
        // Embedding failure is fail-soft: the IDF reranker still ranks the
        // lexical/recency window. A sidecar outage must not fail the turn.
        let semantic = match embedding {
            Some(client) => {
                match self
                    .semantic_candidates(
                        transaction,
                        client,
                        query_input.scope(),
                        &search_text,
                        minimum,
                        limits.semantic,
                    )
                    .await
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        kovi::log::warn!("嵌入召回失败，改走信息量排序（不影响本轮）: {error}");
                        Vec::new()
                    }
                }
            }
            None => Vec::new(),
        };
        // 名次（用于词面过滤时"已过阈值"的判定）与相似度（用于排序）出自同一趟计算。
        let semantic_rank: std::collections::HashMap<Uuid, i32> = semantic
            .iter()
            .enumerate()
            .map(|(rank, (id, _))| (*id, i32::try_from(rank).unwrap_or(i32::MAX)))
            .collect();
        let semantic_scores: std::collections::HashMap<Uuid, f32> = semantic.into_iter().collect();

        let semantic_ids: Vec<Uuid> = semantic_rank.keys().copied().collect();
        let speaker_tags: Vec<String> = query_input
            .speakers()
            .iter()
            .map(|person_id| yunxi_core::speaker_tag(*person_id))
            .collect();
        let rows = query(RECALL_CANDIDATES_SQL)
            .bind(scope_kind)
            .bind(scope_id)
            .bind(minimum)
            .bind(&lexical_text)
            .bind(search_terms)
            .bind(lexical_limit)
            .bind(semantic_ids)
            .bind(total_limit)
            .bind(query_kinds)
            .bind(require_subject)
            .bind(speaker_tags)
            .fetch_all(&mut **transaction)
            .await
            .map_err(MemoryStoreError::storage)?;

        let memories = rows
            .into_iter()
            .map(|row| core_memory_from_row(&row, query_input.scope()))
            .collect::<Result<Vec<_>, _>>()?;
        // 词面过滤保持原样：语义候选是**已经过相似度阈值**的，所以这里只对词面候选
        // 要求命中（含标签），不对整体再滤一次，否则语义命中的记忆会被这条滤掉。
        // Semantic ranking skips this filter: STRPOS on「一点」is the production bug.
        let mut memories: Vec<Memory> = memories
            .into_iter()
            .filter(|memory| {
                !lexical_match
                    || search_text.is_empty()
                    || semantic_rank.contains_key(&memory.id().into_uuid())
                    || memory_matches_text(memory, &search_text)
            })
            .collect();
        if memories.len() < backfill_to {
            self.backfill_recall_pool(
                transaction,
                query_input,
                minimum,
                backfill_to,
                &mut memories,
            )
            .await?;
        }
        Ok(RecalledCandidates {
            memories,
            semantic_scores,
        })
    }

    /// 把候选补满到 `target` 条：按"最近 + 重要"取，跳过已在池里的。
    ///
    /// 刻意**不查向量**：这一步要的是"稳定背景"，不是相关性——背景本来就是"她记得的
    /// 关于这个人的事"，按时间与重要度取最合适，也省掉一次嵌入调用。
    async fn backfill_recall_pool(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        query_input: &MemoryQuery,
        minimum_importance: i16,
        target: usize,
        memories: &mut Vec<Memory>,
    ) -> Result<(), MemoryStoreError> {
        if memories.len() >= target {
            return Ok(());
        }
        let (scope_kind, scope_id) = crate::yunxi::schema::scope_parts(query_input.scope());
        let have: std::collections::HashSet<Uuid> =
            memories.iter().map(|m| m.id().into_uuid()).collect();
        let rows = query(
            "SELECT id, kind, content, importance, tags, subject, source, occurred_at, created_at
             FROM yunxi_memories
             WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
               AND importance >= $3
               AND (cardinality($5::text[]) = 0 OR kind = ANY($5::text[]))
               AND (NOT $6::boolean OR subject IS NOT NULL)
             ORDER BY occurred_at DESC, id DESC
             LIMIT $4",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(minimum_importance)
        .bind(i64::try_from(target.saturating_mul(2)).unwrap_or(256))
        .bind(
            query_input
                .kinds()
                .iter()
                .map(|kind| kind.as_str().to_owned())
                .collect::<Vec<String>>(),
        )
        .bind(query_input.requires_subject())
        .fetch_all(&mut **transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        for row in rows {
            if memories.len() >= target {
                break;
            }
            let memory = core_memory_from_row(&row, query_input.scope())?;
            if have.contains(&memory.id().into_uuid()) {
                continue;
            }
            memories.push(memory);
        }
        Ok(())
    }

    /// 语义那一路的候选 id：把作用域内的向量取出来算余弦，返回**按相似度降序**的
    /// 记忆 id（相似度相同按 id 排，保证结果确定）。低于阈值的直接不返回——
    /// 语义检索总会给出 top-K，而无关记忆插进候选会让召回**变差**。
    ///
    /// 跑在与词面查询同一个事务里：两条路看到的是同一份数据，避免"读词面时那条记忆
    /// 还在、读向量时已经被清理"的中间态。
    async fn semantic_candidates(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        client: &EmbeddingClient,
        scope: MemoryScope,
        search_text: &str,
        minimum_importance: i16,
        limit: usize,
    ) -> Result<Vec<(Uuid, f32)>, MemoryStoreError> {
        if search_text.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let (scope_kind, scope_id) = crate::yunxi::schema::scope_parts(scope);
        // 候选集必须有界：余弦要先把向量读进进程（512 维 f32 约 2KB/条），
        // 而 `max_entries` 默认允许 5 万条。取最近的一批，量级与 legacy 那套一致。
        let candidates = i64::try_from(limit.saturating_mul(50).clamp(500, 2_000)).unwrap_or(2_000);
        let rows = query(&format!(
            r#"
            SELECT embedding.memory_id, embedding.vector
            FROM {EMBEDDING_TABLE} AS embedding
            JOIN yunxi_memories AS memory ON memory.id = embedding.memory_id
            WHERE memory.scope_kind = $1
              AND memory.scope_id IS NOT DISTINCT FROM $2
              AND memory.importance >= $3
              AND embedding.model = $4
            ORDER BY memory.occurred_at DESC, memory.id DESC
            LIMIT $5
            "#
        ))
        .bind(scope_kind)
        .bind(scope_id)
        .bind(minimum_importance)
        .bind(client.model())
        .bind(candidates)
        .fetch_all(&mut **transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let query_vector = client
            .embed(std::slice::from_ref(&search_text.to_string()), true)
            .await
            .map_err(|error| MemoryStoreError::InvalidRequest {
                reason: format!("嵌入服务不可用: {error}"),
            })?
            .into_iter()
            .next()
            .ok_or_else(|| MemoryStoreError::InvalidRequest {
                reason: "嵌入服务没有返回查询向量".to_owned(),
            })?;
        let threshold = crate::config::get().memory().embedding_min_similarity();
        // 维度不一致（换过模型、落库时被截断）的向量必须挑出来说一声：`cosine` 对
        // 长度不同的输入返回 0.0，于是这些记忆只是"永远排不上"，从检索结果里静默消失。
        let mut dimension_mismatches = 0_usize;
        let scored: Vec<(Uuid, f32)> = rows
            .iter()
            .filter_map(|row| {
                let memory_id: Uuid = row.try_get("memory_id").ok()?;
                let bytes: Vec<u8> = row.try_get("vector").ok()?;
                let vector = vector_from_bytes(&bytes)?;
                if vector.len() != query_vector.len() {
                    dimension_mismatches += 1;
                    return None;
                }
                let similarity = cosine(&query_vector, &vector);
                (similarity >= threshold).then_some((memory_id, similarity))
            })
            .collect();
        if dimension_mismatches > 0 {
            eprintln!(
                "[WARN] 有 {dimension_mismatches} 条记忆的向量维度与当前模型（{}，{} 维）不一致，\
                 这些记忆暂时无法被语义召回；换过模型的话需要重算向量",
                client.model(),
                query_vector.len()
            );
        }
        Ok(top_semantic_candidates(scored, limit))
    }
}

/// 把一行 `yunxi_memories` 还原成 Core 的 `Memory`。
///
/// 内存里两处（词面 + 语义）共用同一条还原口径：一处漏掉 `importance` 或 tags
/// 的容错，就会让"某类记忆召不回"变成一个只在特定写入路径下才出现的静默 bug。
fn core_memory_from_row(
    row: &sqlx_postgres::PgRow,
    scope: MemoryScope,
) -> Result<Memory, MemoryStoreError> {
    let id = MemoryId::from_uuid(row.try_get("id").map_err(MemoryStoreError::storage)?);
    let kind = row
        .try_get::<String, _>("kind")
        .map_err(MemoryStoreError::storage)?
        .parse()
        .map_err(
            |error: yunxi_core::MemoryValidationError| MemoryStoreError::InvalidRequest {
                reason: error.to_string(),
            },
        )?;
    let content = row
        .try_get::<String, _>("content")
        .map_err(MemoryStoreError::storage)?;
    let occurred_at = row
        .try_get("occurred_at")
        .map_err(MemoryStoreError::storage)?;
    let created_at = row
        .try_get("created_at")
        .map_err(MemoryStoreError::storage)?;
    let importance = u8::try_from(
        row.try_get::<i16, _>("importance")
            .map_err(MemoryStoreError::storage)?,
    )
    .unwrap_or(0);
    // A hand-edited/old row must not make the whole recall fail. Treat a
    // non-array JSON value as an empty tag list and keep the textual memory
    // available to the model.
    let tags_value: serde_json::Value = row.try_get("tags").map_err(MemoryStoreError::storage)?;
    let tags = if tags_value.is_array() {
        serde_json::from_value::<Vec<String>>(tags_value).unwrap_or_default()
    } else {
        Vec::new()
    };
    // 手工改过/更老的行走 NULL：当"没有 subject"，而不是让整次召回失败。
    let subject = row
        .try_get::<Option<String>, _>("subject")
        .map_err(MemoryStoreError::storage)?;
    // 来源同理，而且**只丢来源、不丢记忆**：认不出的值当"未知"。它是给证据定档用的
    // 元数据，缺了只是回退到保守档；若为此让整次召回失败，代价与收益完全不成比例。
    let source = row
        .try_get::<Option<String>, _>("source")
        .map_err(MemoryStoreError::storage)?
        .and_then(|value| value.parse::<MindSource>().ok());
    let draft = MemoryDraft::new(scope, kind, content, occurred_at)
        .map_err(|error| MemoryStoreError::InvalidRequest {
            reason: error.to_string(),
        })?
        .with_importance(importance)
        .and_then(|draft| draft.with_tags(tags))
        .map_err(|error| MemoryStoreError::InvalidRequest {
            reason: error.to_string(),
        })?;
    // 库里存的是收口过的值；解码时再收一次口，坏行只丢 subject、不丢整条记忆。
    let draft = match subject.and_then(|subject| draft.clone().with_subject(subject).ok()) {
        Some(with_subject) => with_subject,
        None => draft,
    };
    let draft = match source {
        Some(source) => draft.with_source(source),
        None => draft,
    };
    Memory::from_draft(id, &draft, created_at).map_err(|error| MemoryStoreError::InvalidRequest {
        reason: error.to_string(),
    })
}

impl MemoryStore for PostgresMemoryStore {
    fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
        Box::pin(async move {
            draft
                .validate()
                .map_err(|error| MemoryStoreError::InvalidRequest {
                    reason: error.to_string(),
                })?;
            let id = MemoryId::new();
            let mut transaction = self.pool.begin().await.map_err(MemoryStoreError::storage)?;
            owner_lock::lock_memory_maintenance(&mut transaction)
                .await
                .map_err(MemoryStoreError::storage)?;
            let owner = memory_owner(draft.scope());
            if !owner_lock::lock_and_owner_exists(&mut transaction, owner)
                .await
                .map_err(MemoryStoreError::storage)?
            {
                return Err(MemoryStoreError::InvalidRequest {
                    reason: format!("memory owner {owner:?} does not exist"),
                });
            }
            // **只写 Core 这一份，而且现在只有这一份。** 这里曾经还会往 legacy 的
            // `kovi_bot_memories` 投一份兼容副本（2026-09-16 拆掉），随后那张表与
            // `MemoryManager` 一起退役。
            self.write_core_memory(&mut transaction, id, draft).await?;
            transaction
                .commit()
                .await
                .map_err(MemoryStoreError::storage)?;
            let memory = Memory::from_draft(id, draft, Utc::now()).map_err(|error| {
                MemoryStoreError::InvalidRequest {
                    reason: error.to_string(),
                }
            })?;
            crate::metrics::record(
                crate::metrics::Metric::MemorySavedTokens,
                crate::metrics::approx_tokens(memory.content()),
            );
            Ok(memory)
        })
    }

    fn recall<'a>(&'a self, query: &'a MemoryQuery) -> MemoryStoreFuture<'a, Vec<Memory>> {
        Box::pin(async move {
            let mut transaction = self.pool.begin().await.map_err(MemoryStoreError::storage)?;
            owner_lock::lock_memory_read(&mut transaction)
                .await
                .map_err(MemoryStoreError::storage)?;
            // 嵌入没启用时返回 None，召回退回纯词面——**这是降级而不是失败**：
            // 新的外部依赖不该能让每轮对话的记忆召回整条挂掉。
            // Agenda refresh asks for lexical_only so this shared lock is not
            // held across the embedding HTTP round-trip (5-connection pool).
            let embedding = if query.lexical_only() {
                None
            } else {
                self.recall_embedding_client()
            };
            let policy = crate::config::get()
                .memory()
                .retrieval_policy()
                .with_result_limit(query.limit());
            let semantic_path = uses_semantic_retrieval(query, &policy);
            if semantic_path && query_is_uninformative(query.text(), &policy) && embedding.is_none()
            {
                transaction
                    .commit()
                    .await
                    .map_err(MemoryStoreError::storage)?;
                let trace = format!(
                    "policy={SEMANTIC_RETRIEVAL_POLICY} q_chars={} uninf=1 cand=0 inj=0 reason=short_query_no_embed",
                    query.text().chars().filter(|c| !c.is_whitespace()).count()
                );
                kovi::log::info!("memory retrieval {trace}");
                super::retrieval_audit::record(trace);
                return Ok(Vec::new());
            }
            // **只读 Core 这一份。** 这里曾经还会把 legacy 表的行合并进来（读侧兼容）；
            // 那份兼容读已经拆掉，legacy 表随之退役。
            let backfill_to = if semantic_path { 0 } else { query.limit() };
            let RecalledCandidates {
                mut memories,
                semantic_scores,
            } = self
                .read_core_memories(
                    &mut transaction,
                    query,
                    embedding.as_ref(),
                    backfill_to,
                    !semantic_path,
                )
                .await?;
            transaction
                .commit()
                .await
                .map_err(MemoryStoreError::storage)?;
            let pool_size = u16::try_from(memories.len()).unwrap_or(u16::MAX);
            if semantic_path {
                let decision = select_memories(
                    &memories,
                    query.text(),
                    Utc::now(),
                    query
                        .scope()
                        .person_id()
                        .or_else(|| query.speakers().first().copied()),
                    &semantic_scores,
                    &policy,
                );
                let selected = decision.injected_memories();
                let trace = decision.format_trace();
                kovi::log::info!("memory retrieval {trace}");
                super::retrieval_audit::record(trace);
                record_recall(&selected);
                if crate::config::get().memory().recall_log_enabled() {
                    let event = recall_event_from_decision(
                        query,
                        &decision,
                        pool_size,
                        Utc::now(),
                        policy.recall_ledger_top_n,
                        policy.recall_ledger_max_rows,
                    );
                    if let Err(error) = super::memory_recall_log::append(&self.pool, &event).await {
                        kovi::log::warn!(
                            "召回账本写入失败（不影响本次召回）: scope_kind={} pool={} error={error}",
                            event.scope_kind,
                            event.pool_size,
                        );
                    }
                }
                return Ok(selected);
            }
            memories = latest_by_fact_key(&memories);
            rank_memories(&mut memories, query.text(), &semantic_scores);
            memories.truncate(query.limit());
            record_recall(&memories);
            // **best-effort**：记账失败只 WARN，绝不让召回整条链路失败。
            // 记的是"排名用的那几个分量"本身（见 `recall_records`），不是事后重算的一份。
            if crate::config::get().memory().recall_log_enabled() {
                let event = recall_event(query, &memories, &semantic_scores, pool_size, Utc::now());
                if let Err(error) = super::memory_recall_log::append(&self.pool, &event).await {
                    kovi::log::warn!(
                        "召回账本写入失败（不影响本次召回）: scope_kind={} pool={} error={error}",
                        event.scope_kind,
                        event.pool_size,
                    );
                }
            }
            Ok(memories)
        })
    }

    fn forget(&self, scope: MemoryScope, id: MemoryId) -> MemoryStoreFuture<'_, bool> {
        Box::pin(async move {
            let (scope_kind, scope_id) = crate::yunxi::schema::scope_parts(scope);
            let mut transaction = self.pool.begin().await.map_err(MemoryStoreError::storage)?;
            owner_lock::lock_memory_maintenance(&mut transaction)
                .await
                .map_err(MemoryStoreError::storage)?;
            // **只删 Core 那一行。** 以前还要把 legacy 表里的双胞胎一并删掉
            // （读侧兼容的镜像）；legacy 库已退役，而且带着 subject/context 谓词的
            // 那套删除在归档之后只会对着空表白跑。
            let deleted = query(
                "DELETE FROM yunxi_memories WHERE id = $1 AND scope_kind = $2
                 AND scope_id IS NOT DISTINCT FROM $3",
            )
            .bind(id.into_uuid())
            .bind(scope_kind)
            .bind(scope_id)
            .execute(&mut *transaction)
            .await
            .map_err(MemoryStoreError::storage)?
            .rows_affected()
                > 0;
            transaction
                .commit()
                .await
                .map_err(MemoryStoreError::storage)?;
            Ok(deleted)
        })
    }

    /// 见 [`PostgresMemoryStore::reinforce`]：先衰减、再强化，
    /// 并带上作用域，让"抬错人的记忆"在 SQL 层面就不可能。
    fn reinforce(
        &self,
        scope: MemoryScope,
        id: MemoryId,
        gain: u8,
    ) -> yunxi_core::platform::ports::MemoryStoreFuture<'_, bool> {
        Box::pin(async move { PostgresMemoryStore::reinforce(self, scope, id, gain).await })
    }
}

const fn memory_owner(scope: MemoryScope) -> DurableOwner {
    match scope {
        MemoryScope::Person(id) => DurableOwner::Person(id.into_uuid()),
        MemoryScope::Conversation(id) => DurableOwner::Conversation(id.into_uuid()),
        MemoryScope::Global => DurableOwner::Global,
    }
}

/// Keep database and legacy reads bounded while leaving enough candidates for
/// the merged ranking to recover older, high-value memories.
fn memory_candidate_limit(limit: usize) -> usize {
    limit.saturating_mul(4).clamp(1, 128)
}

/// Build the SQL lexical needle (`$4`) and term list (`$5`).
///
/// Kill-switch path: full query + CJK-bigram `lexical_terms` (old behaviour).
/// Semantic path: empty needle so recency/importance stay windows, plus
/// [`discovery_terms`] so the coverage branch can still surface an old,
/// low-importance fact that shares a distinctive token with the query.
fn recall_lexical_probe(search_text: &str, lexical_match: bool) -> (String, Vec<String>) {
    if lexical_match {
        (search_text.to_owned(), lexical_terms(search_text))
    } else {
        (String::new(), discovery_terms(search_text))
    }
}

/// 候选预算：三条取数分支各自的上限，以及外层 `LIMIT`。
///
/// # 为什么外层上限必须覆盖**最坏情况**的并集
///
/// 主查询是 `(词面按时间) UNION (词面按重要度) UNION (语义)`，外层再
/// `ORDER BY importance DESC, ... LIMIT total`。**外层的排序不是排名**——
/// 真正的排名在 Rust 的 `rank_memories` 里，用的是
/// `(词面 → 语义 → 重要度 → 新鲜度)`。所以外层 `LIMIT` 一旦真的截断，
/// 被丢掉的是"重要度低"的那些，而设计上重要度只是第三顺位。
///
/// 这不是理论风险：语义那支曾经**不截断**（它按相似度排完把整窗都返回，
/// 窗口可达 500–2000 条），于是并集远超外层上限，外层按重要度一刀切下去——
/// **嵌入算出来的相似度排名在这一步被销毁**，语义召回退化成
/// "在重要度靠前的那些里顺便挑几条"。
///
/// 所以三条分支各自有界、外层上限等于三者之和：截断永远不会发生，
/// 外层那个 `ORDER BY` 也就永远只是一句"取数顺序"，不影响结果。
/// 召回的主查询。
///
/// 抽成模块级常量而不是留在函数里，是为了让**分支条数**可以被测到：
/// `LEXICAL_BRANCHES` 与这里真实的支数必须一致，否则外层 `LIMIT` 会少算并
/// 静默退回"按重要度截断"（见 [`CandidateLimits`]）。
/// 有一条用例数这个字符串里的取数分支来钉住它们的关系。
const RECALL_CANDIDATES_SQL: &str = r#"
            WITH candidates AS (
                (
                    SELECT id, kind, content, importance, tags, subject, source, occurred_at, created_at
                    FROM yunxi_memories
                    WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                      AND importance >= $3
                      AND (cardinality($9::text[]) = 0 OR kind = ANY($9::text[]))
                      AND (NOT $10::boolean OR subject IS NOT NULL)
                      AND (
                            $4 = ''
                            OR STRPOS(LOWER(content), LOWER($4)) > 0
                            OR EXISTS (
                                SELECT 1
                                FROM UNNEST($5::TEXT[]) AS term
                                WHERE STRPOS(LOWER(content), LOWER(term)) > 0
                                   OR EXISTS (
                                        SELECT 1
                                        FROM jsonb_array_elements_text(
                                            CASE WHEN jsonb_typeof(tags) = 'array'
                                                 THEN tags ELSE '[]'::jsonb END
                                        ) AS tag(value)
                                        WHERE STRPOS(LOWER(tag.value), LOWER(term)) > 0
                                   )
                            )
                      )
                    ORDER BY occurred_at DESC, id DESC
                    LIMIT $6
                )
                UNION
                (
                    SELECT id, kind, content, importance, tags, subject, source, occurred_at, created_at
                    FROM yunxi_memories
                    WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                      AND importance >= $3
                      AND (cardinality($9::text[]) = 0 OR kind = ANY($9::text[]))
                      AND (NOT $10::boolean OR subject IS NOT NULL)
                      AND (
                            $4 = ''
                            OR STRPOS(LOWER(content), LOWER($4)) > 0
                            OR EXISTS (
                                SELECT 1
                                FROM UNNEST($5::TEXT[]) AS term
                                WHERE STRPOS(LOWER(content), LOWER(term)) > 0
                                   OR EXISTS (
                                        SELECT 1
                                        FROM jsonb_array_elements_text(
                                            CASE WHEN jsonb_typeof(tags) = 'array'
                                                 THEN tags ELSE '[]'::jsonb END
                                        ) AS tag(value)
                                        WHERE STRPOS(LOWER(tag.value), LOWER(term)) > 0
                                   )
                            )
                      )
                    ORDER BY importance DESC, occurred_at DESC, id DESC
                    LIMIT $6
                )
                UNION
                (
                    -- **按词面覆盖度排序的那一支。**
                    --
                    -- 前两支按 `occurred_at` / `importance` 取窗口——**两个都不是相关性**。
                    -- 匹配条数多于窗口时，一条"又旧又不重要但字面高度相关"的记忆
                    -- 会被挤在窗口外，**排名阶段根本看不到它**（植入式探针实测：
                    -- 召回 0/10，而它字面上同时包含查询的两个词）。
                    --
                    -- 这一支把相关性搬进 SQL：数命中几个查询词，按命中数取窗口。
                    -- `$5` 在 kill switch 上是 `lexical_terms`（含 CJK bigram），
                    -- 在语义路径上是 `discovery_terms`（整段 CJK + 长 ASCII，
                    -- 不含「差一点」→「一点」那种 bigram）。
                    -- 空 `$4` 不再当成"全表都过"：语义路径会把针留空、把发现词
                    -- 放进 `$5`，覆盖度支必须只收命中行，否则又旧又不重要的真值
                    -- 会被新近/高重要度窗口挤掉（植入探针实测召回 0/10）。
                    SELECT id, kind, content, importance, tags, subject, source, occurred_at, created_at
                    FROM yunxi_memories
                    WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                      AND importance >= $3
                      AND (cardinality($9::text[]) = 0 OR kind = ANY($9::text[]))
                      AND (NOT $10::boolean OR subject IS NOT NULL)
                      AND (
                            cardinality($5::text[]) = 0
                            OR EXISTS (
                                SELECT 1
                                FROM UNNEST($5::TEXT[]) AS term
                                WHERE STRPOS(LOWER(content), LOWER(term)) > 0
                                   OR EXISTS (
                                        SELECT 1
                                        FROM jsonb_array_elements_text(
                                            CASE WHEN jsonb_typeof(tags) = 'array'
                                                 THEN tags ELSE '[]'::jsonb END
                                        ) AS tag(value)
                                        WHERE STRPOS(LOWER(tag.value), LOWER(term)) > 0
                                   )
                            )
                      )
                    ORDER BY (
                        SELECT COUNT(*)
                        FROM UNNEST($5::TEXT[]) AS term
                        WHERE STRPOS(LOWER(content), LOWER(term)) > 0
                    ) DESC, importance DESC, occurred_at DESC, id DESC
                    LIMIT $6
                )
                UNION
                (
                    -- Speaker-tag equality. Speaker ids stay structured so
                    -- discovery/STRPOS never see `speaker_id=<uuid>` hex.
                    SELECT id, kind, content, importance, tags, subject, source, occurred_at, created_at
                    FROM yunxi_memories
                    WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                      AND importance >= $3
                      AND (cardinality($9::text[]) = 0 OR kind = ANY($9::text[]))
                      AND (NOT $10::boolean OR subject IS NOT NULL)
                      AND cardinality($11::text[]) > 0
                      AND EXISTS (
                            SELECT 1
                            FROM jsonb_array_elements_text(
                                CASE WHEN jsonb_typeof(tags) = 'array'
                                     THEN tags ELSE '[]'::jsonb END
                            ) AS tag(value)
                            WHERE tag.value = ANY($11::text[])
                      )
                    ORDER BY occurred_at DESC, id DESC
                    LIMIT $6
                )
                UNION
                (
                    -- 语义那一路：只看 id，且作用域与重要度谓词与上面两支逐字一致。
                    -- 越过作用域的语义召回是隐私问题，不是排序问题。
                    SELECT id, kind, content, importance, tags, subject, source, occurred_at, created_at
                    FROM yunxi_memories
                    WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                      AND importance >= $3
                      AND (cardinality($9::text[]) = 0 OR kind = ANY($9::text[]))
                      AND (NOT $10::boolean OR subject IS NOT NULL)
                      AND id = ANY($7::UUID[])
                )
            )
            SELECT id, kind, content, importance, tags, subject, source, occurred_at, created_at
            FROM candidates
            ORDER BY importance DESC, occurred_at DESC, created_at DESC, id DESC
            LIMIT $8
            "#;

/// 主查询里**词面分支的条数**。
///
/// 常数而不是散在 SQL 与算式里的字面量：加一条分支却忘了改外层上限，
/// 就会静默退回"按重要度截断"（那正是上一轮修掉的那个缺陷）。
/// 不变式用例用同一个常数断言，所以漏改会红。
const LEXICAL_BRANCHES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CandidateLimits {
    /// **每一条**词面分支的上限（时间 / 重要度 / 覆盖度 / speaker-tag equality）。
    lexical: usize,
    /// 语义分支的上限。**必须真的用在语义那支上**，否则并集无界。
    semantic: usize,
    /// 外层 `LIMIT`：不小于最坏情况并集。
    total: usize,
}

fn candidate_limits(limit: usize) -> CandidateLimits {
    let per_branch = memory_candidate_limit(limit);
    CandidateLimits {
        lexical: per_branch,
        semantic: per_branch,
        // 词面各支 + 语义一支：并集最大就是它们相加。
        total: per_branch.saturating_mul(LEXICAL_BRANCHES + 1),
    }
}

/// 语义候选按相似度取前 `limit` 条。
///
/// 排序口径与调用方原来的写法逐字一致（相似度降序，同分按 id 升序），
/// 只是**加上了截断**——见 [`CandidateLimits`] 的文档：不截断的话，
/// 这一支会灌满并集，外层的按重要度截断会把相似度排名整个抹掉。
fn top_semantic_candidates(mut scored: Vec<(Uuid, f32)>, limit: usize) -> Vec<(Uuid, f32)> {
    scored.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| left.0.cmp(&right.0))
    });
    scored.truncate(limit);
    scored
}

fn normalize_search_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn searchable_text(content: &str, tags: &[String]) -> String {
    normalize_search_text(&format!("{content} {}", tags.join(" ")))
}

fn has_search_signal(value: &str) -> bool {
    value.chars().any(char::is_alphanumeric)
}

fn memory_matches_text(memory: &Memory, query: &str) -> bool {
    text_relevance(memory.content(), memory.tags(), query) > 0
}

/// Rank records in a stable order that keeps semantic matches and important
/// facts ahead of merely recent chat noise. Freshness is intentionally the
/// final signal so it cannot displace an equally relevant, high-importance
/// long-term memory.
/// 一轮召回的产物：候选记忆 + 这一轮算出的语义相似度。
///
/// 两者必须一起流动：相似度只在编码查询向量那一趟算得出来，排序却在那之后。
struct RecalledCandidates {
    memories: Vec<Memory>,
    /// `记忆 id → 余弦相似度`。只含过阈值的候选；空查询时为空。
    semantic_scores: std::collections::HashMap<Uuid, f32>,
}

fn rank_memories(
    memories: &mut [Memory],
    query: &str,
    semantic_scores: &std::collections::HashMap<Uuid, f32>,
) {
    let now = Utc::now();
    memories.sort_by(|left, right| {
        memory_rank(right, query, now, semantic_scores)
            .cmp(&memory_rank(left, query, now, semantic_scores))
            .then_with(|| right.occurred_at().cmp(&left.occurred_at()))
            .then_with(|| right.created_at().cmp(&left.created_at()))
            .then_with(|| right.id().cmp(&left.id()))
    });
}

/// 排序键，从强到弱：**词面相关性 → 语义相似度 → 重要度 → 新鲜度**。
///
/// 语义为什么排在词面之后、重要度之前：词面命中是"字面上就在问这件事"，最可信；
/// 过了阈值的语义命中是"意思相关"；两者都比"单纯重要"更贴近这一轮该想起什么。
/// 语义用**千分位整数**参与比较（`f32` 不能进 `Ord` 元组），同一查分不会因浮点
/// 抖动换序。
fn memory_rank(
    memory: &Memory,
    query: &str,
    now: DateTime<Utc>,
    semantic_scores: &std::collections::HashMap<Uuid, f32>,
) -> (u16, i32, u8, u16) {
    let similarity = semantic_scores
        .get(&memory.id().into_uuid())
        .copied()
        .unwrap_or(0.0);
    (
        text_relevance(memory.content(), memory.tags(), query),
        (similarity * 1_000.0).round().clamp(0.0, 1_000.0) as i32,
        memory.importance(),
        freshness_score(memory.occurred_at(), now),
    )
}

/// Return a 0..200 lexical score: an exact phrase match receives a bonus,
/// while token coverage still lets a multi-word query find naturally worded
/// memories. Empty queries intentionally contribute no lexical score.
fn text_relevance(content: &str, tags: &[String], query: &str) -> u16 {
    let query = normalize_search_text(query);
    if query.is_empty() {
        return 0;
    }
    let searchable = searchable_text(content, tags);
    let terms = lexical_terms(&query);
    let exact_bonus = if has_search_signal(&query) && searchable.contains(&query) {
        100
    } else {
        0
    };
    if terms.is_empty() {
        return exact_bonus;
    }
    let matched_terms = terms
        .iter()
        .filter(|term| searchable.contains(term.as_str()))
        .count();
    if matched_terms == 0 {
        return 0;
    }
    let coverage = u16::try_from(matched_terms.saturating_mul(100) / terms.len()).unwrap_or(100);
    exact_bonus.saturating_add(coverage)
}

fn freshness_score(occurred_at: DateTime<Utc>, now: DateTime<Utc>) -> u16 {
    const FRESHNESS_HORIZON_DAYS: i64 = 365;
    let age_days = now
        .signed_duration_since(occurred_at)
        .num_days()
        .clamp(0, FRESHNESS_HORIZON_DAYS);
    u16::try_from(
        ((FRESHNESS_HORIZON_DAYS - age_days).saturating_mul(100)) / FRESHNESS_HORIZON_DAYS,
    )
    .unwrap_or(0)
}

/// 检索策略的版本号。
///
/// **改排序就要改它**：离线评估（IPS / 双稳健）靠它区分"这条记录出自哪套策略"，
/// 混在一起的数据没法用来评估新策略。P3 换成归一化融合 + 学习型 reranker 之后，
/// 这里应当改成真正的 bundle 版本指针。
///
/// `2026-09` → `2026-09.1`：候选池的规模与语义分支的截断方式变了
/// （见 [`CandidateLimits`]）。它**不是**排序函数的改动，但会改变"哪些条目进入
/// 排名"，于是产出的名次序列跟着变——按上面那条判据，这也要换版本。
///
/// `2026-09.1` → `2026-09.2`：新增一条**按词面覆盖度排序**的候选分支。
/// 理由同上，而且更强：它改变了"哪些条目有机会被排名"，这正是植入式探针
/// 在 `.1` 上测出召回 0 的那一处。
const RECALL_POLICY_VERSION: &str = "fusion-lexicographic@2026-09.2";

fn uses_semantic_retrieval(query: &MemoryQuery, policy: &RetrievalPolicy) -> bool {
    policy.enabled
        && !query.lexical_only()
        && !query.requires_subject()
        && !query.text().trim().is_empty()
}

/// 把一次召回变成账本事件。
///
/// **分量取自 `memory_rank` 本身**——与排序用的是同一个函数，所以账本里记的名次与分量
/// 不可能和当时真正生效的那一套漂开。抽成纯函数是为了能不起数据库就测到排名与编号。
fn recall_event(
    query: &MemoryQuery,
    memories: &[Memory],
    semantic_scores: &std::collections::HashMap<Uuid, f32>,
    pool_size: u16,
    now: DateTime<Utc>,
) -> super::memory_recall_log::RecallEvent {
    let (scope_kind, scope_id) = crate::yunxi::schema::scope_parts(query.scope());
    let records = memories
        .iter()
        .enumerate()
        .map(|(rank, memory)| {
            let (lexical, semantic_millis, importance, freshness) =
                memory_rank(memory, query.text(), now, semantic_scores);
            super::memory_recall_log::RecallRecord {
                memory_id: memory.id().into_uuid(),
                rank: u16::try_from(rank).unwrap_or(u16::MAX),
                lexical,
                semantic_millis,
                importance,
                freshness,
                combined_millis: 0,
                injected: true,
            }
        })
        .collect();
    super::memory_recall_log::RecallEvent {
        occurred_at: now,
        scope_kind: scope_kind.to_owned(),
        scope_id,
        query_text: query.text().to_owned(),
        policy_version: RECALL_POLICY_VERSION.to_owned(),
        pool_size,
        cutoff_millis: 0,
        query_info_millis: 0,
        records,
    }
}

fn recall_event_from_decision(
    query: &MemoryQuery,
    decision: &yunxi_core::RetrievalDecision,
    pool_size: u16,
    now: DateTime<Utc>,
    top_n: usize,
    max_rows: usize,
) -> super::memory_recall_log::RecallEvent {
    let (scope_kind, scope_id) = crate::yunxi::schema::scope_parts(query.scope());
    let cutoff_millis = (decision.cutoff * 1_000.0).round().clamp(0.0, 1_000.0) as i32;
    let query_info_millis = (decision.query_information * 1_000.0)
        .round()
        .clamp(0.0, 1_000.0) as i32;
    let selected: std::collections::HashSet<Uuid> = decision
        .selected
        .iter()
        .map(|item| item.memory.id().into_uuid())
        .collect();
    let ledger_candidates =
        yunxi_core::ledger_records_for_eval(&decision.candidates, decision.cutoff, top_n, max_rows);
    let records = ledger_candidates
        .iter()
        .enumerate()
        .map(|(rank, item)| super::memory_recall_log::RecallRecord {
            memory_id: item.memory.id().into_uuid(),
            rank: u16::try_from(rank).unwrap_or(u16::MAX),
            // 词面分量是罕见命中证据（0..=100），不是 IDF 余弦。
            lexical: (item.evidence * 100.0).round().clamp(0.0, 200.0) as u16,
            semantic_millis: (item.semantic * 1_000.0).round().clamp(0.0, 1_000.0) as i32,
            importance: item.memory.importance(),
            freshness: (item.recency * 100.0).round().clamp(0.0, 100.0) as u16,
            combined_millis: (item.combined * 1_000.0).round().clamp(0.0, 1_000.0) as i32,
            injected: selected.contains(&item.memory.id().into_uuid()),
        })
        .collect();
    super::memory_recall_log::RecallEvent {
        occurred_at: now,
        scope_kind: scope_kind.to_owned(),
        scope_id,
        query_text: query.text().to_owned(),
        policy_version: SEMANTIC_RETRIEVAL_POLICY.to_owned(),
        pool_size,
        cutoff_millis,
        query_info_millis,
        records,
    }
}

/// 记一次召回的用量（召回进上下文的内容量）。
fn record_recall(memories: &[yunxi_core::Memory]) {
    let tokens: u64 = memories
        .iter()
        .map(|memory| crate::metrics::approx_tokens(memory.content()))
        .sum();
    crate::metrics::record(crate::metrics::Metric::MemoryRecalledTokens, tokens);
}

#[cfg(test)]
mod tests {
    use super::{
        LEXICAL_BRANCHES, PostgresMemoryStore, RECALL_CANDIDATES_SQL, RECALL_POLICY_VERSION,
        candidate_limits, keeps_under_capacity_cap, memory_candidate_limit, memory_rank,
        rank_memories, recall_event, recall_lexical_probe, text_relevance, top_semantic_candidates,
    };
    use crate::yunxi::embedding::{EmbeddingClient, vector_to_bytes};
    use crate::yunxi::identity_store::PostgresIdentityStore;
    use chrono::{Duration, Utc};
    use sqlx_core::query::query;
    use sqlx_core::query_scalar::query_scalar;
    use sqlx_core::row::Row;
    use sqlx_postgres::{PgPoolOptions, Postgres};
    use std::sync::Arc;
    use uuid::Uuid;
    use yunxi_core::{
        ConversationId, MAX_MEMORY_CONTENT_BYTES, MAX_MEMORY_IMPORTANCE, MAX_MEMORY_SUBJECT_BYTES,
        MAX_PERSON_PROFILE_FACTS, MEMORY_PROTECTED_IMPORTANCE, Memory, MemoryDraft, MemoryId,
        MemoryKind, MemoryQuery, MemoryScope, MemoryStore, MindSource, PersonId,
    };

    /// Recency-only eviction would drop a standing requirement as soon as 1000
    /// newer chat rows exist. Capacity ranking is importance-first, and the
    /// protected band is never cut by the cap.
    #[test]
    fn capacity_cap_does_not_drop_protected_rows_by_recency() {
        let protected = MEMORY_PROTECTED_IMPORTANCE;
        assert!(
            keeps_under_capacity_cap(1, 40, 1000, protected),
            "under the cap, ordinary rows stay"
        );
        assert!(
            !keeps_under_capacity_cap(1001, 40, 1000, protected),
            "ordinary overflow is what the runaway guard is for"
        );
        assert!(
            keeps_under_capacity_cap(1001, protected, 1000, protected),
            "a protected fact must survive even when it is older than the cap"
        );
        assert!(
            keeps_under_capacity_cap(50_001, protected + 10, 50_000, protected),
            "raising max_entries does not change the protected-band rule"
        );
    }

    /// **批量衰减也是 Core 的算式。**
    ///
    /// 维护那一轮会把"这段时间的衰减"落到 `importance` 上。它以前是 SQL 里的
    /// 一份 `EXP(-ln2 × Δt / half_life)` 副本——与 `decayed_strength` 逐字重复的
    /// 第二个 owner。现在算式归 Core，宿主只读行、算、写回；这条用例钉住那条路
    /// 真的被走到了（而不是只在没有行需要重算时早返回）。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn bulk_decay_settles_through_the_core_formula() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let person_id = PersonId::new();
                let id = MemoryId::new();
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");
                let now = Utc::now();
                let half_life_ago = now
                    - chrono::Duration::from_std(
                        yunxi_core::TraceTuning::default().memory_strength_half_life,
                    )
                    .expect("half life fits chrono");
                // 内容很新（`occurred_at` 是现在），但强度时钟停在半年前——这正是
                // "很久以前发生、但最近没被重新确认过"的那一条。
                query(
                    "INSERT INTO yunxi_memories
                        (id, scope_kind, scope_id, kind, content, importance, tags,
                         occurred_at, created_at, strength_updated_at)
                     VALUES ($1, 'person', $2, 'fact', $3, 60, '[]', $4, $5, $5)",
                )
                .bind(id.into_uuid())
                .bind(person_id.into_uuid())
                .bind("批量衰减 fixture")
                .bind(now)
                .bind(half_life_ago)
                .execute(&pool)
                .await
                .expect("fixture should persist");

                store.cleanup(now).await.expect("cleanup should run");

                let row = query("SELECT importance FROM yunxi_memories WHERE id = $1")
                    .bind(id.into_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("fixture should survive");
                let importance = row.try_get::<i16, _>("importance").expect("importance");
                assert!(
                    (29..=31).contains(&importance),
                    "正好一个半衰期之后该是 30：实际 {importance}"
                );
            });
    }

    /// **一次维护会把多批都扫完**（不是每轮只推进一批）。
    ///
    /// 单批上限 5000 行、一次维护最多 8 批。这条用例特意造出"比一批还多"的行，
    /// 钉住那条循环真的转起来了——只跑一批的实现会留下一半没重算的行，而这件事
    /// 在界面上看起来只是"她忘得有点慢"。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn maintenance_settles_more_than_one_batch() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store.initialize_schema().await.expect("memory schema");

                let person_id = PersonId::new();
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("person");
                let now = Utc::now();
                let half_life_ago = now
                    - chrono::Duration::from_std(
                        yunxi_core::TraceTuning::default().memory_strength_half_life,
                    )
                    .expect("half life fits chrono");
                // 比一批（5000）多一点：只跑一批的实现会剩下这些。
                let total = PostgresMemoryStore::STRENGTH_SETTLE_BATCH + 200;
                query(
                    "INSERT INTO yunxi_memories
                        (id, scope_kind, scope_id, kind, content, importance, tags,
                         occurred_at, created_at, strength_updated_at)
                     SELECT gen_random_uuid(), 'person', $1, 'fact',
                            'multi-batch-' || index, 60, '[]'::jsonb, $2, $3, $3
                     FROM generate_series(1, $4) AS index",
                )
                .bind(person_id.into_uuid())
                .bind(now)
                .bind(half_life_ago)
                .bind(i32::try_from(total).unwrap_or(i32::MAX))
                .execute(&pool)
                .await
                .expect("fixtures");

                store.cleanup(now).await.expect("cleanup should run");

                let remaining = query_scalar::<Postgres, i64>(
                    "SELECT COUNT(*) FROM yunxi_memories
                     WHERE scope_id = $1 AND importance >= 40",
                )
                .bind(person_id.into_uuid())
                .fetch_one(&pool)
                .await
                .expect("count");
                assert_eq!(
                    remaining, 0,
                    "一次维护该把超过一批的行也全部重算（还剩 {remaining} 行没沉下去）"
                );

                query("DELETE FROM yunxi_memories WHERE scope_id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("cleanup fixtures");
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("cleanup person");
            });
    }

    /// **强化的写入语义：先按"强度时钟"衰减、再抬一档、最后推进那个时钟。**
    ///
    /// 三行 fixture 各钉一条性质，任何一条错了都会让"被反复召回的变得更稳"落空：
    ///
    /// | 行 | 初始 | 期望 | 错了会得到什么 |
    /// |---|---|---|---|
    /// | A | 60，三个时钟都在半年前 | 35，再强化一次 → 40 | 按 `occurred_at` 衰减则第二次只剩 22；先抬后衰则第一次只有 33 |
    /// | B | 100（顶格），强度时钟是现在 | 100，且**不报错** | 上界夹在加之前会算出 105，撞检查约束直接失败 |
    /// | C | 85（过了保护线），强度时钟半年前 | 90 | 不特判保护线会掉到 48——越强化越忘 |
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn reinforcement_decays_by_the_strength_clock_before_raising() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let person_id = PersonId::new();
                let conversation_id = ConversationId::new();
                let scope = MemoryScope::Person(person_id);
                cleanup_scopes(&pool, person_id, conversation_id).await;
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");

                // **故意带上纳秒残留。**
                //
                // Postgres 的 `TIMESTAMPTZ` 只到微秒，sqlx 绑 `DateTime<Utc>` 时按微秒
                // 截断，而 Linux 上的 `Utc::now()` 给的是纳秒。夹具留一点亚微秒残留，
                // 于是"拿读回来的时间跟内存里那个 `now` 做相等断言"这种写法在这个用例里
                // **必然**失败——本机 macOS 的 `Utc::now()` 恰好微秒对齐，不加这一下就
                // 只能等 CI（Linux）来发现（2026-09-17 实测：CI 红在本用例上）。
                let now = Utc::now() + chrono::Duration::nanoseconds(123);
                let six_months_ago = now - Duration::days(180);
                // (重要度, occurred_at, created_at, strength_updated_at)
                let fixtures = [
                    (60_i16, six_months_ago, six_months_ago, six_months_ago),
                    (i16::from(MAX_MEMORY_IMPORTANCE), now, now, now),
                    (
                        i16::from(MEMORY_PROTECTED_IMPORTANCE) + 15,
                        six_months_ago,
                        six_months_ago,
                        six_months_ago,
                    ),
                ];
                let mut ids = Vec::new();
                for (index, (importance, occurred_at, created_at, strength_at)) in
                    fixtures.into_iter().enumerate()
                {
                    let id = MemoryId::new();
                    query(
                        "INSERT INTO yunxi_memories
                            (id, scope_kind, scope_id, kind, content, importance, tags,
                             occurred_at, created_at, strength_updated_at)
                         VALUES ($1, 'person', $2, 'fact', $3, $4, '[]', $5, $6, $7)",
                    )
                    .bind(id.into_uuid())
                    .bind(person_id.into_uuid())
                    .bind(format!("强化顺序 fixture {index}"))
                    .bind(importance)
                    .bind(occurred_at)
                    .bind(created_at)
                    .bind(strength_at)
                    .execute(&pool)
                    .await
                    .expect("fixture should persist");
                    ids.push(id);
                }

                let read_back = |id: MemoryId| {
                    let pool = pool.clone();
                    async move {
                        let row = query(
                            "SELECT importance, occurred_at, created_at, strength_updated_at
                             FROM yunxi_memories WHERE id = $1",
                        )
                        .bind(id.into_uuid())
                        .fetch_one(&pool)
                        .await
                        .expect("fixture should be readable");
                        (
                            row.try_get::<i16, _>("importance").expect("importance"),
                            row.try_get::<chrono::DateTime<Utc>, _>("occurred_at")
                                .expect("occurred_at"),
                            row.try_get::<chrono::DateTime<Utc>, _>("created_at")
                                .expect("created_at"),
                            row.try_get::<chrono::DateTime<Utc>, _>("strength_updated_at")
                                .expect("strength_updated_at"),
                        )
                    }
                };

                // **"没碰它"要跟它自己入库之后的值比，不能跟内存里那个 `now` 比。**
                //
                // Postgres 的 `TIMESTAMPTZ` 是**微秒**精度，而 sqlx 绑
                // `chrono::DateTime<Utc>` 时按微秒截断、`Utc::now()` 在 Linux 上给的是
                // 纳秒。于是 `assert_eq!(读回来的 occurred_at, six_months_ago)` 会拿
                // `.025367` 去比 `.025367832`——在 CI（Linux）上稳定失败，而 macOS 的
                // `Utc::now()` 恰好是微秒对齐，本地永远看不见。这里改成入库后先读一遍，
                // 强化之后再读一遍对拍：这条判据与时钟精度无关，也正是"强化不该碰它"
                // 的本意。
                let (_, occurred_before, created_before, _) = read_back(ids[0]).await;

                // A 第一次：decay(60, 半年) + 5 = 30 + 5 = 35。
                assert!(
                    PostgresMemoryStore::reinforce(&store, scope, ids[0], 5)
                        .await
                        .expect("reinforcement should succeed"),
                    "强化必须命中那一行"
                );
                let (importance, occurred_at, created_at, strength_at) = read_back(ids[0]).await;
                assert!(
                    (34..=36).contains(&importance),
                    "半年（正好一个半衰期）后先衰减再抬：期望 ≈35，实际 {importance}"
                );
                assert_eq!(
                    occurred_at, occurred_before,
                    "occurred_at 是内容的时间，强化不该碰它"
                );
                assert_eq!(
                    created_at, created_before,
                    "created_at 是落库的时间，强化不该碰它"
                );
                assert!(
                    (strength_at - now).num_seconds().abs() < 60,
                    "强度时钟要推进到现在，实际 {strength_at}"
                );

                // A 第二次：这一片"最近老在发生"，年龄不该再算一遍——期望 40，不是 22。
                assert!(
                    PostgresMemoryStore::reinforce(&store, scope, ids[0], 5)
                        .await
                        .expect("second reinforcement should succeed"),
                    "第二次强化也该命中"
                );
                let (importance, ..) = read_back(ids[0]).await;
                assert!(
                    (39..=41).contains(&importance),
                    "第二次强化不该再按半年前衰减一次：期望 ≈40，实际 {importance}"
                );

                // B：顶格 + 增益。夹在加之前会算出 105，撞 `importance BETWEEN 0 AND 100`。
                assert!(
                    PostgresMemoryStore::reinforce(&store, scope, ids[1], 5)
                        .await
                        .expect("顶格记忆的强化不该失败"),
                    "顶格那一行也要被命中"
                );
                let (importance, ..) = read_back(ids[1]).await;
                assert_eq!(
                    importance,
                    i16::from(MAX_MEMORY_IMPORTANCE),
                    "上界必须夹在加完之后"
                );

                // C：过了保护线就是"永远不该忘"，衰减那一步要跳过。
                assert!(
                    PostgresMemoryStore::reinforce(&store, scope, ids[2], 5)
                        .await
                        .expect("protected reinforcement should succeed"),
                    "保护线以上那一行也要被命中"
                );
                let (importance, ..) = read_back(ids[2]).await;
                assert_eq!(
                    importance,
                    i16::from(MEMORY_PROTECTED_IMPORTANCE) + 20,
                    "保护线以上的记忆强化时不该先衰减（85 + 5 = 90）"
                );
            });
    }

    /// 稳定事实会**滑出文本召回**，而档案不会；档案也不随保留期老去。
    ///
    /// 这是线上"她让我以后叫他 X，过几天又忘了"的回归测试。phase 4 之前，候选不足
    /// 时 `backfill_recall_pool` 会用最近记忆补满，刚写下的稳定事实靠"还很新"侥幸
    /// 在场；对话继续、滑出最近 32 条之后就再也不进上下文。默认语义路径关掉补满，
    /// 短查询（「在吗」）连刚写下的档案都不会走文本召回——档案只能靠
    /// [`MemoryQuery::profile`] 一直在场。低于保护阈值的还会在 30 天后被清掉。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn profile_facts_survive_the_recent_window_and_retention() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let person_id = PersonId::new();
                let scope = MemoryScope::Person(person_id);
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let now = Utc::now();
                // Core 的长期要求入口：作用域/类别/重要度/覆盖全在它里面，这里验真 SQL 那条路。
                let first = yunxi_core::remember_standing_requirement(
                    &store,
                    person_id,
                    "称呼",
                    "他让我以后叫他小明",
                    now,
                )
                .await
                .expect("应能写下长期要求");
                assert_eq!(first.subject(), Some("称呼"));
                assert_eq!(
                    yunxi_core::remember_standing_requirement(
                        &store,
                        person_id,
                        "称呼",
                        "他改主意了，叫他小刚",
                        now,
                    )
                    .await
                    .expect("改口也要能写")
                    .subject(),
                    Some("称呼")
                );
                let facts = store
                    .recall(&MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS))
                    .await
                    .expect("should recall the standing requirements");
                assert_eq!(
                    facts.len(),
                    1,
                    "同一个 subject 只该留最新一条（真 SQL 上也要成立）"
                );
                assert_eq!(facts[0].subject(), Some("称呼"));
                assert!(
                    facts[0].content().contains("小刚"),
                    "留下的应当是最新那条：{}",
                    facts[0].content()
                );
                assert!(facts[0].importance() >= MEMORY_PROTECTED_IMPORTANCE);
                // 别把后面的断言建立在它上面：先清掉，回到"窗口挤出"那条主线。
                store
                    .forget(scope, facts[0].id())
                    .await
                    .expect("should clear the standing requirement");

                // 迁移过来的旧画像：同样是 Profile 行，但没有 subject——它不该进"必须遵守"那一段。
                let legacy_biography = store
                    .remember(
                        &MemoryDraft::new(
                            scope,
                            MemoryKind::Profile,
                            format!("旧人物画像 {}", Uuid::new_v4().simple()),
                            now,
                        )
                        .expect("valid legacy draft")
                        .with_importance(MEMORY_PROTECTED_IMPORTANCE + 10)
                        .expect("valid importance"),
                    )
                    .await
                    .expect("should persist the legacy biography");

                let profile = yunxi_core::remember_standing_requirement(
                    &store,
                    person_id,
                    "群聊禁忌",
                    &format!("他让我别在群里提他的工作 {}", Uuid::new_v4().simple()),
                    now,
                )
                .await
                .expect("should persist the standing requirement");

                // 短闲聊不得靠最近窗口把档案灌进提示词（差一点事故的同一条路）。
                let fresh = store
                    .recall(&MemoryQuery::new_truncating(scope, "在吗", 32))
                    .await
                    .expect("should recall by text");
                assert!(
                    !fresh.iter().any(|memory| memory.id() == profile.id()),
                    "短查询不得用最近窗口把档案灌进提示词：{:?}",
                    fresh
                        .iter()
                        .map(|memory| memory.content())
                        .collect::<Vec<_>>()
                );

                // 对话继续：写 40 条更新的普通记忆（重要度低于保护阈值），把档案挤出窗口。
                for index in 0..40 {
                    store
                        .remember(
                            &MemoryDraft::new(
                                scope,
                                MemoryKind::Fact,
                                format!("第 {index} 条普通记忆 {}", Uuid::new_v4().simple()),
                                now + Duration::seconds(i64::from(index) + 1),
                            )
                            .expect("valid fact draft")
                            .with_importance(MEMORY_PROTECTED_IMPORTANCE - 20)
                            .expect("valid importance"),
                        )
                        .await
                        .expect("should persist the ordinary fact");
                }
                let by_text = store
                    .recall(&MemoryQuery::new_truncating(scope, "在吗", 32))
                    .await
                    .expect("should recall by text");
                assert!(
                    !by_text.iter().any(|memory| memory.id() == profile.id()),
                    "滑出'最近 32 条'之后，文本召回再也带不上它——这就是'她忘了'的机制"
                );

                // 档案查询按类别直接取：不看文本、不看新旧，而且只给 profile 这一类。
                let facts = store
                    .recall(&MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS))
                    .await
                    .expect("should recall the profile");
                assert_eq!(
                    facts.iter().map(|memory| memory.id()).collect::<Vec<_>>(),
                    vec![profile.id()],
                    "档案查询只该给出**带 subject** 的 profile，与文本和新旧都无关"
                );
                assert!(
                    !facts
                        .iter()
                        .any(|memory| memory.id() == legacy_biography.id()),
                    "没有 subject 的 profile 行（旧画像/会话摘要）不该进'必须遵守'那一段"
                );

                // 推进到保留期之后：低于保护阈值的普通记忆被清掉，档案还在。
                store
                    .cleanup(now + Duration::days(31))
                    .await
                    .expect("should run retention cleanup");
                let facts = store
                    .recall(&MemoryQuery::profile(scope, MAX_PERSON_PROFILE_FACTS))
                    .await
                    .expect("should still recall the profile");
                assert!(
                    facts.iter().any(|memory| memory.id() == profile.id()),
                    "达到保护阈值的档案不该随保留期老去"
                );
                let leftovers = store
                    .recall(&MemoryQuery::new_truncating(scope, "", 32))
                    .await
                    .expect("should recall the remainder");
                assert!(
                    leftovers
                        .iter()
                        .all(|memory| memory.kind() != MemoryKind::Fact),
                    "低于保护阈值的普通记忆会随保留期老去（这条钉住保护阈值确实在生效）"
                );
            });
    }

    /// `max_entries` is a runaway guard, not recency forgetting: an old
    /// protected row must survive a cap that would have deleted it if the
    /// SQL ordered by `occurred_at` alone.
    ///
    /// The cap is process-wide. CI shares one Postgres among many store
    /// tests, so a literal `max_entries = 3` deletes other tests' rows and
    /// this person's chatter (2026-10-07: "淘汰 5 条" then
    /// `remaining.len() >= 3` failed). This test seeds leftover rows, then
    /// calls production [`PostgresMemoryStore::cleanup_with_limits`] with a
    /// cap just below the protected row's *recency* rank — recency-only
    /// would drop it; the importance filter must not.
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn capacity_cleanup_keeps_protected_rows_ahead_of_newer_chatter() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store.initialize_schema().await.expect("memory schema");

                let leftover_person = PersonId::new();
                let person_id = PersonId::new();
                for id in [leftover_person, person_id] {
                    query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                        .bind(id.into_uuid())
                        .execute(&pool)
                        .await
                        .expect("person");
                }
                let now = Utc::now();
                for index in 0..5 {
                    store
                        .remember(
                            &MemoryDraft::new(
                                MemoryScope::Person(leftover_person),
                                MemoryKind::Conversation,
                                format!("leftover-{index} {}", Uuid::new_v4().simple()),
                                now + Duration::seconds(10 + i64::from(index)),
                            )
                            .expect("valid draft")
                            .with_importance(50)
                            .expect("valid importance"),
                        )
                        .await
                        .expect("leftover row");
                }
                let old = now - Duration::days(20);
                let protected = store
                    .remember(
                        &MemoryDraft::new(
                            MemoryScope::Person(person_id),
                            MemoryKind::Profile,
                            format!("standing-requirement {}", Uuid::new_v4().simple()),
                            old,
                        )
                        .expect("valid draft")
                        .with_importance(MEMORY_PROTECTED_IMPORTANCE)
                        .expect("valid importance")
                        .with_subject("别回我")
                        .expect("valid subject"),
                    )
                    .await
                    .expect("protected row");
                let protected_id = protected.id();
                for index in 0..4 {
                    store
                        .remember(
                            &MemoryDraft::new(
                                MemoryScope::Person(person_id),
                                MemoryKind::Conversation,
                                format!("chatter-{index} {}", Uuid::new_v4().simple()),
                                now + Duration::seconds(i64::from(index)),
                            )
                            .expect("valid draft")
                            .with_importance(40)
                            .expect("valid importance"),
                        )
                        .await
                        .expect("chatter");
                }

                let recency_rank: i64 = query_scalar(
                    r#"
                    SELECT retention_rank FROM (
                        SELECT id, ROW_NUMBER() OVER (
                            ORDER BY occurred_at DESC, created_at DESC, id DESC
                        ) AS retention_rank
                        FROM yunxi_memories
                    ) ranked
                    WHERE id = $1
                    "#,
                )
                .bind(protected_id.into_uuid())
                .fetch_one(&pool)
                .await
                .expect("recency rank of the protected row");
                assert!(
                    recency_rank > 1,
                    "precondition: the protected row is not the newest"
                );
                let cap = usize::try_from(recency_rank - 1).unwrap_or(1);
                store
                    .cleanup_with_limits(now, 365, cap)
                    .await
                    .expect("capacity cleanup");

                let protected_kept: i64 = query_scalar(
                    "SELECT COUNT(*) FROM yunxi_memories WHERE id = $1 AND importance >= $2",
                )
                .bind(protected_id.into_uuid())
                .bind(i16::from(MEMORY_PROTECTED_IMPORTANCE))
                .fetch_one(&pool)
                .await
                .expect("count protected id");
                assert_eq!(
                    protected_kept, 1,
                    "protected row must never be capacity-evicted \
                     (recency-only rank {recency_rank} would fall past cap {cap})"
                );

                let remaining = store
                    .recall(&MemoryQuery::new_truncating(
                        MemoryScope::Person(person_id),
                        "",
                        32,
                    ))
                    .await
                    .expect("recall after cap");
                assert!(
                    remaining.iter().any(|memory| memory.id() == protected_id),
                    "recall must still see the protected row: {:?}",
                    remaining
                        .iter()
                        .map(|memory| (memory.id(), memory.kind(), memory.importance()))
                        .collect::<Vec<_>>()
                );
                assert!(
                    remaining
                        .iter()
                        .any(|memory| memory.importance() >= MEMORY_PROTECTED_IMPORTANCE),
                    "protected band must survive a cap that newer chatter overflows"
                );

                for id in [person_id, leftover_person] {
                    query("DELETE FROM yunxi_memories WHERE scope_id = $1")
                        .bind(id.into_uuid())
                        .execute(&pool)
                        .await
                        .expect("cleanup fixtures");
                    query("DELETE FROM yunxi_persons WHERE id = $1")
                        .bind(id.into_uuid())
                        .execute(&pool)
                        .await
                        .expect("cleanup person");
                }
            });
    }

    /// 约束定义里的字符串字面量：`kind = ANY (ARRAY['conversation'::text, ...])` 拆成
    /// `["conversation", ...]`。用来做"库里有没有 Core 不认识的取值"这个反方向比对。
    fn quoted_literals(definition: &str) -> Vec<String> {
        definition
            .split('\'')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect()
    }

    /// 建表语句里的白名单与边界必须**全部来自 Core**（审计 A9）。
    /// 这条不需要数据库：它钉的是"我们拼出来的 DDL 文本"。真库上已有的约束另有一条
    /// 用例比对（`every_core_memory_kind_and_boundary_value_is_accepted_by_the_schema`），
    /// 因为 `CREATE TABLE IF NOT EXISTS` 只对**新库**生效，老库的约束是历史遗留。
    #[test]
    fn core_memory_ddl_lists_every_core_kind_and_bound() {
        let ddl = super::core_memory_table_ddl();
        for kind in MemoryKind::ALL {
            assert!(
                ddl.contains(&format!("'{}'", kind.as_str())),
                "建表语句少了类别 {}：{ddl}",
                kind.as_str()
            );
        }
        for scope_kind in yunxi_core::MemoryScopeKind::ALL {
            assert!(
                ddl.contains(&format!("'{}'", scope_kind.as_str())),
                "建表语句少了作用域 {}：{ddl}",
                scope_kind.as_str()
            );
        }
        assert!(
            ddl.contains(&format!("BETWEEN 1 AND {}", MAX_MEMORY_CONTENT_BYTES)),
            "正文边界没有跟着 Core 走：{ddl}"
        );
        assert!(
            ddl.contains(&format!("BETWEEN 0 AND {}", MAX_MEMORY_IMPORTANCE)),
            "重要度边界没有跟着 Core 走：{ddl}"
        );
        // `subject` 那条是**后加的**约束（`ADD CONSTRAINT ... NOT VALID`），不在这段文本里，
        // 所以它由库里那条比对用例负责；这里只保证没人在建表语句里再写一份旧边界。
        assert!(
            !ddl.contains("BETWEEN 1 AND 64"),
            "不允许在建表语句里写死 subject 边界：{ddl}"
        );
    }

    /// 真库上**每一种** `MemoryKind` 与每个边界值都能写进去。
    ///
    /// 这是 A9 要的那条钉子：Core 加了新类别，如果 SQL 的 CHECK 白名单没跟上（老库的约束
    /// 不会因为 `CREATE TABLE IF NOT EXISTS` 而更新），症状会是"上线后第一次写入被拒"。
    /// 这条用例在真库上把每种类别都写一遍，并顺带比对人库里**已存在**的约束文本与 Core 的
    /// 白名单/边界是否一致——不一致就说明缺一次迁移。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn every_core_memory_kind_and_boundary_value_is_accepted_by_the_schema() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                // 一、库里**已经存在**的约束文本，必须与 Core 的白名单/边界逐条对得上。
                let constraints: Vec<(String, String)> = sqlx_core::query_as::query_as(
                    "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint
                      WHERE conrelid = 'yunxi_memories'::regclass
                        AND contype = 'c'
                      ORDER BY conname",
                )
                .fetch_all(&pool)
                .await
                .expect("should read the live check constraints");
                let find = |name: &str| {
                    constraints
                        .iter()
                        .find(|(constraint, _)| constraint == name)
                        .map(|(_, definition)| definition.clone())
                        .unwrap_or_else(|| panic!("库里没有约束 {name}：{constraints:?}"))
                };
                let kind_check = find("yunxi_memories_kind_check");
                for kind in MemoryKind::ALL {
                    assert!(
                        kind_check.contains(&format!("'{}'", kind.as_str())),
                        "库里的 kind 约束少了 {}（Core 加了类别但没写迁移？）：{kind_check}",
                        kind.as_str()
                    );
                }
                // 反方向也要查：库是**独立的一份记录**，它多出来的字面量意味着 Core 的穷举表
                // 漏了东西（那种类别目前能写进去，但 Core 不认识它）。CI 上是新库、两边同源，
                // 所以这条主要在对**已有库**（本地测试库、生产）跑时发挥作用。
                for literal in quoted_literals(&kind_check) {
                    assert!(
                        MemoryKind::ALL.iter().any(|kind| kind.as_str() == literal),
                        "库里的 kind 约束有 Core 不认识的取值 {literal}：{kind_check}"
                    );
                }
                let scope_check = find("yunxi_memories_scope_kind_check");
                for scope_kind in yunxi_core::MemoryScopeKind::ALL {
                    assert!(
                        scope_check.contains(&format!("'{}'", scope_kind.as_str())),
                        "库里的 scope_kind 约束少了 {}：{scope_check}",
                        scope_kind.as_str()
                    );
                }
                assert!(
                    find("yunxi_memories_content_check")
                        .contains(&format!("<= {MAX_MEMORY_CONTENT_BYTES}")),
                    "库里的正文边界与 Core 不一致"
                );
                assert!(
                    find("yunxi_memories_importance_check")
                        .contains(&format!("<= {MAX_MEMORY_IMPORTANCE}")),
                    "库里的重要度边界与 Core 不一致"
                );
                assert!(
                    find("yunxi_memories_subject_check")
                        .contains(&format!("<= {MAX_MEMORY_SUBJECT_BYTES}")),
                    "库里的 subject 边界与 Core 不一致"
                );

                // 二、每种类别 + 每个边界值真的能写进去（真写入、真读回）。
                let person_id = PersonId::new();
                let scope = MemoryScope::Person(person_id);
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");
                let now = Utc::now();
                for kind in MemoryKind::ALL {
                    for importance in [0, MAX_MEMORY_IMPORTANCE] {
                        // 正文也顶到边界：多字节字符按**字节**算，正好 8192 字节。
                        let content = "汉".repeat(MAX_MEMORY_CONTENT_BYTES / 3);
                        assert_eq!(content.len(), MAX_MEMORY_CONTENT_BYTES - 2);
                        let draft = MemoryDraft::new(scope, kind, content, now)
                            .expect("草稿要能建起来")
                            .with_importance(importance)
                            .expect("边界重要度要合法");
                        let saved = store.remember(&draft).await.unwrap_or_else(|error| {
                            panic!(
                                "类别 {} 写不进去（SQL 白名单漏了？）：{error}",
                                kind.as_str()
                            )
                        });
                        assert_eq!(saved.kind(), kind);
                        assert_eq!(saved.importance(), importance);
                        assert_eq!(saved.content().len(), MAX_MEMORY_CONTENT_BYTES - 2);
                        store
                            .forget(scope, saved.id())
                            .await
                            .expect("should clean up the probe row");
                    }
                }
                // `subject` 顶到 64 字节也要能写、能读（21 个三字节汉字 + 1 个 ASCII）。
                let mut subject = "称".repeat(MAX_MEMORY_SUBJECT_BYTES / 3);
                subject.push('x');
                assert_eq!(subject.len(), MAX_MEMORY_SUBJECT_BYTES);
                let saved = yunxi_core::remember_standing_requirement(
                    &store,
                    person_id,
                    &subject,
                    "边界 subject",
                    now,
                )
                .await
                .expect("64 字节的 subject 要能写");
                assert_eq!(saved.subject(), Some(subject.as_str()));
                store
                    .forget(scope, saved.id())
                    .await
                    .expect("should clean up the probe row");
            });
    }

    ///
    /// 这条以前是 `memory::tests::normalized_postgres_storage_round_trips`（CI 按名字
    /// 跑它）：legacy 那套新建一个 `MemoryManager` 来代表"另一个进程"，证明记忆**真的
    /// 落库了**而不是只活在第一个实例的内存里。`MemoryManager` 退役后那个实现消失了，
    /// 但它验证的性质对 Core 同样关键——`PostgresMemoryStore` 现在才是有状态的
    /// 那一处（`recall`/`cleanup`/`backfill` 都在它上面），"写进 A 实例、B 实例读得到"
    /// 必须继续成立。
    ///
    /// 两个实例共用同一个连接池是刻意的：池不是被测对象，**有没有实例内的记忆缓存**才是。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn normalized_postgres_storage_round_trips() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");

                let person_id = PersonId::new();
                let scope = MemoryScope::Person(person_id);
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");

                let writer = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                writer
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");
                let content = format!("PostgreSQL roundtrip {}", Uuid::new_v4().simple());
                let draft =
                    MemoryDraft::new(scope, MemoryKind::Conversation, content.clone(), Utc::now())
                        .expect("should build roundtrip memory")
                        .with_importance(60)
                        .and_then(|draft| draft.with_tags(["postgres", "roundtrip"]))
                        .expect("should enrich roundtrip memory");
                let written = writer
                    .remember(&draft)
                    .await
                    .expect("should persist memory to PostgreSQL");

                // 第二个实例没有任何本地状态，等价于"另一个进程/重启之后"。
                let reloaded = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                let text_query = MemoryQuery::new(scope, content.clone(), 3).expect("valid query");
                let found = reloaded
                    .recall(&text_query)
                    .await
                    .expect("a fresh store instance should read the persisted memory")
                    .into_iter()
                    .find(|memory| memory.id() == written.id())
                    .expect("刚写入的记忆必须能被另一个实例读回");
                assert_eq!(found.content(), content.as_str());
                assert_eq!(found.importance(), 60);
                assert_eq!(found.tags(), ["postgres", "roundtrip"]);
                assert_eq!(found.kind(), MemoryKind::Conversation);

                // 不依赖关键词的那条召回路径也要看得到它（空查询按重要度/时间取候选，
                // 自主查询走的就是这条路）。
                let unscoped = MemoryQuery::new(scope, "", 8).expect("valid query");
                assert!(
                    reloaded
                        .recall(&unscoped)
                        .await
                        .expect("importance-ordered recall should succeed")
                        .iter()
                        .any(|memory| memory.id() == written.id()),
                    "不依赖关键词的召回路径也要能看到它"
                );

                // 收尾：删掉本用例的行，避免污染共享测试库。
                assert!(
                    reloaded
                        .forget(scope, written.id())
                        .await
                        .expect("forget should succeed")
                );
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean canonical person owner");
            });
    }

    /// **记忆来源真的落了库、也能读回来，认不出的值读成"未知"。**
    ///
    /// 这条是"给记忆加来源"那批改动的**真库那一半**：本机没库时，列名写错、五处
    /// SELECT 里漏一处、INSERT 的绑定顺序错位，编译与单测都不会报——只有真跑一次
    /// 才知道。它同时钉住"来源未知必须是未知"：认不出的值读成 `None`（回退到最保守
    /// 的证据档），既不能被当成某一档，也不能让整次召回失败。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn core_memory_source_round_trips_and_unknown_stays_unknown() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let person_id = PersonId::new();
                let scope = MemoryScope::Person(person_id);
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");
                let writer = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                writer
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                // ① 带来源：必须原样读回。
                let tagged_marker = format!("带来源 {}", Uuid::new_v4().simple());
                let tagged = MemoryDraft::new(
                    scope,
                    MemoryKind::Conversation,
                    tagged_marker.clone(),
                    Utc::now(),
                )
                .expect("valid draft")
                .with_source(MindSource::Conversation);
                let tagged_written = writer.remember(&tagged).await.expect("remember tagged");
                assert_eq!(tagged_written.source(), Some(MindSource::Conversation));

                // ② 不带来源 = 未知，不是某一档。
                let untagged_marker = format!("来源不明 {}", Uuid::new_v4().simple());
                let untagged =
                    MemoryDraft::new(scope, MemoryKind::Fact, untagged_marker.clone(), Utc::now())
                        .expect("valid draft");
                let untagged_written = writer.remember(&untagged).await.expect("remember untagged");
                assert_eq!(untagged_written.source(), None);

                // 另一实例读回（等价于另一个进程/重启之后）。
                let reader = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                let recall = |marker: String| {
                    let reader = &reader;
                    async move {
                        reader
                            .recall(&MemoryQuery::new(scope, marker, 4).expect("valid query"))
                            .await
                            .expect("recall should succeed")
                    }
                };
                let found = recall(tagged_marker.clone())
                    .await
                    .into_iter()
                    .find(|memory| memory.id() == tagged_written.id())
                    .expect("带来源的记忆必须读得回来");
                assert_eq!(
                    found.source(),
                    Some(MindSource::Conversation),
                    "来源必须在库里原样往返"
                );
                let found = recall(untagged_marker.clone())
                    .await
                    .into_iter()
                    .find(|memory| memory.id() == untagged_written.id())
                    .expect("不带来源的记忆必须读得回来");
                assert_eq!(found.source(), None, "没写来源就是未知");

                // ③ 认不出的值：读成"未知"，而且**不让召回失败**。
                query("UPDATE yunxi_memories SET source = 'nonsense' WHERE id = $1")
                    .bind(tagged_written.id().into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should be able to plant an unrecognized source");
                let found = recall(tagged_marker)
                    .await
                    .into_iter()
                    .find(|memory| memory.id() == tagged_written.id())
                    .expect("认不出来源也不该让这条记忆消失");
                assert_eq!(
                    found.source(),
                    None,
                    "认不出的来源必须读成未知，而不是猜成某一档"
                );

                assert!(
                    reader
                        .forget(scope, tagged_written.id())
                        .await
                        .expect("forget tagged")
                );
                assert!(
                    reader
                        .forget(scope, untagged_written.id())
                        .await
                        .expect("forget untagged")
                );
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean canonical person owner");
            });
    }

    /// 类别过滤必须发生在**取数**里，而不是召回之后（审计 A8）。
    ///
    /// 场景正是模型会构造的那种：库里有很多条**别的类别**的记忆也含这个词，而她要找的
    /// 那一类只有一条、还更旧。把类别推给查询，取数窗口里就只有目标类别，排序也在该类
    /// 之内进行；改成"召回之后再筛"，窗口会先被别的类别占满、排序也按别类排，
    /// `results[0]` 就不再是她要的那条。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn kind_scoped_recall_ranks_within_the_wanted_kind_only() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let person_id = PersonId::new();
                let scope = MemoryScope::Person(person_id);
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let token = Uuid::new_v4().simple().to_string();
                let now = Utc::now();
                // 先写目标类别（更旧、重要度更低），再写一批**更新更重要**的别类记忆，
                // 它们都含同一个词。
                let wanted = store
                    .remember(
                        &MemoryDraft::new(
                            scope,
                            MemoryKind::Preference,
                            format!("爵士偏好 {token}"),
                            now - Duration::days(30),
                        )
                        .expect("should build the preference memory")
                        .with_importance(50)
                        .expect("should set importance"),
                    )
                    .await
                    .expect("should persist the preference memory");
                let mut noise_ids = Vec::new();
                for index in 0..6 {
                    let noise = store
                        .remember(
                            &MemoryDraft::new(
                                scope,
                                MemoryKind::Conversation,
                                format!("爵士话题闲聊 {token} 第 {index} 条"),
                                now - Duration::minutes(i64::from(index)),
                            )
                            .expect("should build the conversation memory")
                            .with_importance(90)
                            .expect("should set importance"),
                        )
                        .await
                        .expect("should persist the conversation memory");
                    noise_ids.push(noise.id());
                }

                let query_input = MemoryQuery::new(scope, format!("爵士 {token}"), 2)
                    .expect("valid query")
                    .with_kinds([MemoryKind::Preference]);
                let recalled = store
                    .recall(&query_input)
                    .await
                    .expect("kind scoped recall should succeed");
                assert!(
                    !recalled.is_empty(),
                    "库里有一条该类记忆，按类别查就该拿到它"
                );
                assert!(
                    recalled
                        .iter()
                        .all(|memory| memory.kind() == MemoryKind::Preference),
                    "按类别查不许混进别的类别：{:?}",
                    recalled
                        .iter()
                        .map(|memory| memory.kind().as_str())
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    recalled[0].id(),
                    wanted.id(),
                    "该类里与查询词相关的那条要排在第一位（后置筛选会先被别类占满）"
                );

                store
                    .forget(scope, wanted.id())
                    .await
                    .expect("forget should succeed");
                for id in noise_ids {
                    store
                        .forget(scope, id)
                        .await
                        .expect("forget should succeed");
                }
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean up isolated person");
            });
    }

    /// Narrow queries must not backfill the prompt with unrelated background.
    ///
    /// Phase 4 kills the old "fill to 32" behaviour that produced the
    /// 「差一点」incident. A unique `needle-<hex>` token lives in 3 of 20 rows;
    /// semantic ranking should return those 3 (or fewer), never the 17
    /// disjoint background rows. The kill switch
    /// (`semantic_retrieval_enabled = false`) still backfills.
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn narrow_query_returns_only_the_matching_rows() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");

                let person_id = PersonId::new();
                let scope = MemoryScope::Person(person_id);
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");

                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let token = Uuid::new_v4().simple().to_string();
                let needle = format!("needle-{token}");
                let now = Utc::now();
                let mut matched_ids = Vec::new();
                for index in 0..20 {
                    // 只有前 3 行含 needle；其余行的内容与查询词没有任何共同词。
                    let (content, importance) = if index < 3 {
                        (format!("user prefers {needle} schedule {index}"), 30)
                    } else {
                        (format!("unrelated background item {index}"), 50)
                    };
                    let draft = MemoryDraft::new(
                        scope,
                        MemoryKind::Conversation,
                        content,
                        now - Duration::minutes(i64::from(index)),
                    )
                    .expect("should build seed memory")
                    .with_importance(importance)
                    .expect("should set seed importance");
                    let written = store.remember(&draft).await.expect("should persist seed");
                    if index < 3 {
                        matched_ids.push(written.id());
                    }
                }

                let query_input = MemoryQuery::new(scope, needle.clone(), 32).expect("valid query");
                let recalled = store
                    .recall(&query_input)
                    .await
                    .expect("narrow query recall should succeed");

                assert!(
                    recalled.len() <= 3,
                    "窄查询不得用背景行把提示词灌满（差一点事故）：got {} {:?}",
                    recalled.len(),
                    recalled
                        .iter()
                        .map(yunxi_core::Memory::content)
                        .collect::<Vec<_>>()
                );
                for id in &matched_ids {
                    assert!(
                        recalled.iter().any(|memory| memory.id() == *id),
                        "真正与查询词相关的那几条必须在结果里：missing {id} in {:?}",
                        recalled
                            .iter()
                            .map(|memory| (memory.id(), memory.content()))
                            .collect::<Vec<_>>()
                    );
                }
                assert!(
                    recalled
                        .iter()
                        .all(|memory| !memory.content().contains("unrelated background")),
                    "不该夹带 background item：{:?}",
                    recalled
                        .iter()
                        .map(yunxi_core::Memory::content)
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    recalled.len(),
                    matched_ids.len(),
                    "只该留下命中行，不该夹带 background item"
                );

                // 收尾：删掉本用例的行，避免污染共享测试库。
                for id in recalled.into_iter().map(|memory| memory.id()) {
                    store
                        .forget(scope, id)
                        .await
                        .expect("forget should succeed");
                }
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean canonical person owner");
            });
    }

    /// 临时只读诊断（不提交）：用生产真实库 + 生产 embed 服务，逐个查询比对
    /// "接查询词（新）"与"旧行为（词面/语义相关集 + 补满背景）"的候选集差异。
    ///
    /// 只读，不写任何行。`KOVI_DIAG_QUERIES` 用 `||` 分隔查询词；
    /// `KOVI_DIAG_LIMIT` 给 limit（默认 32）。
    #[test]
    #[ignore = "manual production diagnostic"]
    fn production_recall_diagnostic_is_read_only() {
        let queries: Vec<String> = std::env::var("KOVI_DIAG_QUERIES")
            .expect("set KOVI_DIAG_QUERIES")
            .split("||")
            .map(str::to_owned)
            .collect();
        let limit: usize = std::env::var("KOVI_DIAG_LIMIT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(32);
        kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async move {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("connect");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities.initialize_schema().await.expect("identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store.initialize_schema().await.expect("memory schema");
                // 不用 `recall_embedding_client()`：它走全局配置（测试态路径写死在构建机的
                // 源码目录里），在服务器上必然 panic。诊断直接按环境变量建客户端。
                let embedding = Some(EmbeddingClient::with_endpoint(
                    &std::env::var("KOVI_DIAG_EMBED_URL")
                        .unwrap_or_else(|_| "http://127.0.0.1:6112".to_owned()),
                    &std::env::var("KOVI_DIAG_EMBED_MODEL")
                        .unwrap_or_else(|_| "bge-small-zh-v1.5".to_owned()),
                ));
                println!(
                    "DIAG embedding_client={}",
                    embedding.as_ref().map(|c| c.model()).unwrap_or("<none>")
                );

                let scopes: Vec<(String, OptionalUuid)> = match std::env::var("KOVI_DIAG_SCOPE")
                {
                    Ok(raw) => vec![("given".to_owned(), OptionalUuid::parse(&raw))],
                    Err(_) => {
                        let rows = query(
                            "SELECT scope_kind, scope_id::text AS scope_id, COUNT(*) AS n
                             FROM yunxi_memories GROUP BY 1, 2 ORDER BY n DESC",
                        )
                        .fetch_all(&pool)
                        .await
                        .expect("scope list");
                        rows.into_iter()
                            .map(|row| {
                                let kind: String = row.get("scope_kind");
                                let id: Option<String> = row.get("scope_id");
                                let n: i64 = row.get("n");
                                (format!("{kind}/{}/{n}rows", id.as_deref().unwrap_or("global")), OptionalUuid::parse(
                                    id.as_deref().unwrap_or(""),
                                ))
                            })
                            .collect()
                    }
                };
                for (label, scope) in scopes {
                    let Some(memory_scope) = scope.to_scope() else {
                        continue;
                    };
                    for text in &queries {
                        let new_query =
                            MemoryQuery::new_truncating(memory_scope, text.clone(), limit);
                        let new_result = store.recall(&new_query).await.expect("new recall");
                        // 旧行为 = 只取"相关集"、不补背景。用同一套相关集逻辑手工重建：
                        // 词面命中 ∪ 语义命中（都过阈值）。
                        let semantic = match embedding.as_ref() {
                            Some(client) => store
                                .semantic_candidates(
                                    &mut pool.begin().await.expect("tx"),
                                    client,
                                    memory_scope,
                                    text,
                                    0,
                                    memory_candidate_limit(limit),
                                )
                                .await
                                .expect("semantic"),
                            None => Vec::new(),
                        };
                        let semantic_ids: std::collections::HashSet<Uuid> =
                            semantic.iter().map(|(id, _)| *id).collect();
                        let rows = query(
                            "SELECT id, content FROM yunxi_memories
                             WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                             ORDER BY occurred_at DESC, id DESC",
                        )
                        .bind(match memory_scope {
                            MemoryScope::Person(_) => "person",
                            MemoryScope::Conversation(_) => "conversation",
                            MemoryScope::Global => "global",
                        })
                        .bind(scope.0)
                        .fetch_all(&pool)
                        .await
                        .expect("lexical scan");
                        let mut related: Vec<Uuid> = Vec::new();
                        for row in rows {
                            let id: Uuid = row.get("id");
                            let content: String = row.get("content");
                            if semantic_ids.contains(&id)
                                || text_relevance(&content, &[], text) > 0
                            {
                                related.push(id);
                            }
                        }
                        let new_ids: std::collections::HashSet<Uuid> =
                            new_result.iter().map(|m| m.id().into_uuid()).collect();
                        let related_set: std::collections::HashSet<Uuid> =
                            related.iter().copied().collect();
                        let overlap = new_ids.intersection(&related_set).count();
                        println!(
                            "DIAG scope={label} query={text:?} new={} semantic_hits={} lexical_or_semantic={} overlap_with_related={} new_only={} related_only={}",
                            new_result.len(),
                            semantic_ids.len(),
                            related.len(),
                            overlap,
                            new_ids.len() - overlap,
                            related.len().saturating_sub(overlap),
                        );
                    }
                }
            });
    }

    /// 诊断用的作用域参数（`global` / 空值 / 具体 uuid）。
    struct OptionalUuid(Option<Uuid>);

    impl OptionalUuid {
        fn parse(raw: &str) -> Self {
            Self(Uuid::parse_str(raw).ok())
        }

        fn to_scope(&self) -> Option<MemoryScope> {
            Some(match self.0 {
                Some(value) => MemoryScope::Conversation(ConversationId::from_uuid(value)),
                None => MemoryScope::Global,
            })
        }
    }

    #[test]
    fn memory_candidate_window_stays_bounded() {
        assert_eq!(memory_candidate_limit(1), 4);
        assert_eq!(memory_candidate_limit(8), 32);
        assert_eq!(memory_candidate_limit(32), 128);
        assert_eq!(memory_candidate_limit(usize::MAX), 128);
    }

    /// **外层 `LIMIT` 必须覆盖最坏情况的并集**，否则它会变成一次按重要度的截断。
    ///
    /// 主查询的三条分支各自最多返回 `lexical + lexical + semantic` 行；外层一旦
    /// 小于这个数，被丢掉的按 `importance DESC` 决定——而设计上重要度只是
    /// 第三顺位（`memory_rank` 的顺序是词面 → 语义 → 重要度 → 新鲜度）。
    /// 语义那支曾经不截断，于是这条不变式被违反，相似度排名在外层被整个抹掉。
    #[test]
    fn the_outer_limit_covers_the_worst_case_union() {
        for limit in [0_usize, 1, 2, 8, 32, 100, 1_000, usize::MAX] {
            let limits = candidate_limits(limit);
            let worst_case = limits.lexical * LEXICAL_BRANCHES + limits.semantic;
            assert!(
                limits.total >= worst_case,
                "limit={limit} 时外层上限 {} 小于最坏并集 {worst_case}——它会按重要度截断",
                limits.total
            );
            assert_eq!(
                limits.semantic, limits.lexical,
                "四条分支的预算应当同量级：某一条特别大就会把另外几条挤出去"
            );
        }
    }

    /// **SQL 里真实有几条取数分支，必须与 `LEXICAL_BRANCHES` 对上。**
    ///
    /// 这条是给"加了一条分支却忘了改常数"准备的：常数同时出现在
    /// `total` 与不变式两侧，所以光靠那条不变式，把常数改小反而**两边一起变小**、
    /// 照样自洽（写这条之前正好踩了一次）。只有数 SQL 才能把它们钉在一起。
    #[test]
    fn the_declared_branch_count_matches_the_query() {
        // 每条取数分支都从 `yunxi_memories` 取数：词面四支 + 语义一支。
        let branches = RECALL_CANDIDATES_SQL.matches("FROM yunxi_memories").count();
        assert_eq!(
            branches,
            LEXICAL_BRANCHES + 1,
            "SQL 里有 {branches} 条取数分支，而 LEXICAL_BRANCHES={LEXICAL_BRANCHES} \
             声明的是 {} 条词面 + 1 条语义——加/删分支时两处要一起改",
            LEXICAL_BRANCHES
        );
    }

    /// **语义候选按相似度截断**，而不是把整窗都交出去。
    ///
    /// 这是那次缺陷的直接回归网：不截断时这一支会灌满并集，
    /// 外层的按重要度截断就把相似度排名抹掉了。
    #[test]
    fn semantic_candidates_are_truncated_by_similarity() {
        let ids: Vec<Uuid> = (0..10).map(|_| Uuid::new_v4()).collect();
        // 相似度与 id 顺序刻意相反：截断必须按相似度，不是按 id。
        let scored: Vec<(Uuid, f32)> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| (*id, index as f32 / 10.0))
            .collect();

        let top = top_semantic_candidates(scored.clone(), 3);
        assert_eq!(top.len(), 3, "必须截断到 limit");
        // 取到的是相似度最高的三条，且降序。
        assert_eq!(top[0].0, ids[9]);
        assert_eq!(top[1].0, ids[8]);
        assert_eq!(top[2].0, ids[7]);

        // limit 大于候选数时不截断（也不 panic）。
        assert_eq!(top_semantic_candidates(scored.clone(), 99).len(), 10);
        // limit 为 0 时给空集。
        assert!(top_semantic_candidates(scored, 0).is_empty());
    }

    /// **植入式真值探针：先埋答案，再看检索找不找得回来。**
    ///
    /// 为什么需要它：检索质量平时**没有标注**——没人知道"这一轮本该想起哪几条"，
    /// 于是任何"换个排序 / 换个融合会不会更好"的改动都**无法证伪**
    /// （上一轮就因为这条理由否决了一次排序改动）。植入式真值绕开这件事：
    /// 答案是我们自己埋的，召回率与精确率第一次成为可以算的数。
    ///
    /// 夹具刻意让**干扰项更新、更重要、并且共享一部分字面**（同一个话题词）：
    /// 只有这样，"靠重要度和新鲜度就能赢"的排序才会露馅。埋下的那几条故意更旧、
    /// 重要度更低——**排名必须真的看相关性**。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn planted_facts_survive_high_importance_distractors() {
        use yunxi_core::verifier::{ProbeTally, planted_truth};

        // 计划 §8.3 D2 的判据。
        const MIN_RECALL: f64 = 0.8;
        const MIN_PRECISION: f64 = 0.9;
        const TOPICS: usize = 5;
        /// 每个话题埋几条（这就是"该找回的集合"）。
        const PER_TOPIC: usize = 2;
        const TOP_K: usize = PER_TOPIC;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let person_id = PersonId::new();
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");
                let scope = MemoryScope::Person(person_id);
                let now = Utc::now();
                // 每次跑都换一套标记：同一个库里的旧行不该影响这一轮的判定。
                let run = Uuid::new_v4().simple().to_string();

                // 每个话题：埋 PER_TOPIC 条**更旧、更不重要**的真值记忆。
                // 话题词用「风铃草 / 星野 / 紫苏 / 松果 / 陶笛」这类不常见词，
                // 免得和别的夹具串味。
                let topics = ["风铃草", "星野", "紫苏", "松果", "陶笛"];
                let mut planted: Vec<(String, Vec<Uuid>)> = Vec::new();
                for (index, topic) in topics.iter().enumerate().take(TOPICS) {
                    let mut ids = Vec::new();
                    for slot in 0..PER_TOPIC {
                        let memory = store
                            .remember(
                                &MemoryDraft::new(
                                    scope,
                                    MemoryKind::Fact,
                                    format!("{topic}偏好记录 {run} 第 {slot} 条"),
                                    now - Duration::days(200),
                                )
                                .expect("should build the planted memory")
                                .with_importance(20)
                                .expect("should set importance"),
                            )
                            .await
                            .expect("should persist the planted memory");
                        ids.push(memory.id().into_uuid());
                    }
                    let _ = index;
                    planted.push(((*topic).to_owned(), ids));
                }

                // 干扰项：**更新、更重要**，而且共享话题词之外的常见字。
                // 它们与查询词有词面重叠时才会被召回，正好用来压精确率。
                for index in 0..12 {
                    store
                        .remember(
                            &MemoryDraft::new(
                                scope,
                                MemoryKind::Conversation,
                                format!("今天聊天记录 {run} 第 {index} 条 聊聊天气和吃饭"),
                                now - Duration::minutes(i64::from(index)),
                            )
                            .expect("should build the distractor")
                            .with_importance(95)
                            .expect("should set importance"),
                        )
                        .await
                        .expect("should persist the distractor");
                }

                let mut tally = ProbeTally::default();
                for (topic, ids) in &planted {
                    let query_input = MemoryQuery::new(scope, format!("{topic} {run}"), TOP_K)
                        .expect("valid query");
                    let recalled = store
                        .recall(&query_input)
                        .await
                        .expect("recall should succeed");
                    let recalled_ids: Vec<Uuid> = recalled
                        .iter()
                        .map(|memory| memory.id().into_uuid())
                        .collect();
                    tally.planted += ids.len();
                    tally.recalled += ids.iter().filter(|id| recalled_ids.contains(id)).count();
                    tally.retrieved += recalled_ids.len();
                    tally.relevant += recalled_ids.iter().filter(|id| ids.contains(id)).count();
                    // 话题之间不许串味：埋别的也只是"相关"，但这里按话题分开算，
                    // 所以把别的话题的命中算作不相关（对精确率更严）。
                }

                let verdict =
                    planted_truth(tally.recall(), tally.precision(), MIN_RECALL, MIN_PRECISION);
                assert!(
                    verdict.passed(),
                    "植入式真值判据没过：{verdict:?}（账：{tally:?}）"
                );

                // 收尾：这一轮埋的与干扰项都不留（同一个库会被别的用例看到）。
                for (_, ids) in &planted {
                    for id in ids {
                        store
                            .forget(scope, yunxi_core::MemoryId::from_uuid(*id))
                            .await
                            .expect("forget should succeed");
                    }
                }
            });
    }

    /// 同分按 id 升序（与改动前的写法逐字一致），否则同一批候选会随哈希顺序换序。
    #[test]
    fn semantic_candidates_break_ties_by_id() {
        let low = Uuid::from_u128(1);
        let high = Uuid::from_u128(2);
        let scored = vec![(high, 0.5_f32), (low, 0.5)];
        let top = top_semantic_candidates(scored, 2);
        assert_eq!(top[0].0, low, "同分时 id 小的在前");
        assert_eq!(top[1].0, high);
    }

    #[test]
    fn semantic_discovery_keeps_topic_runs_and_drops_yidian_bigrams() {
        let (needle, terms) = recall_lexical_probe("差一点", false);
        assert!(
            needle.is_empty(),
            "semantic path must not STRPOS the full query as a match-all skip"
        );
        assert!(
            terms.iter().any(|term| term == "差一点"),
            "whole chatter run must still be discoverable: {terms:?}"
        );
        assert!(
            !terms.iter().any(|term| term == "一点" || term == "差一"),
            "semantic discovery must not emit the production bigrams: {terms:?}"
        );

        let (legacy_needle, legacy_terms) = recall_lexical_probe("差一点", true);
        assert_eq!(legacy_needle, "差一点");
        assert!(
            legacy_terms.iter().any(|term| term == "一点"),
            "kill switch keeps the old bigram path: {legacy_terms:?}"
        );

        let run = "aa11bb22cc33dd44ee55ff6677889900";
        let query = format!("风铃草 {run}");
        let (_, planted) = recall_lexical_probe(&query, false);
        assert!(
            planted.iter().any(|term| term == "风铃草"),
            "planted topic must enter the coverage branch: {planted:?}"
        );
        assert!(
            planted.iter().any(|term| term == run),
            "run marker must enter the coverage branch: {planted:?}"
        );
    }

    #[test]
    fn lexical_matching_handles_cjk_without_whitespace_and_tags() {
        // 词面相关性是 Core 排序的一部分（legacy 侧的 `matches_text` 随兼容层一起退役）。
        let content = "用户喜欢爵士音乐";
        let tags = vec!["夜间偏好".to_owned()];
        assert!(text_relevance(content, &tags, "喜欢音乐") > 0);
        assert!(text_relevance(content, &tags, "夜间偏好") > 0);
        assert_eq!(text_relevance(content, &tags, "%"), 0);
    }

    /// **召回账本记的是"真正决定名次的那几个分量"。**
    ///
    /// 钉两件事：① 名次是 0 起的连续序号；② 分量与 `memory_rank` **同源**——
    /// 改了排序公式却不改账本，训练数据就与当时的策略漂开了，而漂开的数据训不出能用的
    /// reranker（这正是这个账本存在的理由）。
    #[test]
    fn recall_event_records_rank_and_the_components_that_decided_it() {
        let scope = MemoryScope::Person(PersonId::new());
        let now = Utc::now();
        let matching = test_memory(scope, "用户喜欢爵士音乐", 40, now - Duration::days(1));
        let unrelated = test_memory(scope, "今天天气不错", 90, now - Duration::days(400));
        let mut memories = vec![matching, unrelated];
        let semantic = std::collections::HashMap::from([(memories[1].id().into_uuid(), 0.93_f32)]);
        rank_memories(&mut memories, "爵士音乐", &semantic);

        let query = MemoryQuery::new_truncating(scope, "爵士音乐", 8);
        let event = recall_event(&query, &memories, &semantic, 137, now);

        assert_eq!(event.pool_size, 137, "候选池大小是诊断候选饥饿的依据");
        assert_eq!(event.policy_version, RECALL_POLICY_VERSION);
        assert_eq!(event.query_text, "爵士音乐");
        assert_eq!(
            event
                .records
                .iter()
                .map(|record| record.rank)
                .collect::<Vec<_>>(),
            vec![0, 1],
            "名次必须是 0 起的连续序号"
        );
        for (record, memory) in event.records.iter().zip(memories.iter()) {
            assert_eq!(record.memory_id, memory.id().into_uuid());
            assert_eq!(
                (
                    record.lexical,
                    record.semantic_millis,
                    record.importance,
                    record.freshness
                ),
                memory_rank(memory, "爵士音乐", now, &semantic),
                "账本里的分量必须与排序用的是同一份"
            );
        }
        assert!(
            event.records[0].lexical > 0,
            "词面命中的那条应排第一（这条不成立说明排序规则变了）"
        );
        assert_eq!(event.records[0].memory_id, memories[0].id().into_uuid());
    }

    /// **账本要能往返，而且删除记忆必须级联删掉它。**
    ///
    /// 前半段钉字段落库正确（含 `used` 初始为 NULL——"有没有被用上"是后面回填的），
    /// 后半段钉删除屏障：**用户删记忆时账本行跟着走**，否则训练集里会留下
    /// 已删除用户的内容痕迹——这条是隐私边界，不能靠人记得清。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn recall_log_round_trips_and_cascades_with_the_memory() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let person_id = PersonId::new();
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should insert person");
                let scope = MemoryScope::Person(person_id);
                let now = Utc::now();
                let memory = store
                    .remember(
                        &MemoryDraft::new(
                            scope,
                            MemoryKind::Fact,
                            format!("账本往返 {}", Uuid::new_v4().simple()),
                            now,
                        )
                        .expect("valid draft")
                        .with_importance(50)
                        .expect("valid importance"),
                    )
                    .await
                    .expect("should remember");

                let event = crate::yunxi::memory_recall_log::RecallEvent {
                    occurred_at: now,
                    scope_kind: "person".to_owned(),
                    scope_id: Some(person_id.into_uuid()),
                    query_text: "账本往返".to_owned(),
                    policy_version: "test@1".to_owned(),
                    pool_size: 9,
                    cutoff_millis: 0,
                    query_info_millis: 0,
                    records: vec![crate::yunxi::memory_recall_log::RecallRecord {
                        memory_id: memory.id().into_uuid(),
                        rank: 0,
                        lexical: 200,
                        semantic_millis: 930,
                        importance: 50,
                        freshness: 100,
                        combined_millis: 0,
                        injected: true,
                    }],
                };
                let written = crate::yunxi::memory_recall_log::append(&pool, &event)
                    .await
                    .expect("should append recall event");
                assert_eq!(written, 1);

                let row = query(
                    "SELECT rank, lexical, semantic_millis, importance, freshness, pool_size, \
                     policy_version, used IS NULL AS used_is_null \
                     FROM yunxi_memory_recalls WHERE memory_id = $1",
                )
                .bind(memory.id().into_uuid())
                .fetch_one(&pool)
                .await
                .expect("should read the recall row");
                assert_eq!(row.get::<i32, _>("rank"), 0);
                assert_eq!(row.get::<i32, _>("lexical"), 200);
                assert_eq!(row.get::<i32, _>("semantic_millis"), 930);
                assert_eq!(row.get::<i32, _>("importance"), 50);
                assert_eq!(row.get::<i32, _>("freshness"), 100);
                assert_eq!(row.get::<i32, _>("pool_size"), 9);
                assert_eq!(row.get::<String, _>("policy_version"), "test@1");
                assert!(
                    row.get::<bool, _>("used_is_null"),
                    "`used` 初始必须是 NULL：有没有被用上是后面回填的"
                );

                query("DELETE FROM yunxi_memories WHERE id = $1")
                    .bind(memory.id().into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should delete memory");
                let remaining: i64 =
                    query_scalar("SELECT COUNT(*) FROM yunxi_memory_recalls WHERE memory_id = $1")
                        .bind(memory.id().into_uuid())
                        .fetch_one(&pool)
                        .await
                        .expect("should count remaining rows");
                assert_eq!(remaining, 0, "删除记忆必须级联删掉账本行（删除屏障）");
            });
    }

    fn test_memory(
        scope: MemoryScope,
        content: &str,
        importance: u8,
        occurred_at: chrono::DateTime<Utc>,
    ) -> Memory {
        let draft = MemoryDraft::new(scope, MemoryKind::Fact, content, occurred_at)
            .expect("test memory content should validate")
            .with_importance(importance)
            .expect("test memory importance should validate");
        Memory::from_draft(MemoryId::new(), &draft, occurred_at).expect("test memory should build")
    }

    #[test]
    fn hybrid_ranking_prefers_an_older_exact_match_over_recent_noise() {
        let scope = MemoryScope::Person(PersonId::new());
        let now = Utc::now();
        let older_match = test_memory(
            scope,
            "user likes weekend tea",
            70,
            now - Duration::days(90),
        );
        let recent_partial = test_memory(
            scope,
            "user mentioned tea at lunch",
            90,
            now - Duration::hours(1),
        );
        let mut memories = vec![recent_partial, older_match.clone()];

        rank_memories(
            &mut memories,
            "weekend tea",
            &std::collections::HashMap::new(),
        );

        assert_eq!(memories[0].id(), older_match.id());
    }

    #[test]
    fn empty_query_prefers_importance_before_freshness() {
        let scope = MemoryScope::Conversation(ConversationId::new());
        let now = Utc::now();
        let durable_fact = test_memory(
            scope,
            "用户明确要求不要泄露私人信息",
            100,
            now - Duration::days(180),
        );
        let recent_chat = test_memory(scope, "今天吃了午饭", 20, now);
        let mut memories = vec![recent_chat, durable_fact.clone()];

        rank_memories(&mut memories, "", &std::collections::HashMap::new());

        assert_eq!(memories[0].id(), durable_fact.id());
    }

    #[test]
    fn hybrid_ranking_uses_freshness_as_the_final_tiebreaker() {
        let scope = MemoryScope::Global;
        let now = Utc::now();
        let fresh = test_memory(scope, "共同话题", 60, now - Duration::hours(1));
        let stale = test_memory(scope, "共同话题", 60, now - Duration::days(30));
        let fresh_id = fresh.id();
        let mut memories = vec![stale, fresh];

        rank_memories(&mut memories, "共同话题", &std::collections::HashMap::new());

        assert_eq!(memories[0].id(), fresh_id);
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_memory_v2_round_trips_person_and_conversation_scopes() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");

                let suffix = Uuid::new_v4().simple().to_string();
                let person_id = PersonId::new();
                let conversation_id = ConversationId::new();
                let person_scope = MemoryScope::Person(person_id);
                let conversation_scope = MemoryScope::Conversation(conversation_id);
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");
                cleanup_scopes(&pool, person_id, conversation_id).await;
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");
                query("INSERT INTO yunxi_conversations (id, kind) VALUES ($1, 'direct')")
                    .bind(conversation_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical conversation owner");
                let qq_suffix = (Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                let qq_user_id = 9_000_000_000_000_i64 + qq_suffix;
                let qq_bot_id = 8_000_000_000_000_i64 + qq_suffix;
                query(
                    "INSERT INTO yunxi_external_identities (platform, external_id, person_id)
                     VALUES ('qq', $1, $2)",
                )
                .bind(qq_user_id.to_string())
                .bind(person_id.into_uuid())
                .execute(&pool)
                .await
                .expect("QQ person mapping should persist");
                query(
                    "INSERT INTO yunxi_external_conversations
                        (platform, external_id, conversation_id)
                     VALUES ('qq', $1, $2)",
                )
                .bind(format!("direct:{qq_bot_id}:{qq_user_id}"))
                .bind(conversation_id.into_uuid())
                .execute(&pool)
                .await
                .expect("QQ conversation mapping should persist");

                let person_content = format!("person-memory-v2-{suffix}");
                let person_draft = MemoryDraft::new(
                    person_scope,
                    MemoryKind::Fact,
                    person_content.clone(),
                    chrono::Utc::now(),
                )
                .expect("should build person memory")
                .with_importance(77)
                .and_then(|draft| draft.with_tags(["v2", "person"]))
                .expect("should enrich person memory");
                let conversation_content = format!("conversation-memory-v2-{suffix}");
                let conversation_draft = MemoryDraft::new(
                    conversation_scope,
                    MemoryKind::Conversation,
                    conversation_content.clone(),
                    chrono::Utc::now(),
                )
                .expect("should build conversation memory")
                .with_importance(61)
                .and_then(|draft| draft.with_tags(["v2", "conversation"]))
                .expect("should enrich conversation memory");

                let person_memory = store
                    .remember(&person_draft)
                    .await
                    .expect("person memory should persist with a legacy identity mapping");
                let conversation_memory = store.remember(&conversation_draft).await.expect(
                    "conversation memory should persist with a legacy conversation mapping",
                );

                let person_row =
                    query("SELECT scope_kind, scope_id, content FROM yunxi_memories WHERE id = $1")
                        .bind(person_memory.id().into_uuid())
                        .fetch_one(&pool)
                        .await
                        .expect("person memory should be written to yunxi_memories");
                assert_eq!(
                    person_row
                        .try_get::<String, _>("scope_kind")
                        .expect("scope kind should decode"),
                    "person"
                );
                assert_eq!(
                    person_row
                        .try_get::<Uuid, _>("scope_id")
                        .expect("scope id should decode"),
                    person_id.into_uuid()
                );
                assert_eq!(
                    person_row
                        .try_get::<String, _>("content")
                        .expect("content should decode"),
                    person_content
                );
                let conversation_row =
                    query("SELECT scope_kind, scope_id, content FROM yunxi_memories WHERE id = $1")
                        .bind(conversation_memory.id().into_uuid())
                        .fetch_one(&pool)
                        .await
                        .expect("conversation memory should be written to yunxi_memories");
                assert_eq!(
                    conversation_row
                        .try_get::<String, _>("scope_kind")
                        .expect("scope kind should decode"),
                    "conversation"
                );
                assert_eq!(
                    conversation_row
                        .try_get::<Uuid, _>("scope_id")
                        .expect("scope id should decode"),
                    conversation_id.into_uuid()
                );
                assert_eq!(
                    conversation_row
                        .try_get::<String, _>("content")
                        .expect("content should decode"),
                    conversation_content
                );

                let restarted = PostgresMemoryStore::new(
                    Arc::new(PostgresIdentityStore::new(pool.clone())),
                    pool.clone(),
                );
                let person_query = MemoryQuery::new(person_scope, person_content.clone(), 4)
                    .expect("should build person query");
                let recalled_person = restarted
                    .recall(&person_query)
                    .await
                    .expect("new store instance should recall person memory");
                assert_eq!(recalled_person.len(), 1);
                assert_eq!(recalled_person[0].id(), person_memory.id());
                assert_eq!(recalled_person[0].scope(), person_scope);
                assert_eq!(recalled_person[0].kind(), MemoryKind::Fact);
                assert_eq!(recalled_person[0].importance(), 77);
                assert_eq!(recalled_person[0].tags(), ["v2", "person"]);

                let conversation_query =
                    MemoryQuery::new(conversation_scope, conversation_content.clone(), 4)
                        .expect("should build conversation query");
                let recalled_conversation = restarted
                    .recall(&conversation_query)
                    .await
                    .expect("new store instance should recall conversation memory");
                assert_eq!(recalled_conversation.len(), 1);
                assert_eq!(recalled_conversation[0].id(), conversation_memory.id());
                assert_eq!(recalled_conversation[0].scope(), conversation_scope);
                assert_eq!(recalled_conversation[0].kind(), MemoryKind::Conversation);
                assert_eq!(recalled_conversation[0].importance(), 61);
                assert_eq!(recalled_conversation[0].tags(), ["v2", "conversation"]);

                let cjk_memory_id = MemoryId::new();
                query(
                    "INSERT INTO yunxi_memories
                        (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
                     VALUES ($1, 'person', $2, 'preference', $3, 80, $4, NOW())",
                )
                .bind(cjk_memory_id.into_uuid())
                .bind(person_id.into_uuid())
                .bind("用户非常喜欢爵士音乐")
                .bind(serde_json::json!(["深夜电台"]))
                .execute(&pool)
                .await
                .expect("CJK retrieval fixture should persist");
                let cjk_query = MemoryQuery::new(person_scope, "喜欢音乐", 4)
                    .expect("CJK memory query should validate");
                assert!(
                    restarted
                        .recall(&cjk_query)
                        .await
                        .expect("CJK memory query should succeed")
                        .iter()
                        .any(|memory| memory.id() == cjk_memory_id),
                    "a Chinese query without spaces should match lexical bigrams"
                );
                let tag_query = MemoryQuery::new(person_scope, "深夜电台", 4)
                    .expect("tag-only memory query should validate");
                assert!(
                    restarted
                        .recall(&tag_query)
                        .await
                        .expect("tag-only memory query should succeed")
                        .iter()
                        .any(|memory| memory.id() == cjk_memory_id),
                    "Core tags should participate in candidate selection"
                );
                let malformed_tags_id = MemoryId::new();
                query(
                    "INSERT INTO yunxi_memories
                        (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
                     VALUES ($1, 'person', $2, 'event', 'text survives malformed tags', 80, $3, NOW())",
                )
                .bind(malformed_tags_id.into_uuid())
                .bind(person_id.into_uuid())
                .bind(serde_json::json!({"not": "an array"}))
                .execute(&pool)
                .await
                .expect("malformed tag fixture should persist");
                let malformed_tags_query =
                    MemoryQuery::new(person_scope, "text survives", 4).expect("valid query");
                assert!(
                    restarted
                        .recall(&malformed_tags_query)
                        .await
                        .expect("malformed tags must not fail the whole recall")
                        .iter()
                        .any(|memory| memory.id() == malformed_tags_id)
                );
                let wildcard_query = MemoryQuery::new(person_scope, "%_", 4)
                    .expect("literal wildcard memory query should validate");
                let wildcard_matches: Vec<String> = restarted
                    .recall(&wildcard_query)
                    .await
                    .expect("literal wildcard memory query should succeed")
                    .into_iter()
                    .map(|memory| memory.content().to_owned())
                    .collect();
                // `%` / `_` 必须当普通字符：**没有任何一条内容会真的含 `%_`**，所以
                // "命中集"必须为空。断言整个结果集为空是测不出这件事的——主路径的召回
                // 有"背景管够"的下限，小库里必然把无关背景也带回来。
                assert!(
                    wildcard_matches
                        .iter()
                        .all(|content| !content.contains("%_")),
                    "SQL wildcard characters must be treated as ordinary text: {wildcard_matches:?}"
                );

                // A canonical ID is globally unique, but the MemoryStore
                // contract is still scope-bound. Asking the person scope to
                // forget a conversation ID must leave both the Core row and
                // its legacy projection untouched.
                assert!(
                    !restarted
                        .forget(person_scope, conversation_memory.id())
                        .await
                        .expect("wrong-scope forget should be harmless")
                );
                assert_eq!(
                    query_scalar::<Postgres, i64>(
                        "SELECT COUNT(*) FROM yunxi_memories WHERE id = $1",
                    )
                    .bind(conversation_memory.id().into_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("wrong-scope Core row count should decode"),
                    1,
                    "错作用域的 forget 不能删掉另一作用域的行"
                );

                assert!(
                    restarted
                        .forget(person_scope, person_memory.id())
                        .await
                        .expect("person memory should be forgotten")
                );
                assert!(
                    restarted
                        .forget(conversation_scope, conversation_memory.id())
                        .await
                        .expect("conversation memory should be forgotten")
                );
                // forget 之后这一幕里**不能再出现那两条**。断言"整个结果集为空"是测不出
                // 这件事的：主路径的召回有"背景管够"的下限，这个小作用域里还有 CJK /
                // 畸形标签两条 fixture，回退必然把它们补回来——那不代表 forget 失败。
                let after_person_forget = restarted
                    .recall(&person_query)
                    .await
                    .expect("person scope should remain readable");
                assert!(
                    after_person_forget
                        .iter()
                        .all(|memory| memory.content() != person_content),
                    "被 forget 的人作用域记忆不能回到召回结果里：{after_person_forget:?}"
                );
                let after_conversation_forget = restarted
                    .recall(&conversation_query)
                    .await
                    .expect("conversation scope should remain readable");
                assert!(
                    after_conversation_forget
                        .iter()
                        .all(|memory| memory.content() != conversation_content),
                    "被 forget 的会话作用域记忆不能回到召回结果里：{after_conversation_forget:?}"
                );
                assert_eq!(
                    query_scalar::<Postgres, i64>(
                        "SELECT COUNT(*) FROM yunxi_memories WHERE id = $1 OR id = $2",
                    )
                    .bind(person_memory.id().into_uuid())
                    .bind(conversation_memory.id().into_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("should verify memory v2 deletion"),
                    0
                );
                let cleanup_now = Utc::now();
                let cleanup_cutoff =
                    cleanup_now - chrono::Duration::days(crate::config::get().memory().retention_days());
                let expired_low_id = MemoryId::new();
                let expired_high_id = MemoryId::new();
                for (id, importance) in [(expired_low_id, 10_i16), (expired_high_id, 90_i16)] {
                    query(
                        "INSERT INTO yunxi_memories
                            (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
                         VALUES ($1, 'person', $2, 'fact', $3, $4, '[]', $5)",
                    )
                    .bind(id.into_uuid())
                    .bind(person_id.into_uuid())
                    .bind(format!("retention-fixture-{id}"))
                    .bind(importance)
                    .bind(cleanup_cutoff - chrono::Duration::hours(1))
                    .execute(&pool)
                    .await
                    .expect("retention fixture should persist");
                }
                assert!(store.cleanup(cleanup_now).await.expect("cleanup should run") >= 1);
                assert_eq!(
                    query_scalar::<Postgres, i64>(
                        "SELECT COUNT(*) FROM yunxi_memories WHERE id = $1",
                    )
                    .bind(expired_low_id.into_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("low retention fixture count should decode"),
                    0
                );
                assert_eq!(
                    query_scalar::<Postgres, i64>(
                        "SELECT COUNT(*) FROM yunxi_memories WHERE id = $1",
                    )
                    .bind(expired_high_id.into_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("high retention fixture count should decode"),
                    1
                );

                let malformed_conversation_id = ConversationId::new();
                let malformed_scope = MemoryScope::Conversation(malformed_conversation_id);
                query("INSERT INTO yunxi_conversations (id, kind) VALUES ($1, 'direct')")
                    .bind(malformed_conversation_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create malformed mapping owner");
                query(
                    "INSERT INTO yunxi_external_conversations
                        (platform, external_id, conversation_id)
                     VALUES ('qq', $1, $2)",
                )
                .bind(format!("malformed:{suffix}"))
                .bind(malformed_conversation_id.into_uuid())
                .execute(&pool)
                .await
                .expect("should create malformed QQ mapping");
                // 2026-09-16：畸形 QQ 映射**不再是** Core 记忆操作的前置条件。
                // 以前 remember/recall/forget 会在兼容投影解析不出作用域时 fail-closed
                // ——那是兼容层的约束，随兼容层一起退役；Core 记忆只认调用方给的作用域 id，
                // 删除也带 scope 谓词，构造不出跨作用域的误删。
                let malformed_draft = MemoryDraft::new(
                    malformed_scope,
                    MemoryKind::Fact,
                    "malformed mapping no longer blocks core memory",
                    chrono::Utc::now(),
                )
                .expect("should build malformed-scope memory");
                let malformed_memory = store
                    .remember(&malformed_draft)
                    .await
                    .expect("畸形映射不该再挡住 Core 写入");
                let malformed_query =
                    MemoryQuery::new(malformed_scope, "malformed", 4).expect("valid query");
                assert!(
                    store
                        .recall(&malformed_query)
                        .await
                        .expect("畸形映射不该再挡住 Core 召回")
                        .iter()
                        .any(|memory| memory.id() == malformed_memory.id()),
                    "刚写进去的记忆应当能被召回"
                );
                assert!(
                    store
                        .forget(malformed_scope, malformed_memory.id())
                        .await
                        .expect("畸形映射不该再挡住 Core 删除"),
                    "删除应当生效"
                );
                assert_eq!(
                    query_scalar::<Postgres, i64>(
                        "SELECT COUNT(*) FROM yunxi_memories WHERE id = $1",
                    )
                    .bind(malformed_memory.id().into_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("should verify core memory was deleted"),
                    0
                );
                cleanup_scopes(&pool, person_id, malformed_conversation_id).await;
                query("DELETE FROM yunxi_conversations WHERE id = $1")
                    .bind(malformed_conversation_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean malformed mapping owner");

                cleanup_scopes(&pool, person_id, conversation_id).await;
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean canonical person owner");
                query("DELETE FROM yunxi_conversations WHERE id = $1")
                    .bind(conversation_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean canonical conversation owner");
            });
    }

    /// 口径 3：Core 的召回必须真的把**词面完全不重叠**的语义命中带回来。
    ///
    /// 这条测试存在的理由：退役 legacy 之后 embedding 检索如果没补进 Core，召回会
    /// 静默退化成纯词面——"词面不重叠但语义相关"的记忆永远召不回，而任何一条现有
    /// 断言都不会变红。所以这里直接造出那种记忆：正文是中文近义表述，查询词一个
    /// 字都不重合，只有向量能把它找出来。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn core_recall_folds_semantic_candidates_into_the_lexical_result() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let person_id = PersonId::new();
                let conversation_id = ConversationId::new();
                let person_scope = MemoryScope::Person(person_id);
                cleanup_scopes(&pool, person_id, conversation_id).await;
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");

                // 只被语义找得到的那条：正文与查询不共享一个字符。
                let semantic_only_id = MemoryId::new();
                let lexical_only_id = MemoryId::new();
                for (id, content) in [
                    (semantic_only_id, "他讨厌吵闹的环境"),
                    (lexical_only_id, "他喜欢安静的图书馆"),
                ] {
                    query(
                        "INSERT INTO yunxi_memories
                            (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
                         VALUES ($1, 'person', $2, 'preference', $3, 60, '[]', NOW())",
                    )
                    .bind(id.into_uuid())
                    .bind(person_id.into_uuid())
                    .bind(content)
                    .execute(&pool)
                    .await
                    .expect("fixture should persist");
                }

                let model = "test-semantic-model";
                // 假嵌入服务：查询与"讨厌吵闹"同向，与"图书馆"正交，且维度一致。
                // 阈值 0.45（默认）之下，只有第一条能过。
                let vectors = [
                    (semantic_only_id, vec![1.0_f32, 0.0]),
                    (lexical_only_id, vec![0.0_f32, 1.0]),
                ];
                let query_vector = vec![1.0_f32, 0.0];
                let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (endpoint, alive, handle) =
                    spawn_fake_embedding_service(query_vector.clone(), requests.clone());

                // 词面那一路一个字符都不重合：**这一轮召回的词面信号必须为零**。
                //
                // 注意断言的是"词面相关性为 0"而不是"这条记忆不在结果里"：主路径的召回
                // 有"背景管够"的下限（不足 `limit` 时用最近/重要的补满），库里只有 2 条、
                // `limit = 4` 时它**必然**会把这条也带回来——那不代表词面命中了它。把
                // "不在结果里"当断言，测的就不是词面信号，而是库容大小。
                let lexical_miss =
                    MemoryQuery::new(person_scope, "厌恶喧哗", 4).expect("valid query");
                let lexical_only = store
                    .recall(&lexical_miss)
                    .await
                    .expect("lexical recall without embeddings should succeed");
                assert!(
                    lexical_only.iter().all(|memory| text_relevance(
                        memory.content(),
                        memory.tags(),
                        "厌恶喧哗"
                    ) == 0),
                    "前置条件：这一轮没有任何一条是靠词面命中的"
                );

                let client = EmbeddingClient::with_endpoint(&endpoint, model);
                let mut transaction = pool.begin().await.expect("should begin transaction");
                for (id, vector) in &vectors {
                    query(
                        "INSERT INTO yunxi_memory_embeddings (memory_id, model, dim, vector)
                         VALUES ($1, $2, $3, $4)",
                    )
                    .bind(id.into_uuid())
                    .bind(model)
                    .bind(i32::try_from(vector.len()).expect("dim fits"))
                    .bind(vector_to_bytes(vector))
                    .execute(&mut *transaction)
                    .await
                    .expect("embedding fixture should persist");
                }
                // 查询向量由假服务返回；这里只验证"并进候选集"这半件事。
                let semantic = store
                    .semantic_candidates(&mut transaction, &client, person_scope, "厌恶喧哗", 0, 4)
                    .await
                    .expect("semantic candidates should be computed");
                let semantic_ids: Vec<Uuid> = semantic.iter().map(|(id, _)| *id).collect();
                transaction.commit().await.expect("commit is fine");

                assert_eq!(
                    semantic_ids,
                    vec![semantic_only_id.into_uuid()],
                    "只有过阈值的语义候选该被带进来"
                );
                assert!(
                    requests.load(std::sync::atomic::Ordering::Relaxed) >= 1,
                    "语义那一路必须真的问过嵌入服务，不能静默跳过"
                );

                // 整条 recall 路径：注入同一个假嵌入端点，语义命中必须出现在**最终
                // 召回结果**里。只断言 `semantic_memory_ids` 会漏掉"候选没被并进
                // 查询"这类断链——那正是退役 legacy 之后最容易静默退化的地方。
                let semantic_store =
                    PostgresMemoryStore::new(Arc::clone(&identities), pool.clone())
                        .with_embedding_endpoint(&endpoint, model);
                let recalled = semantic_store
                    .recall(&lexical_miss)
                    .await
                    .expect("recall with semantic candidates should succeed");
                assert_eq!(
                    recalled.first().map(yunxi_core::Memory::id),
                    Some(semantic_only_id),
                    "词面命不中、只有语义命中的记忆必须被召回并排在前面：{:?}",
                    recalled
                        .iter()
                        .map(|memory| (memory.id(), memory.content()))
                        .collect::<Vec<_>>()
                );
                // 关掉服务后，召回必须**报错交给调用方降级**，而不是静默返回空——
                // 新的外部依赖不能拖垮每轮对话，但"没说话"和"说不出话"必须分得开。
                //
                // 这条用另一个模型名：同一 `(作用域, 重要度)` 下得有当前模型的向量才
                // 会走到编码那一步，否则空候选会提前返回，测试就变成空转断言
                // （上一轮就踩过"绿而无效"的断言，比红色更难发现）。
                query(
                    "INSERT INTO yunxi_memory_embeddings (memory_id, model, dim, vector)
                     VALUES ($1, 'dead-model', 2, $2)",
                )
                .bind(semantic_only_id.into_uuid())
                .bind(vector_to_bytes(&query_vector))
                .execute(&pool)
                .await
                .expect("dead-model embedding fixture should persist");
                let dead = EmbeddingClient::with_endpoint("http://127.0.0.1:1", "dead-model");
                let mut transaction = pool.begin().await.expect("should begin transaction");
                assert!(
                    store
                        .semantic_candidates(
                            &mut transaction,
                            &dead,
                            person_scope,
                            "厌恶喧哗",
                            0,
                            4
                        )
                        .await
                        .is_err(),
                    "嵌入不可用时按错误上报，由调用方决定降级"
                );
                transaction.rollback().await.expect("rollback is fine");

                cleanup_scopes(&pool, person_id, conversation_id).await;
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean canonical person owner");
                alive.store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = handle.join();
            });
    }

    /// **语义相似度真的参与了排序**：语义命中要排在"更重要但不相关"的记忆之前。
    ///
    /// 这条用例存在的理由：候选集与排序是两件事，把语义并进候选**不等于**它参与排序。
    /// 之前 `memory_rank` 的第一键是词面相关性、第二键是重要度，于是"语义相关但重要度
    /// 低"的记忆会被"重要度高但完全无关"的压住——等于语义只做了候选发现。这里用一个
    /// **重要度故意更低**的语义命中来钉住这条性质：它必须排第一。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn semantic_similarity_outranks_importance_for_unrelated_memories() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");

                let person_id = PersonId::new();
                let conversation_id = ConversationId::new();
                let scope = MemoryScope::Person(person_id);
                cleanup_scopes(&pool, person_id, conversation_id).await;
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create canonical person owner");

                // 语义相关但重要度低（30） vs 完全无关但重要度高（95）。
                let semantic_id = MemoryId::new();
                let important_id = MemoryId::new();
                for (id, content, importance) in [
                    (semantic_id, "他讨厌吵闹的环境", 30_i16),
                    (important_id, "用户明确要求不要泄露私人信息", 95_i16),
                ] {
                    query(
                        "INSERT INTO yunxi_memories
                            (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
                         VALUES ($1, 'person', $2, 'preference', $3, $4, '[]', NOW())",
                    )
                    .bind(id.into_uuid())
                    .bind(person_id.into_uuid())
                    .bind(content)
                    .bind(importance)
                    .execute(&pool)
                    .await
                    .expect("fixture should persist");
                }

                // 再补 3 条无关背景，让这个作用域的库容（5）**超过** `limit`（3）。
                // 这很关键：库容不超过 limit 时，召回"背景管够"的下限会把整库都退回来，
                // 那条正交记忆也必然在里面——那样测的就不是阈值过滤，而是库容大小了。
                for index in 0..3 {
                    query(
                        "INSERT INTO yunxi_memories
                            (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
                         VALUES ($1, 'person', $2, 'conversation', $3, 40, '[]', NOW())",
                    )
                    .bind(MemoryId::new().into_uuid())
                    .bind(person_id.into_uuid())
                    .bind(format!("无关背景条目 {index}"))
                    .execute(&pool)
                    .await
                    .expect("background fixture should persist");
                }

                let model = "rank-model";
                // 假服务对任何文本都回同一个向量 [1,0]；两条 fixture 的向量都由我们
                // 自己写：语义那条同向（相似度 1.0），重要那条正交（0.0，低于阈值被丢）。
                let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (endpoint, alive, handle) =
                    spawn_fake_embedding_service(vec![1.0_f32, 0.0], requests.clone());
                for (id, vector) in [
                    (semantic_id, vec![1.0_f32, 0.0]),
                    (important_id, vec![0.0_f32, 1.0]),
                ] {
                    query(
                        "INSERT INTO yunxi_memory_embeddings (memory_id, model, dim, vector)
                         VALUES ($1, $2, 2, $3)",
                    )
                    .bind(id.into_uuid())
                    .bind(model)
                    .bind(vector_to_bytes(&vector))
                    .execute(&pool)
                    .await
                    .expect("embedding fixture should persist");
                }

                let ranked = PostgresMemoryStore::new(Arc::clone(&identities), pool.clone())
                    .with_embedding_endpoint(&endpoint, model);
                let query_text = "厌恶喧哗"; // 与两条正文都不共享字符，词面完全无信号
                let recalled = ranked
                    .recall(&MemoryQuery::new(scope, query_text, 3).expect("valid query"))
                    .await
                    .expect("recall should succeed");
                assert_eq!(
                    recalled.first().map(yunxi_core::Memory::id),
                    Some(semantic_id),
                    "语义命中必须排在更重要但无关的记忆之前：{:?}",
                    recalled
                        .iter()
                        .map(|m| (m.id(), m.importance(), m.content()))
                        .collect::<Vec<_>>()
                );
                // 正交那条过不了相似度阈值，因此**不进候选**（阈值本来就该挡住无关记忆）。
                assert!(
                    !recalled.iter().any(|m| m.id() == important_id),
                    "低于相似度阈值的记忆不该进候选，哪怕它很重要"
                );

                cleanup_scopes(&pool, person_id, conversation_id).await;
                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean canonical person owner");
                alive.store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = handle.join();
            });
    }

    /// 进程内假嵌入服务：`/v1/embed` 对任何文本都返回同一个查询向量。
    ///
    /// 接缝要测在边界上：真机上"Rust 客户端 ↔ 嵌入服务"这条 HTTP 边界只在部署后才
    /// 被踩到，这里用最小服务把它钉住。
    ///
    /// 停机靠显式握手（`alive` 标志 + 非阻塞 accept）：**只关监听 socket 是不够的**
    /// ——已经被 accept 的连接的把 accept 循环挡在阻塞里，`join()` 会挂住整条测试。
    fn spawn_fake_embedding_service(
        query_vector: Vec<f32>,
        requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake embedding service");
        let address = listener
            .local_addr()
            .expect("fake embedding service address");
        listener
            .set_nonblocking(true)
            .expect("non-blocking accept for a joinable fake service");
        let alive = std::sync::Arc::new(AtomicBool::new(true));
        let stop = std::sync::Arc::clone(&alive);
        let handle = std::thread::spawn(move || {
            while stop.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    // 没有连接就小睡一下再试：非阻塞 accept 立刻返回 WouldBlock，
                    // 忙等会把这个线程变成一整颗核。
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                // 已连接的 socket 上也要有超时：客户端半途断开时 read 不能把线程钉死。
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buffer = [0_u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    continue;
                }
                requests.fetch_add(1, Ordering::Relaxed);
                // 请求体里 texts 的条数决定要回几条向量：客户端会校验条数一致，
                // 回一条而请求两条会被当成失败（这正是它该有的行为）。
                // 按 JSON 解析而不是数字符：正文里出现引号时按字符数会数错。
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let body = request
                    .split_once("\r\n\r\n")
                    .map(|(_, body)| body)
                    .unwrap_or_default();
                let count = serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("texts")
                            .and_then(serde_json::Value::as_array)
                            .map(Vec::len)
                    })
                    .unwrap_or(1)
                    .max(1);
                let vector: Vec<String> = query_vector.iter().map(f32::to_string).collect();
                let vector = format!("[{}]", vector.join(","));
                let vectors = vec![vector; count].join(",");
                let body = format!("{{\"vectors\":[{vectors}],\"dim\":{}}}", query_vector.len());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{address}"), alive, handle)
    }

    async fn cleanup_scopes(
        pool: &sqlx_postgres::PgPool,
        person_id: PersonId,
        conversation_id: ConversationId,
    ) {
        query(
            "DELETE FROM yunxi_memories
             WHERE (scope_kind = 'person' AND scope_id = $1)
                OR (scope_kind = 'conversation' AND scope_id = $2)",
        )
        .bind(person_id.into_uuid())
        .bind(conversation_id.into_uuid())
        .execute(pool)
        .await
        .expect("should clean isolated memory v2 rows");
    }
}
