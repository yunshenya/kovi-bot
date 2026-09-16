//! Compatibility adapter from the platform-neutral MemoryStore port to the
//! existing bounded MemoryManager. QQ identifiers stay inside this module.

use super::identity_store::PostgresIdentityStore;
use super::owner_lock::{self, DurableOwner};
use crate::memory::MemoryManager;
use chrono::{DateTime, Utc};
use kovi::tokio::sync::Mutex as AsyncMutex;
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgPool, Postgres};
use std::sync::{Arc, LazyLock};
use uuid::Uuid;
use yunxi_core::{
    Memory, MemoryDraft, MemoryId, MemoryQuery, MemoryScope, MemoryStore, MemoryStoreError,
    MemoryStoreFuture, lexical_terms,
};
const CORE_MEMORY_PROTECTED_IMPORTANCE: i16 = 70;

// A Core write is followed by the compatibility write into MemoryManager.
// Serializing that short window with maintenance prevents a local cleanup
// from deleting the Core row and then immediately resurrecting its legacy twin.
static MEMORY_RECONCILIATION_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));

#[derive(Clone)]
pub(crate) struct PostgresMemoryStore {
    manager: Arc<MemoryManager>,
    #[allow(dead_code)]
    identities: Arc<PostgresIdentityStore>,
    pool: PgPool,
}

impl PostgresMemoryStore {
    pub(crate) fn new(
        manager: Arc<MemoryManager>,
        identities: Arc<PostgresIdentityStore>,
        pool: PgPool,
    ) -> Self {
        Self {
            manager,
            identities,
            pool,
        }
    }

