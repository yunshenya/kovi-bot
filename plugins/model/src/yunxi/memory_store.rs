//! PostgreSQL 实现的记忆存储（Core 的 `MemoryStore` 端口）。
//!
//! 它曾经是一个"兼容适配器"：一头写 Core 的表、一头往 legacy 的 `kovi_bot_memories`
//! 投一份副本，并用 `MemoryManager` 的进程内锁串行化两边的清理。legacy 库退役后
//! 那些都拆掉了——**这里现在是唯一一份记忆存储**，作用域、向量、保留期全在 Core。

use super::embedding::{EmbeddingClient, cosine, vector_from_bytes};
use super::identity_store::PostgresIdentityStore;
use super::owner_lock::{self, DurableOwner};
use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgPool, Postgres};
use std::sync::Arc;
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
}

impl PostgresMemoryStore {
    pub(crate) fn new(identities: Arc<PostgresIdentityStore>, pool: PgPool) -> Self {
        Self { identities, pool }
    }

    /// 召回时用的嵌入客户端：生产按配置，测试可注入。
    fn recall_embedding_client(&self) -> Option<EmbeddingClient> {
        EmbeddingClient::from_config()
    }

    /// Additive Core memory table. Legacy rows remain untouched during the
    /// migration; the table is ready for dual-read/dual-write rollout.
    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(AssertSqlSafe(core_memory_table_ddl()))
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
        query(AssertSqlSafe(format!(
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
        )))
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
        query(AssertSqlSafe(format!(
            r#"CREATE TABLE IF NOT EXISTS {EMBEDDING_TABLE} (
                memory_id UUID NOT NULL REFERENCES yunxi_memories(id) ON DELETE CASCADE,
                model TEXT NOT NULL,
                dim INTEGER NOT NULL CHECK (dim > 0),
                vector BYTEA NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (memory_id, model)
            )"#
        )))
        .execute(&mut *transaction)
        .await?;
        // 语义那一路按"当前模型 + 作用域内最近的 N 条"取向量：模型上的索引让
        // 换模型后旧向量不参与扫描，也保证回填只找缺当前模型向量的记忆。
        query(AssertSqlSafe(format!(
            "CREATE INDEX IF NOT EXISTS yunxi_memory_embeddings_model_idx
             ON {EMBEDDING_TABLE} (model, memory_id)"
        )))
        .execute(&mut *transaction)
        .await?;
        // 召回账本（P0）：**必须在记忆表之后建**——它按 `memory_id` 外键级联删除，
        // 删除屏障由库保证。理由与字段含义见 `memory_recall_log` 的模块文档。
        query(AssertSqlSafe(super::memory_recall_log::ddl()))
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
    /// 一批：读出最老的那些、按 Core 的算式算、写回。返回（读了几行，写了几行）。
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
    /// 写入记忆向量。同一 `(记忆, 模型)` 冲突就更新——换了模型重算时走这条路。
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
        let rows = query(AssertSqlSafe(format!(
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
        )))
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
