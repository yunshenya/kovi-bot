use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgPool, Postgres};
use uuid::Uuid;
use yunxi_core::{
    AgendaItem, AgendaItemId, AgendaStatus, AgendaStore, Belief, BeliefId, BeliefStore,
    ConsolidationPlan, ConsolidationResult, CuriosityId, CuriosityItem, CuriosityStatus,
    CuriosityStore, Episode, EpisodeStore, Interest, InterestId, InterestStore,
    MindConsolidationStore, MindDataErasure, MindDataErasureError, MindDataErasureFuture,
    MindScope, MindServices, MindStoreError, MindStoreFuture, OpenQuestion, OpenQuestionId,
    OpenQuestionStatus, OpenQuestionStore, Preference, PreferenceId, PreferenceStore, SelfIdentity,
    SelfModel, SelfModelStore, lexical_terms, normalized_key, seeded_beliefs,
};

const MAX_LIST_LIMIT: usize = 128;
const GLOBAL_SCOPE_KEY: &str = "global";

/// 旧版自我认知的文案。她第一次启动时写进库里的就是这一句，之后"缺了才补"的逻辑再也
/// 不会碰它——所以线上那一行必须靠一次性迁移换掉（见 [`migrate_self_identity`]）。
const LEGACY_SELF_IDENTITY_DESCRIPTION: &str = "我是由 AI 驱动、具有跨时间持续状态的虚拟角色。Host 和平台只是我与外部世界互动的环境，不是我的身份。";

/// 把旧的技术身份换成新的自我认知；已经是新的就返回 `None`（幂等）。
///
/// 判据是**文案**而不是 `schema_version`：`SCHEMA_VERSION` 是 mind 全类型（belief /
/// agenda / episode / …）共用的常量，为一次身份文案改动抬版本会让所有已存的 mind 行
/// 一起失效。身份内容只落在这**一行 singleton** 上，按文案精确匹配最安全。
///
/// 只换 `identity`：traits / values / limitations / long_term_goals 原样保留、version + 1，
/// 所以她这段时间沉淀出来的性格与价值观不会被覆盖。
fn migrate_self_identity(current: &SelfModel, now: DateTime<Utc>) -> Option<SelfModel> {
    if current.identity().description() != LEGACY_SELF_IDENTITY_DESCRIPTION {
        return None;
    }
    SelfModel::new(
        SelfIdentity::yunxi(),
        current.traits().to_vec(),
        current.values().clone(),
        current.limitations().to_vec(),
        current.long_term_goals().to_vec(),
        current.source(),
        now,
        current.version().saturating_add(1),
    )
    .ok()
}

#[derive(Debug, Clone)]
pub(crate) struct PostgresMindStore {
    pool: PgPool,
}

/// 把一批种子看法补齐：**逐条按命题键查，缺了才写**。返回 `(本次写入, 补齐后存在)`。
///
/// 抽成对 `BeliefStore` 泛型的自由函数，是为了能用 `InMemoryMindStore` 直接测这条
/// 逻辑：`PostgresMindStore` 的方法要真库、本地跑不了，而"重启不重复播种""不覆盖
/// 学来的同命题看法""并发启动不当成失败"恰恰是这里最该被守住的三条。
pub(crate) async fn ensure_seeds_exist(
    store: &dyn BeliefStore,
    beliefs: Vec<Belief>,
) -> Result<(usize, usize), MindStoreError> {
    let mut written = 0_usize;
    let mut present = 0_usize;
    for belief in beliefs {
        let key = normalized_key(belief.proposition());
        if store.find_by_key(MindScope::Global, &key).await?.is_some() {
            present += 1;
            continue;
        }
        match store.put(&belief, None).await {
            Ok(_) => {
                written += 1;
                present += 1;
            }
            // 并发启动时另一份进程刚写完同一条：`put` 的回查会命中
            // (scope_key, dedupe_key) 唯一约束并落成 VersionConflict。那等于
            // "别人做完了"，不是错误。
            Err(MindStoreError::VersionConflict { .. }) => present += 1,
            Err(error) => return Err(error),
        }
    }
    Ok((written, present))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MindStoreStatus {
    pub version: u64,
    pub beliefs: u64,
    pub preferences: u64,
    pub interests: u64,
    pub open_questions: u64,
    pub active_agenda: u64,
}

#[derive(Debug, Clone, Copy)]
enum RecordTable {
    Beliefs,
    Preferences,
    Interests,
    Curiosities,
    OpenQuestions,
    Agenda,
    Episodes,
}

impl RecordTable {
    const fn name(self) -> &'static str {
        match self {
            Self::Beliefs => "yunxi_beliefs",
            Self::Preferences => "yunxi_preferences",
            Self::Interests => "yunxi_interests",
            Self::Curiosities => "yunxi_curiosities",
            Self::OpenQuestions => "yunxi_open_questions",
            Self::Agenda => "yunxi_agenda_items",
            Self::Episodes => "yunxi_episodes",
        }
    }

    const fn kind(self) -> &'static str {
        match self {
            Self::Beliefs => "belief",
            Self::Preferences => "preference",
            Self::Interests => "interest",
            Self::Curiosities => "curiosity",
            Self::OpenQuestions => "open_question",
            Self::Agenda => "agenda",
            Self::Episodes => "episode",
        }
    }
}

#[derive(Debug)]
struct StoredRecord<'a, T> {
    id: Uuid,
    scope: MindScope,
    person_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    participant_ids: Vec<Uuid>,
    dedupe_key: String,
    status: &'static str,
    primary_score: f64,
    secondary_score: f64,
    expires_at: Option<DateTime<Utc>>,
    occurred_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    version: u64,
    value: &'a T,
}