    /// Additive Core memory table. Legacy rows remain untouched during the
    /// migration; the table is ready for dual-read/dual-write rollout.
    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        // The compatibility projection participates in the same transactions
        // as Core memory writes. Keep its minimal schema available even in
        // isolated tools/tests that initialize the Core adapter directly.
        query(
            r#"CREATE TABLE IF NOT EXISTS kovi_bot_memories (
                id TEXT PRIMARY KEY,
                subject_id BIGINT,
                scope_type TEXT CHECK (scope_type IN ('private', 'group') OR scope_type IS NULL),
                context TEXT NOT NULL,
                occurred_at TIMESTAMPTZ NOT NULL,
                importance SMALLINT NOT NULL,
                payload JSONB NOT NULL
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "ALTER TABLE kovi_bot_memories ADD COLUMN IF NOT EXISTS scope_type TEXT CHECK (scope_type IN ('private', 'group') OR scope_type IS NULL)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_memories (
                id UUID PRIMARY KEY,
                scope_kind TEXT NOT NULL CHECK (scope_kind IN ('person', 'conversation', 'global')),
                scope_id UUID,
                kind TEXT NOT NULL CHECK (kind IN ('conversation', 'profile', 'event', 'preference', 'emotion', 'fact')),
                content TEXT NOT NULL CHECK (octet_length(content) BETWEEN 1 AND 8192),
                importance SMALLINT NOT NULL CHECK (importance BETWEEN 0 AND 100),
                tags JSONB NOT NULL DEFAULT '[]'::jsonb,
                occurred_at TIMESTAMPTZ NOT NULL,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                CHECK ((scope_kind = 'global' AND scope_id IS NULL) OR (scope_kind <> 'global' AND scope_id IS NOT NULL))
            )"#,
        )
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
        let _reconciliation_guard = MEMORY_RECONCILIATION_LOCK.lock().await;
        let config = crate::config::get().memory().clone();
        self.cleanup_with_limits(now, config.retention_days(), config.max_entries())
            .await
    }

    async fn cleanup_with_limits(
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
        let max_entries =
            i64::try_from(max_entries).map_err(|_| MemoryStoreError::InvalidRequest {
                reason: "memory.max_entries exceeds PostgreSQL BIGINT".to_owned(),
            })?;
        let _legacy_save_guard = self.manager.acquire_save_lock().await;
        let mut transaction = self.pool.begin().await.map_err(MemoryStoreError::storage)?;
        // Serialize global capacity cleanup with other bot processes.
        owner_lock::lock_memory_maintenance(&mut transaction)
            .await
            .map_err(MemoryStoreError::storage)?;
        let cutoff = now - chrono::Duration::days(retention_days);
        let expired = query(
            "DELETE FROM yunxi_memories
             WHERE occurred_at < $1 AND importance < $2",
        )
        .bind(cutoff)
        .bind(CORE_MEMORY_PROTECTED_IMPORTANCE)
        .execute(&mut *transaction)
        .await
        .map_err(MemoryStoreError::storage)?
        .rows_affected();
        // 容量保护：正常永远不该触发，触发了就吵一次（按重要性淘汰）。
        let capped = query(
            r#"
            WITH ranked AS (
                SELECT id,
                       ROW_NUMBER() OVER (
                           ORDER BY importance DESC, occurred_at DESC,
                                    created_at DESC, id DESC
                       ) AS retention_rank
                FROM yunxi_memories
            ), evictable AS (
                SELECT id FROM ranked WHERE retention_rank > $1
            )
            DELETE FROM yunxi_memories AS memory
            USING evictable
            WHERE memory.id = evictable.id
            "#,
        )
        .bind(max_entries)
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

    async fn write_core_memory(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        id: MemoryId,
        draft: &MemoryDraft,
    ) -> Result<(), MemoryStoreError> {
        let (scope_kind, scope_id) = scope_parts(draft.scope());
        let tags = serde_json::to_value(draft.tags()).map_err(|error| {
            MemoryStoreError::InvalidRequest {
                reason: error.to_string(),
            }
        })?;
        query(
            "INSERT INTO yunxi_memories
                (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.into_uuid())
        .bind(scope_kind)
        .bind(scope_id)
        .bind(draft.kind().as_str())
        .bind(draft.content())
        .bind(i16::from(draft.importance()))
        .bind(tags)
        .bind(draft.occurred_at())
        .execute(&mut **transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        Ok(())
    }

    async fn read_core_memories(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        query_input: &MemoryQuery,
    ) -> Result<Vec<Memory>, MemoryStoreError> {
        let (scope_kind, scope_id) = scope_parts(query_input.scope());
        let minimum = i16::from(query_input.min_importance().unwrap_or(0));
        // Read a bounded candidate window before ranking. Fetching only the
        // requested number here lets recency in SQL hide an older, more
        // relevant memory from the merged Core/legacy result set.
        let candidate_limit = memory_candidate_limit(query_input.limit());
        let search_text = normalize_search_text(query_input.text());
        let search_terms = lexical_terms(&search_text);
        let rows = query(
            r#"
            WITH candidates AS (
                (
                    SELECT id, kind, content, importance, tags, occurred_at, created_at
                    FROM yunxi_memories
                    WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                      AND importance >= $3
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
                    SELECT id, kind, content, importance, tags, occurred_at, created_at
                    FROM yunxi_memories
                    WHERE scope_kind = $1 AND scope_id IS NOT DISTINCT FROM $2
                      AND importance >= $3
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
            )
            SELECT id, kind, content, importance, tags, occurred_at, created_at
            FROM candidates
            ORDER BY importance DESC, occurred_at DESC, created_at DESC, id DESC
            LIMIT $7
            "#,
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(minimum)
        .bind(&search_text)
        .bind(search_terms)
        .bind(i64::try_from(candidate_limit).unwrap_or(128))
        .bind(i64::try_from(candidate_limit.saturating_mul(2)).unwrap_or(256))
        .fetch_all(&mut **transaction)
        .await
        .map_err(MemoryStoreError::storage)?;
        let memories = rows
            .into_iter()
            .map(|row| {
                let id = MemoryId::from_uuid(row.try_get("id").map_err(MemoryStoreError::storage)?);
                let kind = row
                    .try_get::<String, _>("kind")
                    .map_err(MemoryStoreError::storage)?
                    .parse()
                    .map_err(|error: yunxi_core::MemoryValidationError| {
                        MemoryStoreError::InvalidRequest {
                            reason: error.to_string(),
                        }
                    })?;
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
                // A hand-edited/old row must not make the whole recall fail.
                // Treat a non-array JSON value as an empty tag list and keep
                // the textual memory available to the model.
                let tags_value: serde_json::Value =
                    row.try_get("tags").map_err(MemoryStoreError::storage)?;
                let tags = if tags_value.is_array() {
                    serde_json::from_value::<Vec<String>>(tags_value).unwrap_or_default()
                } else {
                    Vec::new()
                };
                let draft = MemoryDraft::new(query_input.scope(), kind, content, occurred_at)
                    .map_err(|error| MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    })?
                    .with_importance(importance)
                    .and_then(|draft| draft.with_tags(tags))
                    .map_err(|error| MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    })?;
                Memory::from_draft(id, &draft, created_at).map_err(|error| {
                    MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(memories
            .into_iter()
            .filter(|memory| search_text.is_empty() || memory_matches_text(memory, &search_text))
            .collect())
    }
}

impl MemoryStore for PostgresMemoryStore {
    fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
        Box::pin(async move {
            let _reconciliation_guard = MEMORY_RECONCILIATION_LOCK.lock().await;
            draft
                .validate()
                .map_err(|error| MemoryStoreError::InvalidRequest {
                    reason: error.to_string(),
                })?;
            let id = MemoryId::new();
            // The manager guard and PostgreSQL advisory lock use the same
            // order as cleanup, preventing local compaction and other bot
            // processes from observing only one side of the projection.
            let _legacy_save_guard = self.manager.acquire_save_lock().await;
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
            // **只写 Core 这一份。** 这里以前还会往 legacy 的 `kovi_bot_memories`
            // 投一份兼容副本；legacy 库已退役（2026-09-16：数据全部迁入 Core 之后
            // 归档），双写只会让那张表继续长、并且让"已迁移"这件事永远不成立。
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
            // **只读 Core 这一份。** 这里以前还会把 legacy 表的行合并进来（读侧兼容）；
            // legacy 库已退役（2026-09-16：数据全部迁入 Core 之后归档），留着它会
            // 双份召回，而且归档后那些查询会直接报错。
            let mut memories = self.read_core_memories(&mut transaction, query).await?;
            transaction
                .commit()
                .await
                .map_err(MemoryStoreError::storage)?;
            rank_memories(&mut memories, query.text());
            memories.truncate(query.limit());
            record_recall(&memories);
            Ok(memories)
        })
    }

    fn forget(&self, scope: MemoryScope, id: MemoryId) -> MemoryStoreFuture<'_, bool> {
        Box::pin(async move {
            let _reconciliation_guard = MEMORY_RECONCILIATION_LOCK.lock().await;
            let (scope_kind, scope_id) = scope_parts(scope);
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
}

fn scope_parts(scope: MemoryScope) -> (&'static str, Option<Uuid>) {
    match scope {
        MemoryScope::Person(id) => ("person", Some(id.into_uuid())),
        MemoryScope::Conversation(id) => ("conversation", Some(id.into_uuid())),
        MemoryScope::Global => ("global", None),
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
fn rank_memories(memories: &mut [Memory], query: &str) {
    let now = Utc::now();
    memories.sort_by(|left, right| {
        memory_rank(right, query, now)
            .cmp(&memory_rank(left, query, now))
            .then_with(|| right.occurred_at().cmp(&left.occurred_at()))
            .then_with(|| right.created_at().cmp(&left.created_at()))
            .then_with(|| right.id().cmp(&left.id()))
    });
}

fn memory_rank(memory: &Memory, query: &str, now: DateTime<Utc>) -> (u16, u8, u16) {
    (
        text_relevance(memory.content(), memory.tags(), query),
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
    use super::{PostgresMemoryStore, memory_candidate_limit, rank_memories, text_relevance};
    use crate::memory::MemoryManager;
    use crate::yunxi::identity_store::PostgresIdentityStore;
    use chrono::{Duration, Utc};
    use sqlx_core::query::query;
    use sqlx_core::query_scalar::query_scalar;
    use sqlx_core::row::Row;
    use sqlx_postgres::{PgPoolOptions, Postgres};
    use std::sync::Arc;
    use uuid::Uuid;
    use yunxi_core::{
        ConversationId, Memory, MemoryDraft, MemoryId, MemoryKind, MemoryQuery, MemoryScope,
        MemoryStore, PersonId,
    };

    #[test]
    fn memory_candidate_window_stays_bounded() {
        assert_eq!(memory_candidate_limit(1), 4);
        assert_eq!(memory_candidate_limit(8), 32);
        assert_eq!(memory_candidate_limit(32), 128);
        assert_eq!(memory_candidate_limit(usize::MAX), 128);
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

        rank_memories(&mut memories, "weekend tea");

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

        rank_memories(&mut memories, "");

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

        rank_memories(&mut memories, "共同话题");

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
                let legacy_path = std::env::temp_dir()
                    .join(format!("yunxi-memory-v2-{suffix}.json"))
                    .to_string_lossy()
                    .into_owned();
                let manager = Arc::new(MemoryManager::new(&legacy_path));
                let store = PostgresMemoryStore::new(
                    Arc::clone(&manager),
                    Arc::clone(&identities),
                    pool.clone(),
                );
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize memory v2 schema");
                // The production manager creates this compatibility table before
                // the Core adapter starts. Keep the isolated contract test
                // self-contained so cleanup can verify both storage layers.
                query(
                    r#"
                    CREATE TABLE IF NOT EXISTS kovi_bot_memories (
                        id TEXT PRIMARY KEY,
                        subject_id BIGINT,
                        scope_type TEXT CHECK (scope_type IN ('private', 'group') OR scope_type IS NULL),
                        context TEXT NOT NULL,
                        occurred_at TIMESTAMPTZ NOT NULL,
                        importance SMALLINT NOT NULL,
                        payload JSONB NOT NULL
                    )
                    "#,
                )
                .execute(&pool)
                .await
                .expect("legacy memory table should exist for reconciliation tests");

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

                for memory in [&person_memory, &conversation_memory] {
                    // legacy 库已退役（2026-09-16）：Core 写入**不再**往
                    // `kovi_bot_memories` 落兼容副本。这条以前断言的是"投影被原子写入"。
                    let legacy_rows = query("SELECT COUNT(*) FROM kovi_bot_memories WHERE id = $1")
                        .bind(memory.id().to_string())
                        .fetch_one(&pool)
                        .await
                        .expect("count legacy rows")
                        .try_get::<i64, _>(0)
                        .expect("count decodes");
                    assert_eq!(legacy_rows, 0, "legacy 投影已退役，不该再写 legacy 表");
                }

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

                let restarted_legacy_path = std::env::temp_dir()
                    .join(format!("yunxi-memory-v2-restarted-{suffix}.json"))
                    .to_string_lossy()
                    .into_owned();
                let restarted = PostgresMemoryStore::new(
                    Arc::new(MemoryManager::new(&restarted_legacy_path)),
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
                assert!(
                    restarted
                        .recall(&wildcard_query)
                        .await
                        .expect("literal wildcard memory query should succeed")
                        .is_empty(),
                    "SQL wildcard characters must be treated as ordinary text"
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
                assert!(
                    restarted
                        .recall(&person_query)
                        .await
                        .expect("person scope should remain readable")
                        .is_empty()
                );
                assert!(
                    restarted
                        .recall(&conversation_query)
                        .await
                        .expect("conversation scope should remain readable")
                        .is_empty()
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
                assert_eq!(
                    query_scalar::<Postgres, i64>(
                        "SELECT COUNT(*) FROM kovi_bot_memories WHERE id = $1 OR id = $2",
                    )
                    .bind(person_memory.id().to_string())
                    .bind(conversation_memory.id().to_string())
                    .fetch_one(&pool)
                    .await
                    .expect("should verify legacy memory deletion"),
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
                // legacy 库已退役：这份集成测试不再为兼容投影准备任何 fixture。
            });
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