impl PostgresMindStore {
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_mind_meta (
                singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
                version BIGINT NOT NULL DEFAULT 0 CHECK (version >= 0),
                schema_version SMALLINT NOT NULL DEFAULT 1 CHECK (schema_version >= 1),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
            )
            "#,
        )
        .execute(&mut *transaction)
        .await?;
        query("INSERT INTO yunxi_mind_meta (singleton) VALUES (TRUE) ON CONFLICT DO NOTHING")
            .execute(&mut *transaction)
            .await?;
        query(
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_self_model (
                singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
                payload JSONB NOT NULL,
                version BIGINT NOT NULL CHECK (version > 0),
                schema_version SMALLINT NOT NULL DEFAULT 1 CHECK (schema_version >= 1),
                updated_at TIMESTAMPTZ NOT NULL
            )
            "#,
        )
        .execute(&mut *transaction)
        .await?;
        for table in [
            RecordTable::Beliefs,
            RecordTable::Preferences,
            RecordTable::Interests,
            RecordTable::Curiosities,
            RecordTable::OpenQuestions,
            RecordTable::Agenda,
            RecordTable::Episodes,
        ] {
            let statement = format!(
                r#"
                CREATE TABLE IF NOT EXISTS {} (
                    id UUID PRIMARY KEY,
                    scope_kind TEXT NOT NULL
                        CHECK (scope_kind IN ('global', 'person', 'conversation')),
                    scope_id UUID,
                    scope_key TEXT NOT NULL,
                    person_id UUID,
                    conversation_id UUID,
                    participant_ids UUID[] NOT NULL DEFAULT '{{}}',
                    dedupe_key TEXT NOT NULL
                        CHECK (octet_length(dedupe_key) BETWEEN 1 AND 4096),
                    status TEXT NOT NULL CHECK (octet_length(status) BETWEEN 1 AND 64),
                    primary_score DOUBLE PRECISION NOT NULL DEFAULT 0,
                    secondary_score DOUBLE PRECISION NOT NULL DEFAULT 0,
                    expires_at TIMESTAMPTZ,
                    occurred_at TIMESTAMPTZ NOT NULL,
                    updated_at TIMESTAMPTZ NOT NULL,
                    version BIGINT NOT NULL CHECK (version > 0),
                    schema_version SMALLINT NOT NULL DEFAULT 1 CHECK (schema_version >= 1),
                    payload JSONB NOT NULL,
                    CHECK (
                        (scope_kind = 'global' AND scope_id IS NULL)
                        OR (scope_kind = 'person' AND scope_id = person_id AND scope_id IS NOT NULL)
                        OR (scope_kind = 'conversation' AND scope_id = conversation_id AND scope_id IS NOT NULL)
                    )
                )
                "#,
                table.name()
            );
            query(&statement).execute(&mut *transaction).await?;
            let unique_predicate = match table {
                RecordTable::Curiosities => " WHERE status IN ('open', 'asked')",
                RecordTable::OpenQuestions => " WHERE status = 'open'",
                RecordTable::Agenda => " WHERE status IN ('active', 'deferred')",
                RecordTable::Beliefs
                | RecordTable::Preferences
                | RecordTable::Interests
                | RecordTable::Episodes => "",
            };
            let unique_index = format!(
                "CREATE UNIQUE INDEX IF NOT EXISTS {}_active_scope_dedupe_idx ON {} (scope_key, dedupe_key){}",
                table.name(),
                table.name(),
                unique_predicate,
            );
            query(&unique_index).execute(&mut *transaction).await?;
            let retrieval_index = format!(
                "CREATE INDEX IF NOT EXISTS {}_retrieval_idx ON {} (scope_key, status, primary_score DESC, secondary_score DESC, updated_at DESC, id)",
                table.name(),
                table.name()
            );
            query(&retrieval_index).execute(&mut *transaction).await?;
            let person_index = format!(
                "CREATE INDEX IF NOT EXISTS {}_person_idx ON {} (person_id) WHERE person_id IS NOT NULL",
                table.name(),
                table.name()
            );
            query(&person_index).execute(&mut *transaction).await?;
            let conversation_index = format!(
                "CREATE INDEX IF NOT EXISTS {}_conversation_idx ON {} (conversation_id) WHERE conversation_id IS NOT NULL",
                table.name(),
                table.name()
            );
            query(&conversation_index)
                .execute(&mut *transaction)
                .await?;
            let expiry_index = format!(
                "CREATE INDEX IF NOT EXISTS {}_expiry_idx ON {} (expires_at, id) WHERE expires_at IS NOT NULL",
                table.name(),
                table.name()
            );
            query(&expiry_index).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// 确保自我认知存在，且不是旧版的"技术身份"。
    ///
    /// 迁移的判定与内容在 [`migrate_self_identity`]，这里只管"读—迁—写"。
    pub(crate) async fn ensure_self_model(&self) -> anyhow::Result<()> {
        let Some(current) = SelfModelStore::get(self)
            .await
            .map_err(anyhow::Error::from)?
        else {
            let seed = SelfModel::seed_yunxi(Utc::now());
            match SelfModelStore::put(self, &seed, None).await {
                Ok(_) | Err(MindStoreError::VersionConflict { .. }) => {}
                Err(error) => return Err(anyhow::Error::from(error)),
            }
            return Ok(());
        };
        if current.identity().description() != LEGACY_SELF_IDENTITY_DESCRIPTION {
            return Ok(());
        }
        let Some(migrated) = migrate_self_identity(&current, Utc::now()) else {
            return Ok(());
        };
        match SelfModelStore::put(self, &migrated, Some(current.version())).await {
            Ok(_) => kovi::log::info!(
                "自我认知已迁移：去掉「AI 驱动 / 虚拟角色」这类技术身份声明（版本 {} -> {}）",
                current.version(),
                migrated.version()
            ),
            // 并发启动时另一份进程可能已经迁过：版本冲突等于"别人做完了"，不是错误。
            Err(MindStoreError::VersionConflict { .. }) => {}
            Err(error) => return Err(anyhow::Error::from(error)),
        }
        Ok(())
    }

    #[must_use]
    pub(crate) fn services(self: &std::sync::Arc<Self>) -> MindServices {
        MindServices::from_store(std::sync::Arc::clone(self))
    }

    /// 确保人设种下的基础看法存在：**每条命题缺了才补**。
    ///
    /// 与 [`Self::ensure_self_model`] 同一套契约——查、缺了才写、并发启动不报错。
    /// 区别只在于幂等的键：自我认知是一行 singleton，种子看法按**命题键**逐条判。
    ///
    /// **已有的同命题看法一律让位。** 若这条命题已经由反思学出来（`source` 是
    /// `Reflection` / `Conversation`），它比种子更贴她此刻的状态；种子这时候插进去
    /// 就是拿人设覆盖经历。只有"这条命题根本不存在"才写。
    ///
    /// 返回值是**库里当前存在的种子条数**（不是本次写入条数），启动自检要靠它把
    /// 种子从"候选表是否为空"里扣掉，见 `yunxi::initialize`。本次写入多少条只进日志。
    pub(crate) async fn ensure_seed_beliefs(&self) -> anyhow::Result<usize> {
        let (written, present) = ensure_seeds_exist(self, seeded_beliefs(Utc::now()))
            .await
            .map_err(anyhow::Error::from)?;
        if written > 0 {
            kovi::log::info!(
                "人设种子看法已写入：新增 {written} 条基础立场（当前共 {present} 条）"
            );
        }
        Ok(present)
    }

    pub(crate) async fn status(&self) -> Result<MindStoreStatus, MindStoreError> {
        let row = query(
            r#"
            SELECT
                (SELECT version FROM yunxi_mind_meta WHERE singleton = TRUE) AS version,
                (SELECT COUNT(*) FROM yunxi_beliefs) AS beliefs,
                (SELECT COUNT(*) FROM yunxi_preferences) AS preferences,
                (SELECT COUNT(*) FROM yunxi_interests) AS interests,
                (SELECT COUNT(*) FROM yunxi_open_questions WHERE status = 'open') AS open_questions,
                (SELECT COUNT(*) FROM yunxi_agenda_items WHERE status = 'active') AS active_agenda
            "#,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(MindStoreError::storage)?;
        Ok(MindStoreStatus {
            version: database_count(&row, "version")?,
            beliefs: database_count(&row, "beliefs")?,
            preferences: database_count(&row, "preferences")?,
            interests: database_count(&row, "interests")?,
            open_questions: database_count(&row, "open_questions")?,
            active_agenda: database_count(&row, "active_agenda")?,
        })
    }

    pub(crate) async fn cleanup(&self, now: DateTime<Utc>) -> Result<u64, MindStoreError> {
        let mut transaction = self.pool.begin().await.map_err(MindStoreError::storage)?;
        lock_meta(&mut transaction).await?;
        let model_config = crate::config::get();
        let memory_config = model_config.memory();
        let episode_retention_days = memory_config.episode_retention_days();
        let episode_cutoff = now - chrono::Duration::days(episode_retention_days);
        let episode_protected_salience = f64::from(memory_config.episode_protected_salience());
        let episode_max_per_scope =
            i64::try_from(memory_config.episode_max_per_scope()).map_err(|_| {
                MindStoreError::InvalidRequest {
                    reason: "episode scope capacity exceeds PostgreSQL BIGINT",
                }
            })?;
        let curiosities = query(
            "DELETE FROM yunxi_curiosities WHERE expires_at IS NOT NULL AND expires_at <= $1",
        )
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        let agenda = query(
            "DELETE FROM yunxi_agenda_items WHERE status IN ('resolved', 'dropped') AND updated_at < $1",
        )
        .bind(now - chrono::Duration::days(7))
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        // Episodes are intentionally retained longer than the V1 memory cache,
        // but known statuses still need a deterministic per-scope bound. Age
        // cleanup only removes resolved, low-value rows. Capacity cleanup
        // ranks known rows by protection priority; unknown statuses are
        // deliberately excluded so a future status can never be deleted by
        // an older binary (fail closed).
        let expired_episodes = query(
            r#"
            DELETE FROM yunxi_episodes
            WHERE occurred_at < $1
              AND status = 'resolved'
              AND primary_score < $2
              AND secondary_score < $2
            "#,
        )
        .bind(episode_cutoff)
        .bind(episode_protected_salience)
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        let capped_episodes = query(
            r#"
            WITH ranked AS (
                SELECT
                    id,
                    primary_score,
                    secondary_score,
                    ROW_NUMBER() OVER (
                        PARTITION BY scope_kind, scope_id
                        ORDER BY
                            CASE
                                WHEN status = 'unresolved' THEN 2
                                WHEN primary_score >= $2
                                  OR secondary_score >= $2 THEN 1
                                ELSE 0
                            END DESC,
                            primary_score DESC,
                            secondary_score DESC,
                            occurred_at DESC,
                            id
                    ) AS retention_rank
                FROM yunxi_episodes
                WHERE status IN ('resolved', 'unresolved')
            ), evictable AS (
                SELECT id
                FROM ranked
                WHERE retention_rank > $1
            )
            DELETE FROM yunxi_episodes AS episode
            USING evictable
            WHERE episode.id = evictable.id
            "#,
        )
        .bind(episode_max_per_scope)
        .bind(episode_protected_salience)
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        // Beliefs / preferences / interests / open questions are dedupe-keyed
        // (a re-encountered proposition updates the existing row), so growth is
        // only from genuinely new distinct records. Still cap each scope so a
        // long-running deployment cannot accumulate unbounded knowledge state.
        // We keep the most recently updated records and only evict the oldest
        // once a scope exceeds the cap, mirroring the episode bound.
        // Beliefs 单独处理（下面），其余三类仍是"整表按 scope 取最近 N 条"。
        let repository_scope_cap: i64 = 256;
        // 退休信念按寿命清理：`expires_at` 就是 `valid_until`，过了保留窗口才删。
        let retired_belief_cutoff = now - chrono::Duration::days(RETIRED_BELIEF_RETENTION_DAYS);
        let retired_beliefs = query(
            "DELETE FROM yunxi_beliefs
             WHERE expires_at IS NOT NULL AND expires_at <= $1",
        )
        .bind(retired_belief_cutoff)
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        // 活着（没过期）的信念才吃 scope 上限：退休的那些不该把当前知识挤出去，
        // 它们有自己的寿命（上面那条）。
        let capped_beliefs = query(
            r#"
            WITH ranked AS (
                SELECT id,
                       ROW_NUMBER() OVER (
                           PARTITION BY scope_key
                           ORDER BY updated_at DESC, id
                       ) AS retention_rank
                FROM yunxi_beliefs
                WHERE expires_at IS NULL OR expires_at > $1
            ), evictable AS (
                SELECT id FROM ranked WHERE retention_rank > $2
            )
            DELETE FROM yunxi_beliefs AS record
            USING evictable
            WHERE record.id = evictable.id
            "#,
        )
        .bind(now)
        .bind(repository_scope_cap)
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        // 删完之后把悬空引用一起收掉：`related_beliefs` 里指着已经不存在的信念的条目
        // 没有意义，留着只会让"这条问题由哪些看法支撑"越读越错。这里按"存在性"过滤而不是
        // 只按本轮删掉的 id 过滤，所以历史遗留的悬空引用也会自愈。
        let pruned_belief_refs = query(
            r#"
            UPDATE yunxi_open_questions AS question
            SET payload = jsonb_set(
                    question.payload,
                    '{related_beliefs}',
                    COALESCE((
                        SELECT jsonb_agg(entry)
                        FROM jsonb_array_elements(question.payload -> 'related_beliefs') AS entry
                        WHERE EXISTS (
                            SELECT 1 FROM yunxi_beliefs AS belief
                            WHERE belief.id::text = (entry #>> '{}')
                        )
                    ), '[]'::jsonb)
                )
            WHERE jsonb_typeof(question.payload -> 'related_beliefs') = 'array'
              AND EXISTS (
                    SELECT 1
                    FROM jsonb_array_elements(question.payload -> 'related_beliefs') AS entry
                    WHERE NOT EXISTS (
                        SELECT 1 FROM yunxi_beliefs AS belief
                        WHERE belief.id::text = (entry #>> '{}')
                    )
              )
            "#,
        )
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        let mut capped_repository = retired_beliefs
            .saturating_add(capped_beliefs)
            .saturating_add(pruned_belief_refs);
        for table in [
            RecordTable::Preferences,
            RecordTable::Interests,
            RecordTable::OpenQuestions,
        ] {
            let table_name = table.name();
            let statement = format!(
                r#"
                WITH ranked AS (
                    SELECT id,
                           ROW_NUMBER() OVER (
                               PARTITION BY scope_key
                               ORDER BY updated_at DESC, id
                           ) AS retention_rank
                    FROM {table_name}
                ), evictable AS (
                    SELECT id
                    FROM ranked
                    WHERE retention_rank > $1
                )
                DELETE FROM {table_name} AS record
                USING evictable
                WHERE record.id = evictable.id
                "#
            );
            let deleted = query(&statement)
                .bind(repository_scope_cap)
                .execute(&mut *transaction)
                .await
                .map_err(MindStoreError::storage)?
                .rows_affected();
            capped_repository = capped_repository.saturating_add(deleted);
        }
        // 放在**所有上限清理之后**：它删的是"指向已经不存在的 curiosity / open
        // question"的议程行，而本轮刚被上限清掉的那些正是它要找的目标。放在前面的话，
        // 这些残留要等下一轮（可能是明天）才被收掉。
        let orphaned_agenda = query(
            r#"
            DELETE FROM yunxi_agenda_items AS agenda
            WHERE agenda.status IN ('active', 'deferred')
              AND (
                    (
                        agenda.dedupe_key LIKE 'curiosity:%'
                        AND NOT EXISTS (
                            SELECT 1
                            FROM yunxi_curiosities AS curiosity
                            WHERE agenda.dedupe_key = 'curiosity:' || curiosity.id::text
                              AND curiosity.status IN ('open', 'asked')
                              AND (curiosity.expires_at IS NULL OR curiosity.expires_at > $1)
                        )
                    )
                    OR
                    (
                        agenda.dedupe_key LIKE 'open_question:%'
                        AND NOT EXISTS (
                            SELECT 1
                            FROM yunxi_open_questions AS question
                            WHERE agenda.dedupe_key = 'open_question:' || question.id::text
                              AND question.status = 'open'
                        )
                    )
              )
            "#,
        )
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(MindStoreError::storage)?
        .rows_affected();
        let removed = orphaned_agenda
            .saturating_add(curiosities)
            .saturating_add(agenda)
            .saturating_add(expired_episodes)
            .saturating_add(capped_episodes)
            .saturating_add(capped_repository);
        if removed > 0 {
            bump_meta(&mut transaction).await?;
        }
        transaction
            .commit()
            .await
            .map_err(MindStoreError::storage)?;
        Ok(removed)
    }
}

/// 已经退休（`valid_until` 已过）的信念保留多久。
///
/// 退休是"她改主意了"，那条命题的 `(scope_key, dedupe_key)` 唯一索引还在：只要行还在，
/// 同一个命题再次出现就会**原地更新**；行被删掉之后再出现，就会以一个新的 UUID 重新插入，
/// 而 `open_question.related_beliefs` 之类还指着旧 id（悬空引用）。留一个窗口让这件事自然
/// 过期，同时给退休信念自己一个有界的寿命。
const RETIRED_BELIEF_RETENTION_DAYS: i64 = 30;

fn database_count(row: &sqlx_postgres::PgRow, column: &str) -> Result<u64, MindStoreError> {
    let value = row
        .try_get::<i64, _>(column)
        .map_err(MindStoreError::storage)?;
    u64::try_from(value).map_err(MindStoreError::storage)
}

fn scope_columns(scope: MindScope) -> (&'static str, Option<Uuid>, String) {
    match scope {
        MindScope::Global => ("global", None, GLOBAL_SCOPE_KEY.to_owned()),
        MindScope::Person { person_id } => {
            let id = person_id.into_uuid();
            ("person", Some(id), format!("person:{id}"))
        }
        MindScope::Conversation { conversation_id } => {
            let id = conversation_id.into_uuid();
            ("conversation", Some(id), format!("conversation:{id}"))
        }
    }
}

fn scope_keys(scopes: &[MindScope]) -> Vec<String> {
    scopes
        .iter()
        .copied()
        .map(|scope| scope_columns(scope).2)
        .collect()
}

fn validate_limit(limit: usize) -> Result<i64, MindStoreError> {
    if limit > MAX_LIST_LIMIT {
        return Err(MindStoreError::InvalidRequest {
            reason: "mind query limit exceeds 128",
        });
    }
    Ok(limit as i64)
}

async fn lock_meta(transaction: &mut Transaction<'_, Postgres>) -> Result<u64, MindStoreError> {
    let row = query("SELECT version FROM yunxi_mind_meta WHERE singleton = TRUE FOR UPDATE")
        .fetch_one(&mut **transaction)
        .await
        .map_err(MindStoreError::storage)?;
    let version: i64 = row.try_get("version").map_err(MindStoreError::storage)?;
    u64::try_from(version).map_err(|_| MindStoreError::InvalidRequest {
        reason: "stored mind version is negative",
    })
}

async fn bump_meta(transaction: &mut Transaction<'_, Postgres>) -> Result<u64, MindStoreError> {
    let row = query(
        "UPDATE yunxi_mind_meta SET version = version + 1, updated_at = now() WHERE singleton = TRUE RETURNING version",
    )
    .fetch_one(&mut **transaction)
    .await
    .map_err(MindStoreError::storage)?;
    let version: i64 = row.try_get("version").map_err(MindStoreError::storage)?;
    u64::try_from(version).map_err(|_| MindStoreError::InvalidRequest {
        reason: "stored mind version is negative",
    })
}

async fn payload_by_id<T: DeserializeOwned>(
    pool: &PgPool,
    table: RecordTable,
    id: Uuid,
) -> Result<Option<T>, MindStoreError> {
    let statement = format!("SELECT payload FROM {} WHERE id = $1", table.name());
    let row = query(&statement)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(MindStoreError::storage)?;
    row.map(|row| decode_row(&row)).transpose()
}

async fn payload_by_id_tx<T: DeserializeOwned>(
    transaction: &mut Transaction<'_, Postgres>,
    table: RecordTable,
    id: Uuid,
) -> Result<Option<T>, MindStoreError> {
    let statement = format!("SELECT payload FROM {} WHERE id = $1", table.name());
    let row = query(&statement)
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(MindStoreError::storage)?;
    row.map(|row| decode_row(&row)).transpose()
}

async fn payload_by_key<T: DeserializeOwned>(
    pool: &PgPool,
    table: RecordTable,
    scope: MindScope,
    dedupe_key: &str,
    active_statuses: Option<&[&str]>,
) -> Result<Option<T>, MindStoreError> {
    let (_, _, scope_key) = scope_columns(scope);
    let statement = if active_statuses.is_some() {
        format!(
            "SELECT payload FROM {} WHERE scope_key = $1 AND dedupe_key = $2 AND status = ANY($3) LIMIT 1",
            table.name()
        )
    } else {
        format!(
            "SELECT payload FROM {} WHERE scope_key = $1 AND dedupe_key = $2 LIMIT 1",
            table.name()
        )
    };
    let mut query = query(&statement).bind(scope_key).bind(dedupe_key);
    if let Some(statuses) = active_statuses {
        query = query.bind(statuses);
    }
    let row = query
        .fetch_optional(pool)
        .await
        .map_err(MindStoreError::storage)?;
    row.map(|row| decode_row(&row)).transpose()
}

async fn list_payloads<T: DeserializeOwned>(
    pool: &PgPool,
    table: RecordTable,
    scopes: &[MindScope],
    search: &str,
    statuses: Option<&[&str]>,
    now: Option<DateTime<Utc>>,
    limit: usize,
) -> Result<Vec<T>, MindStoreError> {
    let limit = validate_limit(limit)?;
    if limit == 0 || scopes.is_empty() {
        return Ok(Vec::new());
    }
    let scope_keys = scope_keys(scopes);
    let search = search.trim();
    let search_enabled = !search.is_empty();
    let search_terms = lexical_terms(search);
    if search_enabled && search_terms.is_empty() {
        return Ok(Vec::new());
    }
    let statement = format!(
        r#"
        SELECT payload
        FROM {}
        WHERE scope_key = ANY($1)
          AND ($2::TEXT[] IS NULL OR status = ANY($2))
          AND ($3::TIMESTAMPTZ IS NULL OR expires_at IS NULL OR expires_at > $3)
          AND (
            NOT $4::BOOLEAN
            OR EXISTS (
              SELECT 1
              FROM unnest($5::TEXT[]) AS search_term
              WHERE CASE
                WHEN search_term ~ '^[a-z0-9]+$' THEN
                  search_term = ANY(
                    regexp_split_to_array(lower(dedupe_key), '[^a-z0-9]+')
                  )
                ELSE strpos(lower(dedupe_key), search_term) > 0
              END
            )
          )
        ORDER BY
          CASE WHEN NOT $4::BOOLEAN THEN 0 ELSE (
            SELECT COUNT(*)
            FROM unnest($5::TEXT[]) AS search_term
            WHERE CASE
              WHEN search_term ~ '^[a-z0-9]+$' THEN
                search_term = ANY(
                  regexp_split_to_array(lower(dedupe_key), '[^a-z0-9]+')
                )
              ELSE strpos(lower(dedupe_key), search_term) > 0
            END
          ) END DESC,
          primary_score DESC,
          secondary_score DESC,
          updated_at DESC,
          id
        LIMIT $6
        "#,
        table.name()
    );
    let status_values = statuses.map(|values| values.to_vec());
    let rows = query(&statement)
        .bind(scope_keys)
        .bind(status_values)
        .bind(now)
        .bind(search_enabled)
        .bind(search_terms)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(MindStoreError::storage)?;
    rows.iter().map(decode_row).collect()
}

fn decode_row<T: DeserializeOwned>(row: &sqlx_postgres::PgRow) -> Result<T, MindStoreError> {
    let value: Value = row.try_get("payload").map_err(MindStoreError::storage)?;
    serde_json::from_value(value).map_err(MindStoreError::storage)
}

async fn put_record<T: Serialize>(
    pool: &PgPool,
    table: RecordTable,
    record: StoredRecord<'_, T>,
    expected_version: Option<u64>,
) -> Result<Value, MindStoreError> {
    let mut transaction = pool.begin().await.map_err(MindStoreError::storage)?;
    lock_meta(&mut transaction).await?;
    // 用量记账：Mind 记录也是"写进记忆"，按 payload 大小估算。
    let payload_tokens = record
        .value
        .serialize(serde_json::value::Serializer)
        .ok()
        .map(|value| crate::metrics::approx_tokens(&value.to_string()))
        .unwrap_or_default();
    let payload = put_record_tx(&mut transaction, table, record, expected_version).await?;
    bump_meta(&mut transaction).await?;
    transaction
        .commit()
        .await
        .map_err(MindStoreError::storage)?;
    crate::metrics::record(crate::metrics::Metric::MemorySavedTokens, payload_tokens);
    Ok(payload)
}

async fn put_record_tx<T: Serialize>(
    transaction: &mut Transaction<'_, Postgres>,
    table: RecordTable,
    record: StoredRecord<'_, T>,
    expected_version: Option<u64>,
) -> Result<Value, MindStoreError> {
    match expected_version {
        None if record.version != 1 => {
            return Err(MindStoreError::InvalidRequest {
                reason: "new mind records must start at version 1",
            });
        }
        Some(expected) if record.version != expected.saturating_add(1) => {
            return Err(MindStoreError::VersionConflict {
                kind: table.kind(),
                id: record.id.to_string(),
                expected: expected.saturating_add(1),
                actual: record.version,
            });
        }
        _ => {}
    }
    let (scope_kind, scope_id, scope_key) = scope_columns(record.scope);
    let payload = serde_json::to_value(record.value).map_err(MindStoreError::storage)?;
    let version = i64::try_from(record.version).map_err(|_| MindStoreError::InvalidRequest {
        reason: "mind record version exceeds PostgreSQL BIGINT",
    })?;
    let returned = if let Some(expected) = expected_version {
        let statement = format!(
            r#"
            UPDATE {}
            SET scope_kind = $2, scope_id = $3, scope_key = $4,
                person_id = $5, conversation_id = $6, participant_ids = $7,
                dedupe_key = $8, status = $9, primary_score = $10,
                secondary_score = $11, expires_at = $12, occurred_at = $13,
                updated_at = $14, version = $15, payload = $16
            WHERE id = $1 AND version = $17
            RETURNING payload
            "#,
            table.name()
        );
        query(&statement)
            .bind(record.id)
            .bind(scope_kind)
            .bind(scope_id)
            .bind(scope_key)
            .bind(record.person_id)
            .bind(record.conversation_id)
            .bind(record.participant_ids)
            .bind(&record.dedupe_key)
            .bind(record.status)
            .bind(record.primary_score)
            .bind(record.secondary_score)
            .bind(record.expires_at)
            .bind(record.occurred_at)
            .bind(record.updated_at)
            .bind(version)
            .bind(payload)
            .bind(
                i64::try_from(expected).map_err(|_| MindStoreError::InvalidRequest {
                    reason: "expected mind version exceeds PostgreSQL BIGINT",
                })?,
            )
            .fetch_optional(&mut **transaction)
            .await
            .map_err(MindStoreError::storage)?
    } else {
        let statement = format!(
            r#"
            INSERT INTO {} (
                id, scope_kind, scope_id, scope_key, person_id, conversation_id,
                participant_ids, dedupe_key, status, primary_score, secondary_score,
                expires_at, occurred_at, updated_at, version, payload
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
            ON CONFLICT DO NOTHING
            RETURNING payload
            "#,
            table.name()
        );
        query(&statement)
            .bind(record.id)
            .bind(scope_kind)
            .bind(scope_id)
            .bind(scope_key)
            .bind(record.person_id)
            .bind(record.conversation_id)
            .bind(record.participant_ids)
            .bind(&record.dedupe_key)
            .bind(record.status)
            .bind(record.primary_score)
            .bind(record.secondary_score)
            .bind(record.expires_at)
            .bind(record.occurred_at)
            .bind(record.updated_at)
            .bind(version)
            .bind(payload)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(MindStoreError::storage)?
    };
    if let Some(row) = returned {
        return row.try_get("payload").map_err(MindStoreError::storage);
    }
    let statement = format!(
        "SELECT id, version FROM {} WHERE id = $1 OR (scope_key = $2 AND dedupe_key = $3) LIMIT 1",
        table.name()
    );
    let conflict = query(&statement)
        .bind(record.id)
        .bind(scope_columns(record.scope).2)
        .bind(&record.dedupe_key)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(MindStoreError::storage)?;
    // 回查不到任何冲突行：说明这次失败**不是**版本不符。最典型的是"按 id 更新一条
    // 已经不存在的记录"——以前这里报 `VersionConflict { expected: N, actual: 0 }`，
    // 调用方会以为自己拿了个过期版本，实际是那条记录没了（`NotFound`）。
    let Some(row) = conflict else {
        return Err(match expected_version {
            Some(_) => MindStoreError::NotFound {
                kind: table.kind(),
                id: record.id.to_string(),
            },
            // 新建路径走到这里意味着被一个我们认不出的约束挡住了（这两张表上只有
            // 主键与 (scope_key, dedupe_key) 两个唯一约束，正常不会发生）。如实说
            // "约束冲突未知"，别再伪装成版本问题。
            None => MindStoreError::InvalidRequest {
                reason: "mind insert conflicted on an unidentified constraint",
            },
        });
    };
    let id = row.try_get::<Uuid, _>("id").unwrap_or(record.id);
    let actual = row.try_get::<i64, _>("version").unwrap_or(0).max(0) as u64;
    Err(MindStoreError::VersionConflict {
        kind: table.kind(),
        id: id.to_string(),
        expected: expected_version.unwrap_or(0),
        actual,
    })
}

fn decode_and_validate<T>(
    payload: Value,
    validate: impl FnOnce(&T) -> Result<(), yunxi_core::MindValidationError>,
) -> Result<T, MindStoreError>
where
    T: DeserializeOwned,
{
    let value: T = serde_json::from_value(payload).map_err(MindStoreError::storage)?;
    validate(&value)?;
    Ok(value)
}

fn scope_ids(scope: MindScope) -> (Option<Uuid>, Option<Uuid>) {
    match scope {
        MindScope::Global => (None, None),
        MindScope::Person { person_id } => (Some(person_id.into_uuid()), None),
        MindScope::Conversation { conversation_id } => (None, Some(conversation_id.into_uuid())),
    }
}

fn curiosity_status(status: CuriosityStatus) -> &'static str {
    match status {
        CuriosityStatus::Open => "open",
        CuriosityStatus::Asked => "asked",
        CuriosityStatus::Resolved => "resolved",
        CuriosityStatus::Dropped => "dropped",
        CuriosityStatus::Expired => "expired",
    }
}

fn open_question_status(status: OpenQuestionStatus) -> &'static str {
    match status {
        OpenQuestionStatus::Open => "open",
        OpenQuestionStatus::Resolved => "resolved",
        OpenQuestionStatus::Dropped => "dropped",
    }
}

fn agenda_status(status: AgendaStatus) -> &'static str {
    match status {
        AgendaStatus::Active => "active",
        AgendaStatus::Deferred => "deferred",
        AgendaStatus::Resolved => "resolved",
        AgendaStatus::Dropped => "dropped",
    }
}

fn belief_record(belief: &Belief) -> StoredRecord<'_, Belief> {
    let (person_id, conversation_id) = scope_ids(belief.scope());
    StoredRecord {
        id: belief.id().into_uuid(),
        scope: belief.scope(),
        person_id,
        conversation_id,
        participant_ids: Vec::new(),
        dedupe_key: belief.proposition_key().to_owned(),
        status: "active",
        primary_score: f64::from(belief.confidence()),
        secondary_score: f64::from(belief.stability()),
        expires_at: belief.valid_until(),
        occurred_at: belief.created_at(),
        updated_at: belief.updated_at(),
        version: belief.version(),
        value: belief,
    }
}

fn preference_record(preference: &Preference) -> StoredRecord<'_, Preference> {
    StoredRecord {
        id: preference.id().into_uuid(),
        scope: MindScope::Global,
        person_id: None,
        conversation_id: None,
        participant_ids: Vec::new(),
        dedupe_key: preference.subject_key().to_owned(),
        status: "active",
        primary_score: f64::from(preference.intensity() * preference.confidence()),
        secondary_score: f64::from(preference.valence().abs()),
        expires_at: None,
        occurred_at: preference.updated_at(),
        updated_at: preference.updated_at(),
        version: preference.version(),
        value: preference,
    }
}

fn interest_record(interest: &Interest) -> StoredRecord<'_, Interest> {
    StoredRecord {
        id: interest.id().into_uuid(),
        scope: MindScope::Global,
        person_id: None,
        conversation_id: None,
        participant_ids: Vec::new(),
        dedupe_key: interest.topic_key().to_owned(),
        status: "active",
        primary_score: f64::from(interest.activation()),
        secondary_score: f64::from(interest.long_term_affinity()),
        expires_at: None,
        occurred_at: interest.updated_at(),
        updated_at: interest.updated_at(),
        version: interest.version(),
        value: interest,
    }
}

fn curiosity_record(curiosity: &CuriosityItem) -> StoredRecord<'_, CuriosityItem> {
    let (_, scope_conversation) = scope_ids(curiosity.scope());
    StoredRecord {
        id: curiosity.id().into_uuid(),
        scope: curiosity.scope(),
        person_id: curiosity.subject().map(yunxi_core::PersonId::into_uuid),
        conversation_id: curiosity
            .conversation_id()
            .map(yunxi_core::ConversationId::into_uuid)
            .or(scope_conversation),
        participant_ids: curiosity
            .subject()
            .map(yunxi_core::PersonId::into_uuid)
            .into_iter()
            .collect(),
        dedupe_key: curiosity.question_key().to_owned(),
        status: curiosity_status(curiosity.status()),
        primary_score: f64::from(curiosity.salience()),
        secondary_score: 0.0,
        expires_at: curiosity.expires_at(),
        occurred_at: curiosity.updated_at(),
        updated_at: curiosity.updated_at(),
        version: curiosity.version(),
        value: curiosity,
    }
}

fn open_question_record(question: &OpenQuestion) -> StoredRecord<'_, OpenQuestion> {
    let (person_id, conversation_id) = scope_ids(question.scope());
    StoredRecord {
        id: question.id().into_uuid(),
        scope: question.scope(),
        person_id,
        conversation_id,
        participant_ids: Vec::new(),
        dedupe_key: question.question_key().to_owned(),
        status: open_question_status(question.status()),
        primary_score: f64::from(question.salience()),
        secondary_score: 0.0,
        expires_at: None,
        occurred_at: question.updated_at(),
        updated_at: question.updated_at(),
        version: question.version(),
        value: question,
    }
}

fn agenda_record(item: &AgendaItem) -> StoredRecord<'_, AgendaItem> {
    let (person_id, conversation_id) = scope_ids(item.scope());
    StoredRecord {
        id: item.id().into_uuid(),
        scope: item.scope(),
        person_id,
        conversation_id,
        participant_ids: Vec::new(),
        dedupe_key: item.subject().dedupe_key(),
        status: agenda_status(item.status()),
        primary_score: f64::from(item.salience()),
        secondary_score: f64::from(item.activation()),
        expires_at: item.cooldown_until(),
        occurred_at: item.updated_at(),
        updated_at: item.updated_at(),
        version: item.version(),
        value: item,
    }
}

fn episode_record(episode: &Episode) -> StoredRecord<'_, Episode> {
    let (person_id, conversation_id) = scope_ids(episode.scope());
    StoredRecord {
        id: episode.id().into_uuid(),
        scope: episode.scope(),
        person_id,
        conversation_id,
        participant_ids: episode
            .participants()
            .iter()
            .copied()
            .map(yunxi_core::PersonId::into_uuid)
            .collect(),
        dedupe_key: episode.id().to_string(),
        status: if episode.unresolved() {
            "unresolved"
        } else {
            "resolved"
        },
        primary_score: f64::from(episode.salience()),
        secondary_score: f64::from(episode.emotional_weight().abs()),
        expires_at: None,
        occurred_at: episode.occurred_at(),
        updated_at: episode.occurred_at(),
        version: episode.version(),
        value: episode,
    }
}

impl SelfModelStore for PostgresMindStore {
    fn get(&self) -> MindStoreFuture<'_, Option<SelfModel>> {
        Box::pin(async move {
            let row = query("SELECT payload FROM yunxi_self_model WHERE singleton = TRUE")
                .fetch_optional(&self.pool)
                .await
                .map_err(MindStoreError::storage)?;
            row.map(|row| {
                let value = decode_row::<SelfModel>(&row)?;
                value.validate()?;
                Ok(value)
            })
            .transpose()
        })
    }

    fn put<'a>(
        &'a self,
        model: &'a SelfModel,
        expected_version: Option<u64>,
    ) -> MindStoreFuture<'a, SelfModel> {
        Box::pin(async move {
            model.validate()?;
            match expected_version {
                None if model.version() != 1 => {
                    return Err(MindStoreError::InvalidRequest {
                        reason: "new self model must start at version 1",
                    });
                }
                Some(expected) if model.version() != expected.saturating_add(1) => {
                    return Err(MindStoreError::VersionConflict {
                        kind: "self_model",
                        id: "singleton".to_owned(),
                        expected: expected.saturating_add(1),
                        actual: model.version(),
                    });
                }
                _ => {}
            }
            let payload = serde_json::to_value(model).map_err(MindStoreError::storage)?;
            let mut transaction = self.pool.begin().await.map_err(MindStoreError::storage)?;
            lock_meta(&mut transaction).await?;
            let returned = if let Some(expected) = expected_version {
                query(
                    r#"
                    UPDATE yunxi_self_model
                    SET payload = $1, version = $2, updated_at = $3
                    WHERE singleton = TRUE AND version = $4
                    RETURNING payload
                    "#,
                )
                .bind(payload)
                .bind(i64::try_from(model.version()).map_err(|_| {
                    MindStoreError::InvalidRequest {
                        reason: "self-model version exceeds PostgreSQL BIGINT",
                    }
                })?)
                .bind(model.updated_at())
                .bind(
                    i64::try_from(expected).map_err(|_| MindStoreError::InvalidRequest {
                        reason: "expected self-model version exceeds PostgreSQL BIGINT",
                    })?,
                )
                .fetch_optional(&mut *transaction)
                .await
                .map_err(MindStoreError::storage)?
            } else {
                query(
                    r#"
                    INSERT INTO yunxi_self_model (singleton, payload, version, updated_at)
                    VALUES (TRUE, $1, 1, $2)
                    ON CONFLICT DO NOTHING
                    RETURNING payload
                    "#,
                )
                .bind(payload)
                .bind(model.updated_at())
                .fetch_optional(&mut *transaction)
                .await
                .map_err(MindStoreError::storage)?
            };
            let Some(row) = returned else {
                let row = query("SELECT version FROM yunxi_self_model WHERE singleton = TRUE")
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(MindStoreError::storage)?;
                let actual = row
                    .and_then(|row| row.try_get::<i64, _>("version").ok())
                    .unwrap_or(0)
                    .max(0) as u64;
                return Err(MindStoreError::VersionConflict {
                    kind: "self_model",
                    id: "singleton".to_owned(),
                    expected: expected_version.unwrap_or(0),
                    actual,
                });
            };
            bump_meta(&mut transaction).await?;
            transaction
                .commit()
                .await
                .map_err(MindStoreError::storage)?;
            let payload: Value = row.try_get("payload").map_err(MindStoreError::storage)?;
            decode_and_validate(payload, SelfModel::validate)
        })
    }
}

impl BeliefStore for PostgresMindStore {
    fn get(&self, id: BeliefId) -> MindStoreFuture<'_, Option<Belief>> {
        Box::pin(async move {
            let value = payload_by_id(&self.pool, RecordTable::Beliefs, id.into_uuid()).await?;
            if let Some(value) = &value {
                Belief::validate(value)?;
            }
            Ok(value)
        })
    }

    fn find_by_key<'a>(
        &'a self,
        scope: MindScope,
        proposition_key: &'a str,
    ) -> MindStoreFuture<'a, Option<Belief>> {
        Box::pin(async move {
            let value = payload_by_key(
                &self.pool,
                RecordTable::Beliefs,
                scope,
                proposition_key,
                None,
            )
            .await?;
            if let Some(value) = &value {
                Belief::validate(value)?;
            }
            Ok(value)
        })
    }

    fn put<'a>(
        &'a self,
        belief: &'a Belief,
        expected_version: Option<u64>,
    ) -> MindStoreFuture<'a, Belief> {
        Box::pin(async move {
            belief.validate()?;
            let payload = put_record(
                &self.pool,
                RecordTable::Beliefs,
                belief_record(belief),
                expected_version,
            )
            .await?;
            decode_and_validate(payload, Belief::validate)
        })
    }

    fn relevant<'a>(
        &'a self,
        scopes: &'a [MindScope],
        query_text: &'a str,
        now: DateTime<Utc>,
        limit: usize,
    ) -> MindStoreFuture<'a, Vec<Belief>> {
        Box::pin(async move {
            let values: Vec<Belief> = list_payloads(
                &self.pool,
                RecordTable::Beliefs,
                scopes,
                query_text,
                Some(&["active"]),
                Some(now),
                limit,
            )
            .await?;
            for value in &values {
                value.validate()?;
            }
            Ok(values)
        })
    }
}

impl PreferenceStore for PostgresMindStore {
    fn get(&self, id: PreferenceId) -> MindStoreFuture<'_, Option<Preference>> {
        Box::pin(async move {
            let value = payload_by_id(&self.pool, RecordTable::Preferences, id.into_uuid()).await?;
            if let Some(value) = &value {
                Preference::validate(value)?;
            }
            Ok(value)
        })
    }

    fn find_by_key<'a>(&'a self, subject_key: &'a str) -> MindStoreFuture<'a, Option<Preference>> {
        Box::pin(async move {
            let value = payload_by_key(
                &self.pool,
                RecordTable::Preferences,
                MindScope::Global,
                subject_key,
                None,
            )
            .await?;
            if let Some(value) = &value {
                Preference::validate(value)?;
            }
            Ok(value)
        })
    }

    fn put<'a>(
        &'a self,
        preference: &'a Preference,
        expected_version: Option<u64>,
    ) -> MindStoreFuture<'a, Preference> {
        Box::pin(async move {
            preference.validate()?;
            let payload = put_record(
                &self.pool,
                RecordTable::Preferences,
                preference_record(preference),
                expected_version,
            )
            .await?;
            decode_and_validate(payload, Preference::validate)
        })
    }

    fn relevant<'a>(
        &'a self,
        query_text: &'a str,
        limit: usize,
    ) -> MindStoreFuture<'a, Vec<Preference>> {
        Box::pin(async move {
            let values: Vec<Preference> = list_payloads(
                &self.pool,
                RecordTable::Preferences,
                &[MindScope::Global],
                query_text,
                Some(&["active"]),
                None,
                limit,
            )
            .await?;
            for value in &values {
                value.validate()?;
            }
            Ok(values)
        })
    }
}

impl InterestStore for PostgresMindStore {
    fn get(&self, id: InterestId) -> MindStoreFuture<'_, Option<Interest>> {
        Box::pin(async move {
            let value = payload_by_id(&self.pool, RecordTable::Interests, id.into_uuid()).await?;
            if let Some(value) = &value {
                Interest::validate(value)?;
            }
            Ok(value)
        })
    }

    fn find_by_key<'a>(&'a self, topic_key: &'a str) -> MindStoreFuture<'a, Option<Interest>> {
        Box::pin(async move {
            let value = payload_by_key(
                &self.pool,
                RecordTable::Interests,
                MindScope::Global,
                topic_key,
                None,
            )
            .await?;
            if let Some(value) = &value {
                Interest::validate(value)?;
            }
            Ok(value)
        })
    }

    fn put<'a>(
        &'a self,
        interest: &'a Interest,
        expected_version: Option<u64>,
    ) -> MindStoreFuture<'a, Interest> {
        Box::pin(async move {
            interest.validate()?;
            let payload = put_record(
                &self.pool,
                RecordTable::Interests,
                interest_record(interest),
                expected_version,
            )
            .await?;
            decode_and_validate(payload, Interest::validate)
        })
    }

    fn relevant<'a>(
        &'a self,
        query_text: &'a str,
        limit: usize,
    ) -> MindStoreFuture<'a, Vec<Interest>> {
        Box::pin(async move {
            let values: Vec<Interest> = list_payloads(
                &self.pool,
                RecordTable::Interests,
                &[MindScope::Global],
                query_text,
                Some(&["active"]),
                None,
                limit,
            )
            .await?;
            for value in &values {
                value.validate()?;
            }
            Ok(values)
        })
    }
}

impl CuriosityStore for PostgresMindStore {
    fn get(&self, id: CuriosityId) -> MindStoreFuture<'_, Option<CuriosityItem>> {
        Box::pin(async move {
            let value = payload_by_id(&self.pool, RecordTable::Curiosities, id.into_uuid()).await?;
            if let Some(value) = &value {
                CuriosityItem::validate(value)?;
            }
            Ok(value)
        })
    }

    fn find_open_by_key<'a>(
        &'a self,
        scope: MindScope,
        question_key: &'a str,
    ) -> MindStoreFuture<'a, Option<CuriosityItem>> {
        Box::pin(async move {
            let value = payload_by_key(
                &self.pool,
                RecordTable::Curiosities,
                scope,
                question_key,
                Some(&["open", "asked"]),
            )
            .await?;
            if let Some(value) = &value {
                CuriosityItem::validate(value)?;
            }
            Ok(value)
        })
    }

    fn put<'a>(
        &'a self,
        curiosity: &'a CuriosityItem,
        expected_version: Option<u64>,
    ) -> MindStoreFuture<'a, CuriosityItem> {
        Box::pin(async move {
            curiosity.validate()?;
            let payload = put_record(
                &self.pool,
                RecordTable::Curiosities,
                curiosity_record(curiosity),
                expected_version,
            )
            .await?;
            decode_and_validate(payload, CuriosityItem::validate)
        })
    }

    fn list_open<'a>(
        &'a self,
        scopes: &'a [MindScope],
        now: DateTime<Utc>,
        limit: usize,
    ) -> MindStoreFuture<'a, Vec<CuriosityItem>> {
        Box::pin(async move {
            let values: Vec<CuriosityItem> = list_payloads(
                &self.pool,
                RecordTable::Curiosities,
                scopes,
                "",
                Some(&["open", "asked"]),
                Some(now),
                limit,
            )
            .await?;
            for value in &values {
                value.validate()?;
            }
            Ok(values)
        })
    }
}

impl OpenQuestionStore for PostgresMindStore {
    fn get(&self, id: OpenQuestionId) -> MindStoreFuture<'_, Option<OpenQuestion>> {
        Box::pin(async move {
            let value =
                payload_by_id(&self.pool, RecordTable::OpenQuestions, id.into_uuid()).await?;
            if let Some(value) = &value {
                OpenQuestion::validate(value)?;
            }
            Ok(value)
        })
    }

    fn find_open_by_key<'a>(
        &'a self,
        scope: MindScope,
        question_key: &'a str,
    ) -> MindStoreFuture<'a, Option<OpenQuestion>> {
        Box::pin(async move {
            let value = payload_by_key(
                &self.pool,
                RecordTable::OpenQuestions,
                scope,
                question_key,
                Some(&["open"]),
            )
            .await?;
            if let Some(value) = &value {
                OpenQuestion::validate(value)?;
            }
            Ok(value)
        })
    }

    fn put<'a>(
        &'a self,
        question: &'a OpenQuestion,
        expected_version: Option<u64>,
    ) -> MindStoreFuture<'a, OpenQuestion> {
        Box::pin(async move {
            question.validate()?;
            let payload = put_record(
                &self.pool,
                RecordTable::OpenQuestions,
                open_question_record(question),
                expected_version,
            )
            .await?;
            decode_and_validate(payload, OpenQuestion::validate)
        })
    }

    fn list_open<'a>(
        &'a self,
        scopes: &'a [MindScope],
        limit: usize,
    ) -> MindStoreFuture<'a, Vec<OpenQuestion>> {
        Box::pin(async move {
            let values: Vec<OpenQuestion> = list_payloads(
                &self.pool,
                RecordTable::OpenQuestions,
                scopes,
                "",
                Some(&["open"]),
                None,
                limit,
            )
            .await?;
            for value in &values {
                value.validate()?;
            }
            Ok(values)
        })
    }
}

impl AgendaStore for PostgresMindStore {
    fn get(&self, id: AgendaItemId) -> MindStoreFuture<'_, Option<AgendaItem>> {
        Box::pin(async move {
            let value = payload_by_id(&self.pool, RecordTable::Agenda, id.into_uuid()).await?;
            if let Some(value) = &value {
                AgendaItem::validate(value)?;
            }
            Ok(value)
        })
    }

    fn find_active_by_key<'a>(
        &'a self,
        scope: MindScope,
        subject_key: &'a str,
    ) -> MindStoreFuture<'a, Option<AgendaItem>> {
        Box::pin(async move {
            let value = payload_by_key(
                &self.pool,
                RecordTable::Agenda,
                scope,
                subject_key,
                Some(&["active", "deferred"]),
            )
            .await?;
            if let Some(value) = &value {
                AgendaItem::validate(value)?;
            }
            Ok(value)
        })
    }

    fn put<'a>(
        &'a self,
        item: &'a AgendaItem,
        expected_version: Option<u64>,
    ) -> MindStoreFuture<'a, AgendaItem> {
        Box::pin(async move {
            item.validate()?;
            let payload = put_record(
                &self.pool,
                RecordTable::Agenda,
                agenda_record(item),
                expected_version,
            )
            .await?;
            decode_and_validate(payload, AgendaItem::validate)
        })
    }

    fn list_active<'a>(
        &'a self,
        scopes: &'a [MindScope],
        now: DateTime<Utc>,
        limit: usize,
    ) -> MindStoreFuture<'a, Vec<AgendaItem>> {
        Box::pin(async move {
            let limit = validate_limit(limit)?;
            if limit == 0 || scopes.is_empty() {
                return Ok(Vec::new());
            }
            // For agenda rows `expires_at` carries cooldown_until, so an item
            // becomes eligible after that timestamp rather than before it.
            let rows = query(
                r#"
                SELECT payload
                FROM yunxi_agenda_items
                WHERE scope_key = ANY($1)
                  AND status = 'active'
                  AND (expires_at IS NULL OR expires_at <= $2)
                ORDER BY primary_score DESC, secondary_score DESC, updated_at DESC, id
                LIMIT $3
                "#,
            )
            .bind(scope_keys(scopes))
            .bind(now)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(MindStoreError::storage)?;
            let values: Vec<AgendaItem> =
                rows.iter().map(decode_row).collect::<Result<Vec<_>, _>>()?;
            for value in &values {
                value.validate()?;
            }
            Ok(values)
        })
    }
}

impl EpisodeStore for PostgresMindStore {
    fn put<'a>(&'a self, episode: &'a Episode) -> MindStoreFuture<'a, Episode> {
        Box::pin(async move {
            episode.validate()?;
            // The read, idempotence check, and insert must share the same
            // metadata row lock. Otherwise cleanup/erasure can delete a row
            // after the preflight read and the stale writer can resurrect it.
            let mut transaction = self.pool.begin().await.map_err(MindStoreError::storage)?;
            lock_meta(&mut transaction).await?;
            if let Some(existing) = payload_by_id_tx::<Episode>(
                &mut transaction,
                RecordTable::Episodes,
                episode.id().into_uuid(),
            )
            .await?
            {
                existing.validate()?;
                if existing == *episode {
                    transaction
                        .commit()
                        .await
                        .map_err(MindStoreError::storage)?;
                    return Ok(existing);
                }
                return Err(MindStoreError::VersionConflict {
                    kind: "episode",
                    id: episode.id().to_string(),
                    expected: 0,
                    actual: existing.version(),
                });
            }
            let payload = put_record_tx(
                &mut transaction,
                RecordTable::Episodes,
                episode_record(episode),
                None,
            )
            .await?;
            bump_meta(&mut transaction).await?;
            transaction
                .commit()
                .await
                .map_err(MindStoreError::storage)?;
            decode_and_validate(payload, Episode::validate)
        })
    }

    fn list_recent<'a>(
        &'a self,
        scopes: &'a [MindScope],
        since: DateTime<Utc>,
        limit: usize,
    ) -> MindStoreFuture<'a, Vec<Episode>> {
        Box::pin(async move {
            let limit = validate_limit(limit)?;
            if limit == 0 || scopes.is_empty() {
                return Ok(Vec::new());
            }
            let rows = query(
                r#"
                SELECT payload
                FROM yunxi_episodes
                WHERE scope_key = ANY($1) AND occurred_at >= $2
                ORDER BY occurred_at DESC, primary_score DESC, id
                LIMIT $3
                "#,
            )
            .bind(scope_keys(scopes))
            .bind(since)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(MindStoreError::storage)?;
            let values = rows.iter().map(decode_row).collect::<Result<Vec<_>, _>>()?;
            for value in &values {
                Episode::validate(value)?;
            }
            Ok(values)
        })
    }
}

impl MindConsolidationStore for PostgresMindStore {
    fn apply<'a>(
        &'a self,
        plan: &'a ConsolidationPlan,
    ) -> MindStoreFuture<'a, ConsolidationResult> {
        Box::pin(async move {
            plan.validate(yunxi_core::mind::storage_validation_config())?;
            let mut transaction = self.pool.begin().await.map_err(MindStoreError::storage)?;
            let actual_version = lock_meta(&mut transaction).await?;
            if actual_version != plan.base_mind_version {
                return Err(MindStoreError::VersionConflict {
                    kind: "mind",
                    id: "global".to_owned(),
                    expected: plan.base_mind_version,
                    actual: actual_version,
                });
            }
            let mut applied_updates = 0usize;
            for upsert in &plan.beliefs {
                put_record_tx(
                    &mut transaction,
                    RecordTable::Beliefs,
                    belief_record(&upsert.value),
                    upsert.expected_version,
                )
                .await?;
                applied_updates += 1;
            }
            for upsert in &plan.preferences {
                put_record_tx(
                    &mut transaction,
                    RecordTable::Preferences,
                    preference_record(&upsert.value),
                    upsert.expected_version,
                )
                .await?;
                applied_updates += 1;
            }
            for upsert in &plan.interests {
                put_record_tx(
                    &mut transaction,
                    RecordTable::Interests,
                    interest_record(&upsert.value),
                    upsert.expected_version,
                )
                .await?;
                applied_updates += 1;
            }
            for upsert in &plan.open_questions {
                put_record_tx(
                    &mut transaction,
                    RecordTable::OpenQuestions,
                    open_question_record(&upsert.value),
                    upsert.expected_version,
                )
                .await?;
                applied_updates += 1;
            }
            for upsert in &plan.agenda {
                put_record_tx(
                    &mut transaction,
                    RecordTable::Agenda,
                    agenda_record(&upsert.value),
                    upsert.expected_version,
                )
                .await?;
                applied_updates += 1;
            }
            for episode in &plan.episodes {
                put_record_tx(
                    &mut transaction,
                    RecordTable::Episodes,
                    episode_record(episode),
                    None,
                )
                .await?;
                applied_updates += 1;
            }
            let new_mind_version = bump_meta(&mut transaction).await?;
            transaction
                .commit()
                .await
                .map_err(MindStoreError::storage)?;
            Ok(ConsolidationResult {
                applied_updates,
                new_mind_version,
            })
        })
    }

    fn current_version(&self) -> MindStoreFuture<'_, u64> {
        Box::pin(async move {
            let row = query("SELECT version FROM yunxi_mind_meta WHERE singleton = TRUE")
                .fetch_one(&self.pool)
                .await
                .map_err(MindStoreError::storage)?;
            let version: i64 = row.try_get("version").map_err(MindStoreError::storage)?;
            u64::try_from(version).map_err(|_| MindStoreError::InvalidRequest {
                reason: "stored mind version is negative",
            })
        })
    }
}

impl MindDataErasure for PostgresMindStore {
    fn erase_person(&self, person_id: yunxi_core::PersonId) -> MindDataErasureFuture<'_> {
        Box::pin(async move {
            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(MindDataErasureError::storage)?;
            lock_meta(&mut transaction)
                .await
                .map_err(mind_erasure_store_error)?;
            let person_id = person_id.into_uuid();
            for table in [
                RecordTable::Beliefs,
                RecordTable::Curiosities,
                RecordTable::OpenQuestions,
                RecordTable::Agenda,
                RecordTable::Episodes,
            ] {
                let statement = format!(
                    "DELETE FROM {} WHERE person_id = $1 OR $1 = ANY(participant_ids)",
                    table.name()
                );
                query(&statement)
                    .bind(person_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(MindDataErasureError::storage)?;
            }
            bump_meta(&mut transaction)
                .await
                .map_err(mind_erasure_store_error)?;
            transaction
                .commit()
                .await
                .map_err(MindDataErasureError::storage)?;
            Ok(())
        })
    }

    fn erase_conversation(
        &self,
        conversation_id: yunxi_core::ConversationId,
    ) -> MindDataErasureFuture<'_> {
        Box::pin(async move {
            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(MindDataErasureError::storage)?;
            lock_meta(&mut transaction)
                .await
                .map_err(mind_erasure_store_error)?;
            let conversation_id = conversation_id.into_uuid();
            for table in [
                RecordTable::Beliefs,
                RecordTable::Curiosities,
                RecordTable::OpenQuestions,
                RecordTable::Agenda,
                RecordTable::Episodes,
            ] {
                let statement = format!("DELETE FROM {} WHERE conversation_id = $1", table.name());
                query(&statement)
                    .bind(conversation_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(MindDataErasureError::storage)?;
            }
            bump_meta(&mut transaction)
                .await
                .map_err(mind_erasure_store_error)?;
            transaction
                .commit()
                .await
                .map_err(MindDataErasureError::storage)?;
            Ok(())
        })
    }
}

fn mind_erasure_store_error(error: MindStoreError) -> MindDataErasureError {
    MindDataErasureError::storage(error)
}

#[cfg(test)]
mod tests {
    use super::{
        LEGACY_SELF_IDENTITY_DESCRIPTION, PostgresMindStore, RecordTable, bump_meta,
        ensure_seeds_exist, episode_record, lock_meta, migrate_self_identity, put_record_tx,
    };
    use chrono::{Duration, Utc};
    use sqlx_core::query::query;
    use sqlx_core::row::Row;
    use sqlx_postgres::PgPoolOptions;
    use uuid::Uuid;
    use yunxi_core::{
        AgendaItem, AgendaItemId, AgendaSource, AgendaStore, AgendaSubject, Belief, BeliefId,
        BeliefSource, BeliefStore, ConsolidationPlan, ConversationId, CuriosityId, CuriosityItem,
        CuriosityStore, Episode, EpisodeId, EpisodeStore, EventId, InMemoryMindStore, Interest,
        InterestId, InterestStore, MindConsolidationStore, MindDataErasure, MindScope, MindSource,
        MindStoreError, MindUpsert, OpenQuestion, OpenQuestionId, OpenQuestionStore, PersonId,
        SelfModelStore, TraceContext, normalized_key,
    };

    /// 复现"两份进程同时启动、另一份刚写完同一条"的时序：**查的时候看不见，写的时候必冲突**。
    ///
    /// 真库上这是 `(scope_key, dedupe_key)` 唯一约束 → `put` 回查后落成 `VersionConflict`；
    /// 用 `InMemoryMindStore` 复现不了（它按 id 存，同命题不同 id 不会冲突），所以这里
    /// 用一个壳把那一刻钉死，免得这条分支只能靠线上偶发。
    struct RacedSeedStore;

    impl BeliefStore for RacedSeedStore {
        fn get(&self, _id: BeliefId) -> yunxi_core::MindStoreFuture<'_, Option<Belief>> {
            Box::pin(async { Ok(None::<Belief>) })
        }

        fn find_by_key<'a>(
            &'a self,
            _scope: MindScope,
            _proposition_key: &'a str,
        ) -> yunxi_core::MindStoreFuture<'a, Option<Belief>> {
            Box::pin(async { Ok(None::<Belief>) })
        }

        fn put<'a>(
            &'a self,
            belief: &'a Belief,
            _expected_version: Option<u64>,
        ) -> yunxi_core::MindStoreFuture<'a, Belief> {
            let conflict = MindStoreError::VersionConflict {
                kind: "belief",
                id: belief.id().to_string(),
                expected: 0,
                actual: 1,
            };
            Box::pin(async move { Err(conflict) })
        }

        fn relevant<'a>(
            &'a self,
            _scopes: &'a [MindScope],
            _query: &'a str,
            _now: chrono::DateTime<Utc>,
            _limit: usize,
        ) -> yunxi_core::MindStoreFuture<'a, Vec<Belief>> {
            Box::pin(async { Ok(Vec::<Belief>::new()) })
        }
    }

    /// **种子看法：缺了才补、重启不重复、不覆盖学来的同命题看法。**
    ///
    /// 用 `InMemoryMindStore` 而不是 `PostgresMindStore` 跑：这三条契约与介质无关，
    /// 放这儿才能在本地（没有 `DATABASE_URL`）也真的被执行到，而不是只靠 CI 的
    /// Postgres 用例。
    #[tokio::test]
    async fn seeds_are_written_once_and_never_displace_a_learned_belief() {
        let seeds = yunxi_core::seeded_beliefs(Utc::now());
        assert!(!seeds.is_empty(), "种子清单不能是空的");

        // (1) 首次播种写满；同一个 store 上再跑一遍，一条都不该写。
        let store = InMemoryMindStore::new();
        let first = ensure_seeds_exist(&store, seeds.clone())
            .await
            .expect("first seeding");
        assert_eq!(
            first,
            (seeds.len(), seeds.len()),
            "首次播种应当每条都写进去"
        );
        let second = ensure_seeds_exist(&store, seeds.clone())
            .await
            .expect("restart seeding");
        assert_eq!(second, (0, seeds.len()), "重启不该重复播种");

        // (2) 已经有一条**学来的**同命题看法：种子让位，不能把它改口成 Seed。
        let store = InMemoryMindStore::new();
        let occupied = seeds[0].proposition().to_owned();
        let learned = Belief::new(
            BeliefId::new(),
            MindScope::Global,
            occupied.clone(),
            0.93,
            0.81,
            BeliefSource::Reflection,
            Vec::new(),
            None,
            Utc::now(),
        )
        .expect("valid learned belief");
        // 多个 store trait 都在作用域里，方法名会重载，所以写全限定形式。
        BeliefStore::put(&store, &learned, None)
            .await
            .expect("store the learned one");

        let (written, present) = ensure_seeds_exist(&store, seeds.clone())
            .await
            .expect("seeding around an existing belief");
        assert_eq!(written, seeds.len() - 1, "已存在的那条不该被写");
        assert_eq!(present, seeds.len());

        let stored =
            BeliefStore::find_by_key(&store, MindScope::Global, &normalized_key(&occupied))
                .await
                .expect("lookup")
                .expect("still present");
        assert_eq!(stored.id(), learned.id(), "种子不得把学来的那条换掉");
        assert_eq!(
            stored.source(),
            BeliefSource::Reflection,
            "来源也不该被改成 Seed"
        );
        assert!((stored.confidence() - 0.93).abs() < f32::EPSILON);
    }

    /// **并发启动时另一份进程刚写完，算"做完了"，不算失败。**
    #[tokio::test]
    async fn a_concurrent_seed_write_counts_as_done_not_failed() {
        let seeds = yunxi_core::seeded_beliefs(Utc::now());
        let (written, present) = ensure_seeds_exist(&RacedSeedStore, seeds.clone())
            .await
            .expect("并发冲突必须被当成别人做完了，而不是错误");
        assert_eq!(written, 0, "一条都没轮到自己写");
        assert_eq!(present, seeds.len(), "但它们都算已经存在");
    }

    fn belief(
        id: BeliefId,
        scope: MindScope,
        proposition: String,
        now: chrono::DateTime<Utc>,
    ) -> Belief {
        Belief::new(
            id,
            scope,
            proposition,
            0.7,
            0.5,
            BeliefSource::Experience,
            Vec::new(),
            None,
            now,
        )
        .expect("test belief should be valid")
    }

    fn episode(
        id: EpisodeId,
        scope: MindScope,
        summary: String,
        salience: f32,
        emotional_weight: f32,
        unresolved: bool,
        occurred_at: chrono::DateTime<Utc>,
    ) -> Episode {
        Episode::new(
            id,
            scope,
            Vec::new(),
            Vec::new(),
            summary,
            salience,
            emotional_weight,
            unresolved,
            MindSource::Reflection,
            occurred_at,
            occurred_at,
        )
        .expect("test episode should be valid")
    }

    async fn delete_test_rows(pool: &sqlx_postgres::PgPool, ids: &[Uuid]) {
        for table in [
            "yunxi_beliefs",
            "yunxi_preferences",
            "yunxi_interests",
            "yunxi_curiosities",
            "yunxi_open_questions",
            "yunxi_agenda_items",
            "yunxi_episodes",
        ] {
            query(&format!("DELETE FROM {table} WHERE id = ANY($1)"))
                .bind(ids)
                .execute(pool)
                .await
                .expect("test rows should be removable");
        }
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_cleanup_keeps_retired_beliefs_briefly_and_prunes_dangling_refs() {
        // 两条新语义：① 退休（`valid_until` 已过）的信念不吃"活着"的 scope 上限，
        // 按自己的寿命（30 天）清理——保留窗口内行还在，同一个命题再次出现就会原地更新，
        // 而不是以新 UUID 复活；② 信念被删之后，open question 里指着它的条目要一起收掉。
        crate::database_test_support::block_on(async {
            let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect(&database_url)
                .await
                .expect("should connect to PostgreSQL");
            let store = PostgresMindStore::new(pool.clone());
            store
                .initialize_schema()
                .await
                .expect("first migration should succeed");

            let now = Utc::now();
            let scope = MindScope::Global;
            let marker = Uuid::new_v4();
            // 刚退休：保留。
            // 退休 = 写入一条带 `valid_until` 的更新版本（新建记录必须是第 1 版）。
            let recent_seed = belief(
                BeliefId::new(),
                scope,
                format!("recently retired {marker}"),
                now - Duration::days(10),
            );
            BeliefStore::put(&store, &recent_seed, None)
                .await
                .expect("信念应先以第 1 版写入");
            let recently_retired = recent_seed
                .apply_update(
                    0.0,
                    0.0,
                    &[],
                    now - Duration::days(1),
                    Some(now - Duration::days(1)),
                )
                .expect("应当可以退休");
            BeliefStore::put(&store, &recently_retired, Some(1))
                .await
                .expect("退休版本应写入");
            // 退休很久：清理时删掉。
            let long_seed = belief(
                BeliefId::new(),
                scope,
                format!("long retired {marker}"),
                now - Duration::days(60),
            );
            BeliefStore::put(&store, &long_seed, None)
                .await
                .expect("信念应先以第 1 版写入");
            let long_retired = long_seed
                .apply_update(
                    0.0,
                    0.0,
                    &[],
                    now - Duration::days(41),
                    Some(now - Duration::days(40)),
                )
                .expect("应当可以退休");
            BeliefStore::put(&store, &long_retired, Some(1))
                .await
                .expect("久退休的版本应写入");
            // 一条悬空引用：指向一个不存在的信念 id。
            let dangling = BeliefId::new();
            let question = OpenQuestion::new(
                OpenQuestionId::new(),
                scope,
                format!("这条问题引用了一个不存在的看法 {marker}"),
                vec![recently_retired.id(), dangling],
                0.5,
                now,
            )
            .expect("问题应当有效");
            OpenQuestionStore::put(&store, &question, None)
                .await
                .expect("问题应写入");

            let removed = store.cleanup(now).await.expect("清理应当成功");
            assert!(removed > 0, "这一轮应当有东西被清掉");

            let surviving = BeliefStore::get(&store, recently_retired.id())
                .await
                .expect("查询应当成功");
            assert!(surviving.is_some(), "保留窗口内的退休信念不该被删");
            let gone = BeliefStore::get(&store, long_retired.id())
                .await
                .expect("查询应当成功");
            assert!(gone.is_none(), "超过保留窗口的退休信念应当被删");

            let stored = OpenQuestionStore::get(&store, question.id())
                .await
                .expect("查询应当成功")
                .expect("问题应当还在");
            assert_eq!(
                stored.related_beliefs(),
                &[recently_retired.id()],
                "悬空引用必须被收掉，存在的那条要留着"
            );
        });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_update_of_a_missing_record_reports_not_found() {
        // 按 id 更新一条不存在的记录时，以前回查冲突行会落空，于是报
        // `VersionConflict { expected: N, actual: 0 }`——调用方以为自己版本过期，
        // 实际是那条记录没了。分类错了会让上层的重试/放弃逻辑跟着走错分支。
        crate::database_test_support::block_on(async {
            let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect(&database_url)
                .await
                .expect("should connect to PostgreSQL");
            let store = PostgresMindStore::new(pool.clone());
            store
                .initialize_schema()
                .await
                .expect("first migration should succeed");

            let now = Utc::now();
            // `expected_version = Some(1)` 要求待写记录是**第 2 版**（存储层要求
            // 恰好 expected + 1），所以先把它推到 2 版再去写一条库里没有的 id。
            let missing = belief(
                BeliefId::new(),
                MindScope::Global,
                format!("never persisted {}", Uuid::new_v4()),
                now,
            )
            .apply_update(0.0, 0.0, &[], now + chrono::Duration::seconds(1), None)
            .expect("second version should be valid");
            assert_eq!(missing.version(), 2, "夹具应当是第 2 版");
            let outcome = BeliefStore::put(&store, &missing, Some(1)).await;
            assert!(
                matches!(
                    outcome,
                    Err(MindStoreError::NotFound { kind: "belief", .. })
                ),
                "缺失记录必须报 NotFound，而不是版本冲突: {outcome:?}"
            );
        });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_mind_store_contracts_are_durable_bounded_and_atomic() {
        crate::database_test_support::block_on(async {
            let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect(&database_url)
                .await
                .expect("should connect to PostgreSQL");
            let store = PostgresMindStore::new(pool.clone());
            store
                .initialize_schema()
                .await
                .expect("first migration should succeed");
            store
                .initialize_schema()
                .await
                .expect("migration should be idempotent");
            store
                .ensure_self_model()
                .await
                .expect("self model seed should be restart-safe");

            let marker = Uuid::new_v4();
            let now = Utc::now();
            let person_id = PersonId::new();
            let conversation_id = ConversationId::new();
            let mut cleanup_ids = Vec::new();

            let mut global_beliefs = Vec::new();
            for index in 0..3 {
                let value = belief(
                    BeliefId::new(),
                    MindScope::Global,
                    format!("mind postgres test {marker} belief {index}"),
                    now,
                );
                cleanup_ids.push(value.id().into_uuid());
                BeliefStore::put(&store, &value, None)
                    .await
                    .expect("belief should persist");
                global_beliefs.push(value);
            }

            let restarted = PostgresMindStore::new(pool.clone());
            assert_eq!(
                BeliefStore::get(&restarted, global_beliefs[0].id())
                    .await
                    .expect("restart read should succeed"),
                Some(global_beliefs[0].clone())
            );
            let bounded = BeliefStore::relevant(
                &restarted,
                &[MindScope::Global],
                &marker.to_string(),
                now,
                2,
            )
            .await
            .expect("bounded retrieval should succeed");
            assert_eq!(bounded.len(), 2);
            let no_opinion = BeliefStore::relevant(
                &restarted,
                &[MindScope::Global],
                &format!("absent-topic-{}", Uuid::new_v4()),
                now,
                2,
            )
            .await
            .expect("irrelevant retrieval should succeed");
            assert!(
                no_opinion.is_empty(),
                "a nonempty query without topic overlap must represent NoOpinion"
            );

            let duplicate = belief(
                BeliefId::new(),
                MindScope::Global,
                global_beliefs[0].proposition().to_owned(),
                now,
            );
            cleanup_ids.push(duplicate.id().into_uuid());
            assert!(matches!(
                BeliefStore::put(&store, &duplicate, None).await,
                Err(MindStoreError::VersionConflict { .. })
            ));

            let first_atomic = belief(
                BeliefId::new(),
                MindScope::Global,
                format!("mind atomic {marker}"),
                now,
            );
            let second_atomic = belief(
                BeliefId::new(),
                MindScope::Global,
                format!("mind atomic {marker}"),
                now,
            );
            cleanup_ids.extend([
                first_atomic.id().into_uuid(),
                second_atomic.id().into_uuid(),
            ]);
            let atomic_base = MindConsolidationStore::current_version(&store)
                .await
                .expect("mind version should load");
            let atomic_plan = ConsolidationPlan {
                base_mind_version: atomic_base,
                beliefs: vec![
                    MindUpsert {
                        value: first_atomic.clone(),
                        expected_version: None,
                    },
                    MindUpsert {
                        value: second_atomic,
                        expected_version: None,
                    },
                ],
                preferences: Vec::new(),
                interests: Vec::new(),
                open_questions: Vec::new(),
                agenda: Vec::new(),
                episodes: Vec::new(),
                reason_tags: Vec::new(),
                created_at: now,
                trace: TraceContext::root(EventId::new()),
            };
            assert!(matches!(
                MindConsolidationStore::apply(&store, &atomic_plan).await,
                Err(MindStoreError::VersionConflict { .. })
            ));
            assert!(
                BeliefStore::get(&store, first_atomic.id())
                    .await
                    .expect("rolled-back row lookup should succeed")
                    .is_none(),
                "a failed consolidation must roll back earlier writes"
            );

            let interest = Interest::new(
                InterestId::new(),
                format!("mind restart interest {marker}"),
                0.8,
                0.2,
                0.7,
                MindSource::Experience,
                now,
            )
            .expect("test interest should be valid");
            cleanup_ids.push(interest.id().into_uuid());
            let success_base = MindConsolidationStore::current_version(&store)
                .await
                .expect("mind version should load");
            let success_plan = ConsolidationPlan {
                base_mind_version: success_base,
                beliefs: Vec::new(),
                preferences: Vec::new(),
                interests: vec![MindUpsert {
                    value: interest.clone(),
                    expected_version: None,
                }],
                open_questions: Vec::new(),
                agenda: Vec::new(),
                episodes: Vec::new(),
                reason_tags: Vec::new(),
                created_at: now,
                trace: TraceContext::root(EventId::new()),
            };
            let result = MindConsolidationStore::apply(&store, &success_plan)
                .await
                .expect("valid consolidation should commit");
            assert_eq!(result.applied_updates, 1);
            assert!(matches!(
                MindConsolidationStore::apply(&store, &success_plan).await,
                Err(MindStoreError::VersionConflict { kind: "mind", .. })
            ));
            assert_eq!(
                InterestStore::get(&restarted, interest.id())
                    .await
                    .expect("restart interest read should succeed"),
                Some(interest)
            );

            let expired = CuriosityItem::new(
                CuriosityId::new(),
                format!("expired curiosity {marker}"),
                None,
                None,
                0.5,
                now - Duration::hours(2),
                Some(now - Duration::hours(1)),
            )
            .expect("expired test curiosity should be valid");
            cleanup_ids.push(expired.id().into_uuid());
            let expired_agenda = AgendaItem::new(
                AgendaItemId::new(),
                MindScope::Global,
                AgendaSubject::Curiosity(expired.id()),
                0.5,
                0.5,
                0.5,
                AgendaSource::Curiosity,
                now - Duration::hours(2),
            )
            .expect("expired curiosity agenda should be valid");
            cleanup_ids.push(expired_agenda.id().into_uuid());
            CuriosityStore::put(&store, &expired, None)
                .await
                .expect("expired curiosity should persist before cleanup");
            AgendaStore::put(&store, &expired_agenda, None)
                .await
                .expect("expired curiosity agenda should persist before cleanup");
            assert!(store.cleanup(now).await.expect("cleanup should run") >= 2);
            assert!(
                CuriosityStore::get(&store, expired.id())
                    .await
                    .expect("cleaned curiosity lookup should succeed")
                    .is_none()
            );
            assert!(
                AgendaStore::get(&store, expired_agenda.id())
                    .await
                    .expect("cleaned agenda lookup should succeed")
                    .is_none()
            );

            let config = crate::config::get();
            let episode_memory = config.memory();
            let episode_cutoff = now - Duration::days(episode_memory.episode_retention_days());
            let expired_low = episode(
                EpisodeId::new(),
                MindScope::Global,
                format!("expired low episode {marker}"),
                0.1,
                0.1,
                false,
                episode_cutoff - Duration::hours(1),
            );
            let expired_high = episode(
                EpisodeId::new(),
                MindScope::Global,
                format!("expired high episode {marker}"),
                0.9,
                0.1,
                false,
                episode_cutoff - Duration::hours(1),
            );
            let expired_unresolved = episode(
                EpisodeId::new(),
                MindScope::Global,
                format!("expired unresolved episode {marker}"),
                0.1,
                0.1,
                true,
                episode_cutoff - Duration::hours(1),
            );
            let expired_unknown_status = episode(
                EpisodeId::new(),
                MindScope::Global,
                format!("expired unknown-status episode {marker}"),
                0.1,
                0.1,
                false,
                episode_cutoff - Duration::hours(1),
            );
            cleanup_ids.extend([
                expired_low.id().into_uuid(),
                expired_high.id().into_uuid(),
                expired_unresolved.id().into_uuid(),
                expired_unknown_status.id().into_uuid(),
            ]);
            for value in [
                &expired_low,
                &expired_high,
                &expired_unresolved,
                &expired_unknown_status,
            ] {
                EpisodeStore::put(&store, value)
                    .await
                    .expect("episode should persist before cleanup");
            }
            query("UPDATE yunxi_episodes SET status = 'future_state' WHERE id = $1")
                .bind(expired_unknown_status.id().into_uuid())
                .execute(&pool)
                .await
                .expect("unknown episode status should be writable for the fail-closed test");

            let capped_scope_id = ConversationId::new();
            let capped_scope = MindScope::Conversation {
                conversation_id: capped_scope_id,
            };
            let cap = episode_memory.episode_max_per_scope();
            for index in 0..cap.saturating_add(2) {
                let value = episode(
                    EpisodeId::new(),
                    capped_scope,
                    format!("capacity episode {marker} {index}"),
                    0.1,
                    0.1,
                    false,
                    now - Duration::minutes(index as i64),
                );
                cleanup_ids.push(value.id().into_uuid());
                EpisodeStore::put(&store, &value)
                    .await
                    .expect("capacity episode should persist before cleanup");
            }
            let removed = store
                .cleanup(now)
                .await
                .expect("episode cleanup should run");
            assert!(removed >= 1, "the expired low episode should be removed");
            let protected_count_row =
                query("SELECT COUNT(*) AS count FROM yunxi_episodes WHERE id = ANY($1)")
                    .bind(vec![
                        expired_high.id().into_uuid(),
                        expired_unresolved.id().into_uuid(),
                        expired_unknown_status.id().into_uuid(),
                    ])
                    .fetch_one(&pool)
                    .await
                    .expect("protected episode count should be queryable");
            let protected_count: i64 = protected_count_row
                .try_get("count")
                .expect("protected episode count should decode");
            assert_eq!(
                protected_count, 3,
                "high-salience, unresolved, and unknown-status episodes must survive cleanup"
            );
            let expired_low_row =
                query("SELECT COUNT(*) AS count FROM yunxi_episodes WHERE id = $1")
                    .bind(expired_low.id().into_uuid())
                    .fetch_one(&pool)
                    .await
                    .expect("expired episode count should be queryable");
            let expired_low_count: i64 = expired_low_row
                .try_get("count")
                .expect("expired episode count should decode");
            assert_eq!(
                expired_low_count, 0,
                "low-value old episodes should be removed"
            );
            let count_row =
                query("SELECT COUNT(*) AS count FROM yunxi_episodes WHERE scope_key = $1")
                    .bind(format!("conversation:{capped_scope_id}"))
                    .fetch_one(&pool)
                    .await
                    .expect("capped episode count should be queryable");
            let count: i64 = count_row
                .try_get("count")
                .expect("capped episode count should decode");
            assert!(
                count <= cap as i64,
                "low-value episode count should stay within the per-scope cap"
            );

            // The cap is hard for known statuses even when every row is
            // protected. The least valuable protected row (the oldest tie)
            // must be evicted, while an unknown status remains untouched.
            let protected_scope_id = ConversationId::new();
            let protected_scope = MindScope::Conversation {
                conversation_id: protected_scope_id,
            };
            let mut protected_ids = Vec::with_capacity(cap.saturating_add(1));
            for index in 0..cap.saturating_add(1) {
                let value = episode(
                    EpisodeId::new(),
                    protected_scope,
                    format!("protected capacity episode {marker} {index}"),
                    0.1,
                    0.1,
                    true,
                    now - Duration::minutes(index as i64),
                );
                cleanup_ids.push(value.id().into_uuid());
                protected_ids.push(value.id().into_uuid());
                EpisodeStore::put(&store, &value)
                    .await
                    .expect("protected episode should persist before cleanup");
            }
            let unknown_protected = episode(
                EpisodeId::new(),
                protected_scope,
                format!("unknown protected capacity episode {marker}"),
                0.0,
                0.0,
                false,
                now - Duration::days(30),
            );
            cleanup_ids.push(unknown_protected.id().into_uuid());
            EpisodeStore::put(&store, &unknown_protected)
                .await
                .expect("unknown-status episode should persist before cleanup");
            query("UPDATE yunxi_episodes SET status = 'future_state' WHERE id = $1")
                .bind(unknown_protected.id().into_uuid())
                .execute(&pool)
                .await
                .expect("unknown protected episode status should be writable");

            store
                .cleanup(now)
                .await
                .expect("protected episode cap cleanup should run");
            let known_count_row = query(
                "SELECT COUNT(*) AS count FROM yunxi_episodes WHERE scope_key = $1 AND status IN ('resolved', 'unresolved')",
            )
            .bind(format!("conversation:{protected_scope_id}"))
            .fetch_one(&pool)
            .await
            .expect("known protected episode count should be queryable");
            let known_count: i64 = known_count_row
                .try_get("count")
                .expect("known protected episode count should decode");
            assert_eq!(
                known_count, cap as i64,
                "known episode statuses must obey the hard per-scope cap"
            );
            let oldest_protected_count_row =
                query("SELECT COUNT(*) AS count FROM yunxi_episodes WHERE id = $1")
                    .bind(
                        *protected_ids
                            .last()
                            .expect("protected ids should be nonempty"),
                    )
                    .fetch_one(&pool)
                    .await
                    .expect("oldest protected episode count should be queryable");
            let oldest_protected_count: i64 = oldest_protected_count_row
                .try_get("count")
                .expect("oldest protected episode count should decode");
            assert_eq!(
                oldest_protected_count, 0,
                "the lowest-value protected known row should be evicted when necessary"
            );
            let unknown_count_row = query(
                "SELECT COUNT(*) AS count FROM yunxi_episodes WHERE id = $1 AND status = 'future_state'",
            )
            .bind(unknown_protected.id().into_uuid())
            .fetch_one(&pool)
            .await
            .expect("unknown episode count should be queryable");
            let unknown_count: i64 = unknown_count_row
                .try_get("count")
                .expect("unknown episode count should decode");
            assert_eq!(
                unknown_count, 1,
                "unknown episode statuses must be retained fail-closed"
            );

            let person_belief = belief(
                BeliefId::new(),
                MindScope::Person { person_id },
                format!("person-scoped {marker}"),
                now,
            );
            let conversation_belief = belief(
                BeliefId::new(),
                MindScope::Conversation { conversation_id },
                format!("conversation-scoped {marker}"),
                now,
            );
            cleanup_ids.extend([
                person_belief.id().into_uuid(),
                conversation_belief.id().into_uuid(),
            ]);
            BeliefStore::put(&store, &person_belief, None)
                .await
                .expect("person belief should persist");
            BeliefStore::put(&store, &conversation_belief, None)
                .await
                .expect("conversation belief should persist");
            MindDataErasure::erase_person(&store, person_id)
                .await
                .expect("person erasure should succeed");
            assert!(
                BeliefStore::get(&store, person_belief.id())
                    .await
                    .expect("person erasure lookup should succeed")
                    .is_none()
            );
            MindDataErasure::erase_conversation(&store, conversation_id)
                .await
                .expect("conversation erasure should succeed");
            assert!(
                BeliefStore::get(&store, conversation_belief.id())
                    .await
                    .expect("conversation erasure lookup should succeed")
                    .is_none()
            );
            drop(restarted);
            drop(store);
            let restarted_after_erasure = PostgresMindStore::new(pool.clone());
            restarted_after_erasure
                .initialize_schema()
                .await
                .expect("schema initialization after erasure should be restart-safe");
            assert!(
                BeliefStore::get(&restarted_after_erasure, person_belief.id())
                    .await
                    .expect("post-restart person lookup should succeed")
                    .is_none()
            );
            assert!(
                BeliefStore::get(&restarted_after_erasure, conversation_belief.id())
                    .await
                    .expect("post-restart conversation lookup should succeed")
                    .is_none()
            );
            assert!(
                BeliefStore::get(&restarted_after_erasure, global_beliefs[0].id())
                    .await
                    .expect("post-restart global state lookup should succeed")
                    .is_some(),
                "person erasure must survive restart and preserve Yunxi-global state"
            );

            delete_test_rows(&pool, &cleanup_ids).await;
            success_plan
                .validate(yunxi_core::mind::storage_validation_config())
                .expect("successful plan should remain structurally valid");
        });
    }

    /// 旧身份必须被换掉，而且只换身份：她沉淀出来的 traits / values / limitations 一个字
    /// 都不能动，版本 +1。这条迁移跑在生产库那一行 singleton 上，写错了就是把她的性格
    /// 重置回出厂值。
    #[test]
    fn legacy_self_identity_migrates_without_touching_the_rest() {
        let now = Utc::now();
        let legacy = yunxi_core::SelfModel::new(
            yunxi_core::SelfIdentity::new("芸汐", LEGACY_SELF_IDENTITY_DESCRIPTION)
                .expect("legacy identity"),
            yunxi_core::SelfModel::seed_yunxi(now).traits().to_vec(),
            yunxi_core::SelfModel::seed_yunxi(now).values().clone(),
            yunxi_core::SelfModel::seed_yunxi(now)
                .limitations()
                .to_vec(),
            Vec::new(),
            MindSource::Seed,
            now,
            7,
        )
        .expect("legacy self model");

        let migrated = migrate_self_identity(&legacy, now).expect("legacy identity should migrate");
        assert_eq!(migrated.identity().name(), "芸汐");
        assert_eq!(migrated.identity().description(), "我是芸汐。");
        assert_eq!(migrated.version(), 8, "迁移必须推进版本，否则并发写会覆盖");
        assert_eq!(migrated.traits().len(), legacy.traits().len());
        assert_eq!(migrated.values(), legacy.values());
        assert_eq!(migrated.limitations().len(), legacy.limitations().len());
        assert_eq!(migrated.source(), legacy.source());

        // 幂等：已经是新身份的模型不该再被改写。
        assert!(migrate_self_identity(&migrated, now).is_none());
    }

    /// 生产库那行旧身份的一次性迁移：在**真 PostgreSQL** 上走完整路径
    /// （建表 → 写入旧行 → `ensure_self_model` → 校验 + 再跑一次幂等）。
    ///
    /// 为什么单测不够：`legacy_self_identity_migrates_without_touching_the_rest` 只盖住
    /// 纯逻辑，而这条迁移上线时会真的改写生产库里那一行 singleton——"读出来能过校验、
    /// 写回去版本对得上、并发再跑一次不炸"这三步只有真库能验。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_self_model_identity_migration_is_one_shot() {
        crate::database_test_support::block_on(async {
            let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
            let pool = PgPoolOptions::new()
                .max_connections(2)
                .connect(&database_url)
                .await
                .expect("should connect to PostgreSQL");
            let store = PostgresMindStore::new(pool.clone());
            store
                .initialize_schema()
                .await
                .expect("mind schema should initialize");

            // 从"这一行还不存在"开始，保证 `put(None)` 走的确实是首次插入那条路。
            query("DELETE FROM yunxi_self_model")
                .execute(&pool)
                .await
                .expect("clear singleton");
            let now = Utc::now();
            let seeded = yunxi_core::SelfModel::seed_yunxi(now);
            let legacy = yunxi_core::SelfModel::new(
                yunxi_core::SelfIdentity::new("芸汐", LEGACY_SELF_IDENTITY_DESCRIPTION)
                    .expect("legacy identity"),
                seeded.traits().to_vec(),
                seeded.values().clone(),
                seeded.limitations().to_vec(),
                seeded.long_term_goals().to_vec(),
                MindSource::Seed,
                now,
                1,
            )
            .expect("legacy self model");
            SelfModelStore::put(&store, &legacy, None)
                .await
                .expect("legacy row should insert");

            store
                .ensure_self_model()
                .await
                .expect("migration should succeed");

            let migrated = SelfModelStore::get(&store)
                .await
                .expect("read back")
                .expect("self model should exist");
            assert_eq!(migrated.identity().description(), "我是芸汐。");
            assert_eq!(migrated.version(), 2, "迁移必须推进版本");
            assert_eq!(migrated.traits().len(), legacy.traits().len());
            assert_eq!(migrated.values(), legacy.values());
            assert_eq!(migrated.limitations().len(), legacy.limitations().len());

            // 幂等：再跑一次不该再写一版（并发启动时另一份进程也会跑到这里）。
            store
                .ensure_self_model()
                .await
                .expect("second run should be a no-op");
            let again = SelfModelStore::get(&store)
                .await
                .expect("read back")
                .expect("self model should exist");
            assert_eq!(again.version(), 2, "再跑一次不该推进版本");

            query("DELETE FROM yunxi_self_model")
                .execute(&pool)
                .await
                .expect("cleanup singleton");
        });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_episode_put_compares_under_meta_lock_after_delete_replace() {
        crate::database_test_support::block_on(async {
            let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect(&database_url)
                .await
                .expect("should connect to PostgreSQL");
            let store = PostgresMindStore::new(pool.clone());
            store
                .initialize_schema()
                .await
                .expect("episode schema should initialize");

            let marker = Uuid::new_v4();
            let person_id = PersonId::new();
            let scope = MindScope::Person { person_id };
            let now = Utc::now();
            let id = EpisodeId::new();
            let original = episode(
                id,
                scope,
                format!("episode before erase {marker}"),
                0.4,
                0.1,
                false,
                now,
            );
            let replacement = episode(
                id,
                scope,
                format!("episode after erase {marker}"),
                0.8,
                0.3,
                true,
                now,
            );
            EpisodeStore::put(&store, &original)
                .await
                .expect("original episode should persist");

            // Hold the same row lock used by erasure, remove the old row, and
            // install a changed same-ID version before releasing the lock.
            // The writer below must not observe the pre-delete payload.
            let mut erasure = pool
                .begin()
                .await
                .expect("should begin erasure transaction");
            lock_meta(&mut erasure)
                .await
                .expect("erasure should acquire the mind metadata lock");
            query("DELETE FROM yunxi_episodes WHERE id = $1")
                .bind(id.into_uuid())
                .execute(&mut *erasure)
                .await
                .expect("erasure should remove the old episode");
            put_record_tx(
                &mut erasure,
                RecordTable::Episodes,
                episode_record(&replacement),
                None,
            )
            .await
            .expect("replacement episode should be staged in the same transaction");
            bump_meta(&mut erasure)
                .await
                .expect("replacement should advance the mind version");

            let writer_store = store.clone();
            let writer_episode = original.clone();
            let writer = kovi::tokio::spawn(async move {
                EpisodeStore::put(&writer_store, &writer_episode).await
            });
            kovi::tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(
                !writer.is_finished(),
                "episode put must wait for the metadata lock before comparing payloads"
            );

            erasure
                .commit()
                .await
                .expect("delete-and-replace transaction should commit");
            let result = writer
                .await
                .expect("episode writer task should join")
                .expect_err("stale pre-delete payload must not be accepted as idempotent");
            assert!(
                matches!(
                    result,
                    MindStoreError::VersionConflict {
                        kind: "episode",
                        actual: 1,
                        ..
                    }
                ),
                "writer should compare against the post-delete replacement: {result:?}"
            );
            assert_eq!(
                EpisodeStore::list_recent(&store, &[scope], now, 4)
                    .await
                    .expect("replacement episode should remain readable"),
                vec![replacement]
            );

            query("DELETE FROM yunxi_episodes WHERE id = $1")
                .bind(id.into_uuid())
                .execute(&pool)
                .await
                .expect("test episode should be removable");
        });
    }
}
