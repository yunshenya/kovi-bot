use super::owner_lock::{self, DurableOwner};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgPool, Postgres};
use std::collections::HashSet;
use std::str::FromStr;
use uuid::Uuid;
use yunxi_core::{
    AffectState, ConversationId, ConversationKind, ConversationMember, ConversationMemberStore,
    ConversationMemberStoreError, ConversationMemberStoreFuture, ExternalConversation,
    ExternalIdentity, Goal, GoalKind, GoalState, IdentityStore, IdentityStoreError,
    IdentityStoreFuture, Memory, MemoryDraft, MemoryId, MemoryKind, MemoryScope, MemoryScopeKind,
    MessageId, OpenLoop, OpenLoopKind, OpenLoopStatus, Owner, PersonId, PlatformId, RelationState,
};

#[derive(Debug, Clone)]
pub(crate) struct PostgresIdentityStore {
    pool: PgPool,
}

const PORTABLE_PERSON_EXPORT_VERSION: u16 = 1;
const MAX_PORTABLE_EXTERNAL_IDENTITIES: usize = 256;
const MAX_PORTABLE_MEMORIES: usize = 512;
const MAX_PORTABLE_OPEN_LOOPS: usize = 512;
const MAX_PORTABLE_GOALS: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct PortableExternalIdentity {
    pub(crate) platform: String,
    pub(crate) external_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct PortablePersonExport {
    pub(crate) version: u16,
    pub(crate) person_id: PersonId,
    #[serde(default)]
    pub(crate) external_identities: Vec<PortableExternalIdentity>,
    #[serde(default)]
    pub(crate) memories: Vec<Memory>,
    #[serde(default)]
    pub(crate) relation: Option<RelationState>,
    #[serde(default)]
    pub(crate) affect: Option<AffectState>,
    #[serde(default)]
    pub(crate) open_loops: Vec<OpenLoop>,
    #[serde(default)]
    pub(crate) goals: Vec<Goal>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ExternalConversationRoute {
    platform: String,
    external_id: String,
}

impl ExternalConversationRoute {
    fn from_external(external: &ExternalConversation) -> Self {
        Self {
            platform: external.platform().as_str().to_owned(),
            external_id: external.external_id().to_owned(),
        }
    }

    fn advisory_lock_key(&self) -> String {
        format!(
            "yunxi-route:conversation:{}:{}",
            self.platform, self.external_id
        )
    }
}

async fn lock_conversation_route(
    transaction: &mut Transaction<'_, Postgres>,
    route: &ExternalConversationRoute,
) -> Result<(), sqlx_core::error::Error> {
    query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(route.advisory_lock_key())
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

impl PostgresIdentityStore {
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Remove only one external identity mapping. Canonical Person data is
    /// deliberately retained so unlinking a platform does not erase memory or
    /// relations; full deletion uses `delete_person_domain_data` instead.
    pub(crate) async fn unlink_external_identity(
        &self,
        external: &ExternalIdentity,
    ) -> Result<bool, IdentityStoreError> {
        // Keep identity unlink ordered with every Core/legacy memory writer.
        // The mapping is re-read after the Person owner lock so a concurrent
        // delete/re-link cannot make us purge a different user's projection.
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(IdentityStoreError::storage)?;
        owner_lock::lock_memory_maintenance(&mut transaction)
            .await
            .map_err(IdentityStoreError::storage)?;

        let mapped_person = query_scalar::<Postgres, Uuid>(
            "SELECT person_id FROM yunxi_external_identities
             WHERE platform = $1 AND external_id = $2",
        )
        .bind(external.platform().as_str())
        .bind(external.external_id())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?;
        if let Some(person_id) = mapped_person {
            if !owner_lock::lock_and_owner_exists(&mut transaction, DurableOwner::Person(person_id))
                .await
                .map_err(IdentityStoreError::storage)?
            {
                return Err(IdentityStoreError::storage(std::io::Error::other(
                    "external identity points to a missing canonical person",
                )));
            }
            let locked_person = query_scalar::<Postgres, Uuid>(
                "SELECT person_id FROM yunxi_external_identities
                 WHERE platform = $1 AND external_id = $2
                 FOR UPDATE",
            )
            .bind(external.platform().as_str())
            .bind(external.external_id())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
            if locked_person != Some(person_id) {
                return Err(IdentityStoreError::storage(std::io::Error::other(
                    "external identity changed while unlink was acquiring its owner lock",
                )));
            }
        }

        // 解绑 QQ 号时曾在这里清掉 legacy `kovi_bot_memories` 里属于这个人的行，
        // 为的是"号被回收后别人拿不到上一个人的原文"。**那批表已经在 §4-F 里
        // `DROP` 了**，所以这段清理连同 `purge_qq_private_legacy_rows` /
        // `purge_direct_legacy_rows` 一起删除——再留着它们只会在解绑时报 42P01。
        //
        // 注意：Core 侧的数据面不受影响。解绑走的是 Core 的域删除
        // （`delete_person_domain_data`，带跨进程记忆锁），而"号被回收"这个场景在
        // Core 里由 `yunxi_external_identities` 的删除 + owner 锁保证。
        let unlinked = query(
            "DELETE FROM yunxi_external_identities
             WHERE platform = $1 AND external_id = $2",
        )
        .bind(external.platform().as_str())
        .bind(external.external_id())
        .execute(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        .rows_affected()
            != 0;
        transaction
            .commit()
            .await
            .map_err(IdentityStoreError::storage)?;

        Ok(unlinked)
    }

    pub(crate) async fn export_person(
        &self,
        person_id: PersonId,
    ) -> Result<PortablePersonExport, IdentityStoreError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(IdentityStoreError::storage)?;
        query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        let person_exists = query_scalar::<Postgres, bool>(
            "SELECT EXISTS (SELECT 1 FROM yunxi_persons WHERE id = $1)",
        )
        .bind(person_id.into_uuid())
        .fetch_one(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?;
        if !person_exists {
            return Err(portable_error("cannot export a missing Yunxi person"));
        }

        let identities = query(
            "SELECT platform, external_id FROM yunxi_external_identities
             WHERE person_id = $1 ORDER BY platform, external_id LIMIT $2",
        )
        .bind(person_id.into_uuid())
        .bind(portable_probe_limit(MAX_PORTABLE_EXTERNAL_IDENTITIES))
        .fetch_all(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        .into_iter()
        .map(|row| {
            Ok(PortableExternalIdentity {
                platform: row
                    .try_get("platform")
                    .map_err(IdentityStoreError::storage)?,
                external_id: row
                    .try_get("external_id")
                    .map_err(IdentityStoreError::storage)?,
            })
        })
        .collect::<Result<Vec<_>, IdentityStoreError>>()?;
        ensure_portable_bound(
            "external identities",
            identities.len(),
            MAX_PORTABLE_EXTERNAL_IDENTITIES,
        )?;
        let rows = query(
            "SELECT id, scope_kind, scope_id, kind, content, importance, tags,
                    occurred_at, created_at
             FROM yunxi_memories WHERE scope_kind = 'person' AND scope_id = $1
             ORDER BY occurred_at, id LIMIT $2",
        )
        .bind(person_id.into_uuid())
        .bind(portable_probe_limit(MAX_PORTABLE_MEMORIES))
        .fetch_all(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?;
        let memories = rows
            .into_iter()
            .map(|row| row_to_portable_memory(&row))
            .collect::<Result<Vec<_>, IdentityStoreError>>()?;
        ensure_portable_bound("memories", memories.len(), MAX_PORTABLE_MEMORIES)?;
        if memories
            .iter()
            .any(|memory| memory.scope() != MemoryScope::Person(person_id))
        {
            return Err(portable_error(
                "stored portable memory scope does not match exported person",
            ));
        }
        let relation = query(
            "SELECT familiarity, affinity, trust, comfort, tension
             FROM yunxi_relations WHERE person_id = $1",
        )
        .bind(person_id.into_uuid())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        .map(|row| row_to_portable_relation(&row, person_id))
        .transpose()?;
        let affect = query(
            "SELECT valence, arousal, social_energy, curiosity
             FROM yunxi_affect_states WHERE person_id = $1",
        )
        .bind(person_id.into_uuid())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        .map(|row| row_to_portable_affect(&row))
        .transpose()?;
        let open_loops = query(
            "SELECT * FROM yunxi_open_loops
             WHERE owner_kind = 'person' AND owner_id = $1
             ORDER BY created_at, id LIMIT $2",
        )
        .bind(person_id.into_uuid())
        .bind(portable_probe_limit(MAX_PORTABLE_OPEN_LOOPS))
        .fetch_all(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        .into_iter()
        .map(|row| row_to_portable_open_loop(&row))
        .collect::<Result<Vec<_>, IdentityStoreError>>()?;
        ensure_portable_bound("open loops", open_loops.len(), MAX_PORTABLE_OPEN_LOOPS)?;
        if open_loops
            .iter()
            .any(|item| item.owner() != Owner::Person(person_id))
        {
            return Err(portable_error(
                "stored open-loop owner does not match exported person",
            ));
        }
        let goals = query(
            "SELECT * FROM yunxi_goals
             WHERE owner_kind = 'person' AND owner_id = $1
             ORDER BY created_at, id LIMIT $2",
        )
        .bind(person_id.into_uuid())
        .bind(portable_probe_limit(MAX_PORTABLE_GOALS))
        .fetch_all(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        .into_iter()
        .map(|row| row_to_portable_goal(&row))
        .collect::<Result<Vec<_>, IdentityStoreError>>()?;
        ensure_portable_bound("goals", goals.len(), MAX_PORTABLE_GOALS)?;
        if goals
            .iter()
            .any(|goal| goal.owner() != Owner::Person(person_id))
        {
            return Err(portable_error(
                "stored goal owner does not match exported person",
            ));
        }
        transaction
            .commit()
            .await
            .map_err(IdentityStoreError::storage)?;
        Ok(PortablePersonExport {
            version: PORTABLE_PERSON_EXPORT_VERSION,
            person_id,
            external_identities: identities,
            memories,
            relation,
            affect,
            open_loops,
            goals,
        })
    }

    pub(crate) async fn import_person(
        &self,
        export: &PortablePersonExport,
    ) -> Result<PersonId, IdentityStoreError> {
        validate_portable_export(export)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(IdentityStoreError::storage)?;
        owner_lock::lock_memory_maintenance(&mut transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        owner_lock::lock_owner(
            &mut transaction,
            DurableOwner::Person(export.person_id.into_uuid()),
        )
        .await
        .map_err(IdentityStoreError::storage)?;
        query("INSERT INTO yunxi_persons (id) VALUES ($1) ON CONFLICT (id) DO NOTHING")
            .bind(export.person_id.into_uuid())
            .execute(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        let locked_person =
            query_scalar::<Postgres, Uuid>("SELECT id FROM yunxi_persons WHERE id = $1 FOR UPDATE")
                .bind(export.person_id.into_uuid())
                .fetch_optional(&mut *transaction)
                .await
                .map_err(IdentityStoreError::storage)?;
        if locked_person != Some(export.person_id.into_uuid()) {
            return Err(portable_error(
                "portable person disappeared while import was starting",
            ));
        }
        for external in &export.external_identities {
            let platform = PlatformId::new(external.platform.clone())
                .map_err(|error| IdentityStoreError::storage(std::io::Error::other(error)))?;
            let identity = ExternalIdentity::new(platform, external.external_id.clone())
                .map_err(|error| IdentityStoreError::storage(std::io::Error::other(error)))?;
            let mapped_person = query_scalar::<Postgres, Uuid>(
                "INSERT INTO yunxi_external_identities AS stored
                    (platform, external_id, person_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (platform, external_id) DO UPDATE
                    SET person_id = stored.person_id
                 RETURNING person_id",
            )
            .bind(identity.platform().as_str())
            .bind(identity.external_id())
            .bind(export.person_id.into_uuid())
            .fetch_one(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
            if mapped_person != export.person_id.into_uuid() {
                return Err(portable_error(format!(
                    "external identity {}/{} already belongs to another person",
                    identity.platform(),
                    identity.external_id()
                )));
            }
        }
        for memory in &export.memories {
            let stored = query(
                "INSERT INTO yunxi_memories AS current_memory
                    (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at, created_at)
                 VALUES ($1, 'person', $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (id) DO UPDATE SET id = current_memory.id
                 RETURNING *, (xmax = 0) AS portable_was_inserted",
            )
            .bind(memory.id().into_uuid())
            .bind(export.person_id.into_uuid())
            .bind(memory.kind().as_str())
            .bind(memory.content())
            .bind(i16::from(memory.importance()))
            .bind(serde_json::to_value(memory.tags()).map_err(IdentityStoreError::storage)?)
            .bind(memory.occurred_at())
            .bind(memory.created_at())
            .fetch_one(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
            let was_inserted = stored
                .try_get::<bool, _>("portable_was_inserted")
                .map_err(IdentityStoreError::storage)?;
            if !was_inserted && row_to_portable_memory(&stored)? != *memory {
                return Err(portable_error(format!(
                    "memory ID {} conflicts with an existing memory",
                    memory.id()
                )));
            }
        }
        for item in &export.open_loops {
            let stored = query(
                "INSERT INTO yunxi_open_loops AS current_item
                    (id, owner_kind, owner_id, kind, summary, source_message_id, due_at,
                     expires_at, salience, status, dedupe_key, created_at, updated_at,
                     resolved_at, triggered_at, version)
                 VALUES ($1, 'person', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                         $13, $14, $15)
                 ON CONFLICT (id) DO UPDATE SET id = current_item.id
                 RETURNING *, (xmax = 0) AS portable_was_inserted",
            )
            .bind(item.id().into_uuid())
            .bind(export.person_id.into_uuid())
            .bind(item.kind().as_str())
            .bind(item.summary())
            .bind(item.source_message_id().map(MessageId::into_uuid))
            .bind(item.due_at())
            .bind(item.expires_at())
            .bind(i16::from(item.salience()))
            .bind(item.status().as_str())
            .bind(item.dedupe_key())
            .bind(item.created_at())
            .bind(item.updated_at())
            .bind(item.resolved_at())
            .bind(item.triggered_at())
            .bind(i64::try_from(item.version()).map_err(|_| {
                portable_error("portable open-loop version exceeds PostgreSQL BIGINT")
            })?)
            .fetch_one(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
            let was_inserted = stored
                .try_get::<bool, _>("portable_was_inserted")
                .map_err(IdentityStoreError::storage)?;
            if !was_inserted && row_to_portable_open_loop(&stored)? != *item {
                return Err(portable_error(format!(
                    "open-loop ID {} conflicts with an existing item",
                    item.id()
                )));
            }
        }
        for goal in &export.goals {
            let stored = query(
                "INSERT INTO yunxi_goals AS current_goal
                    (id, owner_kind, owner_id, kind, title, details, state, due_at,
                     created_at, updated_at, completed_at)
                 VALUES ($1, 'person', $2, $3, $4, $5, $6, $7, $8, $9, $10)
                 ON CONFLICT (id) DO UPDATE SET id = current_goal.id
                 RETURNING *, (xmax = 0) AS portable_was_inserted",
            )
            .bind(goal.id().into_uuid())
            .bind(export.person_id.into_uuid())
            .bind(portable_goal_kind_name(goal.kind()))
            .bind(goal.title())
            .bind(goal.details())
            .bind(portable_goal_state_name(goal.state()))
            .bind(goal.due_at())
            .bind(goal.created_at())
            .bind(goal.updated_at())
            .bind(goal.completed_at())
            .fetch_one(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
            let was_inserted = stored
                .try_get::<bool, _>("portable_was_inserted")
                .map_err(IdentityStoreError::storage)?;
            if !was_inserted && row_to_portable_goal(&stored)? != *goal {
                return Err(portable_error(format!(
                    "goal ID {} conflicts with an existing goal",
                    goal.id()
                )));
            }
        }
        if let Some(relation) = export.relation {
            query(
                "INSERT INTO yunxi_relations
                    (person_id, familiarity, affinity, trust, comfort, tension)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (person_id) DO UPDATE SET
                    familiarity = EXCLUDED.familiarity, affinity = EXCLUDED.affinity,
                    trust = EXCLUDED.trust, comfort = EXCLUDED.comfort,
                    tension = EXCLUDED.tension, updated_at = NOW()",
            )
            .bind(export.person_id.into_uuid())
            .bind(f64::from(relation.familiarity))
            .bind(f64::from(relation.affinity))
            .bind(f64::from(relation.trust))
            .bind(f64::from(relation.comfort))
            .bind(f64::from(relation.tension))
            .execute(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        }
        if let Some(affect) = export.affect {
            query(
                "INSERT INTO yunxi_affect_states
                    (person_id, valence, arousal, social_energy, curiosity)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (person_id) DO UPDATE SET
                    valence = EXCLUDED.valence, arousal = EXCLUDED.arousal,
                    social_energy = EXCLUDED.social_energy, curiosity = EXCLUDED.curiosity,
                    updated_at = NOW()",
            )
            .bind(export.person_id.into_uuid())
            .bind(f64::from(affect.valence))
            .bind(f64::from(affect.arousal))
            .bind(f64::from(affect.social_energy))
            .bind(f64::from(affect.curiosity))
            .execute(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        }
        transaction
            .commit()
            .await
            .map_err(IdentityStoreError::storage)?;
        Ok(export.person_id)
    }

    /// Resolve the only safe QQ ReachOut route while serializing against
    /// person-domain deletion. Unlike the general ingress resolver, this
    /// rechecks canonical identity ownership before it may create a direct
    /// conversation.
    pub(crate) async fn qq_external_identities_for_person(
        &self,
        person_id: PersonId,
    ) -> Result<Vec<String>, IdentityStoreError> {
        query_scalar::<Postgres, String>(
            "SELECT external_id FROM yunxi_external_identities WHERE platform = 'qq' AND person_id = $1 ORDER BY external_id LIMIT 32",
        )
        .bind(person_id.into_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(IdentityStoreError::storage)
    }

    /// Resolve a delivery target without guessing when a person has changed
    /// accounts. `LIMIT 2` distinguishes zero, exactly one, and ambiguous
    /// mappings while keeping the query bounded.
    /// Return whether a QQ message id was durably emitted by Yunxi in this
    /// conversation. Unlike the Redis recall window, this survives process and
    /// cache restarts and can therefore classify a late quote reliably.
    /// Prune message id mappings older than the given retention. These rows are
    /// only needed to cross-reference recently sent/received OneBot message IDs
    /// back to Core identifiers (recall, quoting, dedupe). Without a retention
    /// the table grows by one row per message forever on a long-running deploy;
    /// a rolling window keeps it bounded while never dropping a mapping that is
    /// still within the recall horizon.
    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        for statement in [
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_persons (
                id UUID PRIMARY KEY,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_external_identities (
                platform TEXT COLLATE "C" NOT NULL
                    CHECK (platform ~ '^[a-z][a-z0-9_-]{0,63}$'),
                external_id TEXT COLLATE "C" NOT NULL
                    CHECK (octet_length(external_id) BETWEEN 1 AND 512),
                person_id UUID NOT NULL
                    REFERENCES yunxi_persons(id) ON DELETE CASCADE,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (platform, external_id)
            )
            "#,
            r#"
            CREATE INDEX IF NOT EXISTS yunxi_external_identities_person_idx
                ON yunxi_external_identities (person_id)
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_conversations (
                id UUID PRIMARY KEY,
                kind TEXT NOT NULL CHECK (kind IN ('direct', 'group', 'system')),
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_external_conversations (
                platform TEXT COLLATE "C" NOT NULL
                    CHECK (platform ~ '^[a-z][a-z0-9_-]{0,63}$'),
                external_id TEXT COLLATE "C" NOT NULL
                    CHECK (octet_length(external_id) BETWEEN 1 AND 512),
                conversation_id UUID NOT NULL
                    REFERENCES yunxi_conversations(id) ON DELETE CASCADE,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (platform, external_id)
            )
            "#,
            r#"
            CREATE INDEX IF NOT EXISTS yunxi_external_conversations_conversation_idx
                ON yunxi_external_conversations (conversation_id)
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_message_mappings (
                message_id UUID PRIMARY KEY,
                conversation_id UUID NOT NULL
                    REFERENCES yunxi_conversations(id) ON DELETE CASCADE,
                platform TEXT COLLATE "C" NOT NULL
                    CHECK (platform ~ '^[a-z][a-z0-9_-]{0,63}$'),
                external_message_id BIGINT NOT NULL CHECK (external_message_id > 0),
                direction TEXT NOT NULL CHECK (direction IN ('inbound', 'outbound')),
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_conversation_members (
                conversation_id UUID NOT NULL
                    REFERENCES yunxi_conversations(id) ON DELETE CASCADE,
                person_id UUID NOT NULL
                    REFERENCES yunxi_persons(id) ON DELETE CASCADE,
                role TEXT CHECK (role IS NULL OR (octet_length(role) BETWEEN 1 AND 256
                    AND char_length(role) BETWEEN 1 AND 128 AND btrim(role) <> '')),
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (conversation_id, person_id)
            )
            "#,
            r#"
            CREATE INDEX IF NOT EXISTS yunxi_message_mappings_conversation_idx
                ON yunxi_message_mappings (conversation_id, platform, external_message_id)
            "#,
            // 保留期清理是 `DELETE ... WHERE created_at < $1`，而这个表每条进出消息都
            // 一行：没有这个索引就是每次维护全表扫 + 锁住所有待删行，清理代价随表总量
            // 涨而不是随过期条数涨。
            r#"
            CREATE INDEX IF NOT EXISTS yunxi_message_mappings_created_idx
                ON yunxi_message_mappings (created_at)
            "#,
            r#"
            CREATE INDEX IF NOT EXISTS yunxi_conversation_members_person_idx
                ON yunxi_conversation_members (person_id, conversation_id)
            "#,
        ] {
            query(statement).execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        self.validate_schema().await?;
        Ok(())
    }

    async fn validate_schema(&self) -> anyhow::Result<()> {
        for (table, column, udt_name) in [
            ("yunxi_persons", "id", "uuid"),
            ("yunxi_persons", "created_at", "timestamptz"),
            ("yunxi_external_identities", "platform", "text"),
            ("yunxi_external_identities", "external_id", "text"),
            ("yunxi_external_identities", "person_id", "uuid"),
            ("yunxi_external_identities", "created_at", "timestamptz"),
            ("yunxi_conversations", "id", "uuid"),
            ("yunxi_conversations", "kind", "text"),
            ("yunxi_conversations", "created_at", "timestamptz"),
            ("yunxi_external_conversations", "platform", "text"),
            ("yunxi_external_conversations", "external_id", "text"),
            ("yunxi_external_conversations", "conversation_id", "uuid"),
            ("yunxi_external_conversations", "created_at", "timestamptz"),
            ("yunxi_message_mappings", "message_id", "uuid"),
            ("yunxi_message_mappings", "conversation_id", "uuid"),
            ("yunxi_message_mappings", "platform", "text"),
            ("yunxi_message_mappings", "external_message_id", "int8"),
            ("yunxi_message_mappings", "direction", "text"),
            ("yunxi_message_mappings", "created_at", "timestamptz"),
        ] {
            let stored = query(
                r#"
                SELECT udt_name, is_nullable
                FROM information_schema.columns
                WHERE table_schema = current_schema()
                  AND table_name = $1
                  AND column_name = $2
                "#,
            )
            .bind(table)
            .bind(column)
            .fetch_optional(&self.pool)
            .await?;
            let Some(stored) = stored else {
                anyhow::bail!("Yunxi identity schema is missing column {table}.{column}");
            };
            let stored_type = stored.try_get::<String, _>("udt_name")?;
            let nullable = stored.try_get::<String, _>("is_nullable")?;
            if stored_type != udt_name || nullable != "NO" {
                anyhow::bail!(
                    "Yunxi identity schema column {table}.{column} has type {stored_type} and nullability {nullable}, expected {udt_name} NOT NULL"
                );
            }
        }

        for (table, expected_definition) in [
            ("yunxi_persons", "PRIMARY KEY (id)"),
            (
                "yunxi_external_identities",
                "PRIMARY KEY (platform, external_id)",
            ),
            ("yunxi_conversations", "PRIMARY KEY (id)"),
            (
                "yunxi_external_conversations",
                "PRIMARY KEY (platform, external_id)",
            ),
        ] {
            let primary_key_definition = query_scalar::<Postgres, Option<String>>(
                r#"
                SELECT pg_get_constraintdef(constraint_row.oid)
                FROM pg_constraint AS constraint_row
                JOIN pg_class AS table_row
                  ON table_row.oid = constraint_row.conrelid
                JOIN pg_namespace AS namespace_row
                  ON namespace_row.oid = table_row.relnamespace
                WHERE namespace_row.nspname = current_schema()
                  AND table_row.relname = $1
                  AND constraint_row.contype = 'p'
                "#,
            )
            .bind(table)
            .fetch_one(&self.pool)
            .await?;
            if primary_key_definition.as_deref() != Some(expected_definition) {
                anyhow::bail!(
                    "Yunxi identity schema table {table} has primary key {:?}, expected {expected_definition}",
                    primary_key_definition
                );
            }
        }

        for (table, column) in [
            ("yunxi_external_identities", "platform"),
            ("yunxi_external_identities", "external_id"),
            ("yunxi_external_conversations", "platform"),
            ("yunxi_external_conversations", "external_id"),
        ] {
            let collation = query_scalar::<Postgres, String>(
                r#"
                SELECT collation_name
                FROM information_schema.columns
                WHERE table_schema = current_schema()
                  AND table_name = $1
                  AND column_name = $2
                "#,
            )
            .bind(table)
            .bind(column)
            .fetch_optional(&self.pool)
            .await?;
            if collation.as_deref() != Some("C") {
                anyhow::bail!(
                    "Yunxi identity schema column {table}.{column} uses collation {:?}, expected C",
                    collation
                );
            }
        }

        for (table, parent_table, column) in [
            ("yunxi_external_identities", "yunxi_persons", "person_id"),
            (
                "yunxi_external_conversations",
                "yunxi_conversations",
                "conversation_id",
            ),
        ] {
            let foreign_key = query_scalar::<Postgres, bool>(
                r#"
                SELECT EXISTS (
                    SELECT 1
                    FROM pg_constraint AS constraint_row
                    JOIN pg_class AS child_table
                      ON child_table.oid = constraint_row.conrelid
                    JOIN pg_namespace AS child_namespace
                      ON child_namespace.oid = child_table.relnamespace
                    JOIN pg_class AS parent_table
                      ON parent_table.oid = constraint_row.confrelid
                    JOIN pg_namespace AS parent_namespace
                      ON parent_namespace.oid = parent_table.relnamespace
                    JOIN pg_attribute AS child_column
                      ON child_column.attrelid = constraint_row.conrelid
                     AND child_column.attname = $3
                     AND child_column.attnum = constraint_row.conkey[1]
                    JOIN pg_attribute AS parent_column
                      ON parent_column.attrelid = constraint_row.confrelid
                     AND parent_column.attname = 'id'
                     AND parent_column.attnum = constraint_row.confkey[1]
                    WHERE child_namespace.nspname = current_schema()
                      AND parent_namespace.nspname = current_schema()
                      AND child_table.relname = $1
                      AND parent_table.relname = $2
                      AND constraint_row.contype = 'f'
                      AND constraint_row.confdeltype = 'c'
                      AND constraint_row.convalidated
                      AND array_length(constraint_row.conkey, 1) = 1
                      AND array_length(constraint_row.confkey, 1) = 1
                )
                "#,
            )
            .bind(table)
            .bind(parent_table)
            .bind(column)
            .fetch_optional(&self.pool)
            .await?;
            if foreign_key != Some(true) {
                anyhow::bail!(
                    "Yunxi identity schema is missing ON DELETE CASCADE foreign key {table}.{column} -> {parent_table}.id"
                );
            }
        }

        for (table, required_fragments) in [
            (
                "yunxi_external_identities",
                vec!["platform", "[a-z][a-z0-9_-]", "{0,63}"],
            ),
            (
                "yunxi_external_identities",
                vec!["external_id", "octet_length", "1", "512"],
            ),
            (
                "yunxi_conversations",
                vec!["kind", "direct", "group", "system"],
            ),
            (
                "yunxi_external_conversations",
                vec!["platform", "[a-z][a-z0-9_-]", "{0,63}"],
            ),
            (
                "yunxi_external_conversations",
                vec!["external_id", "octet_length", "1", "512"],
            ),
        ] {
            let definitions = query_scalar::<Postgres, String>(
                r#"
                SELECT pg_get_constraintdef(constraint_row.oid)
                FROM pg_constraint AS constraint_row
                JOIN pg_class AS table_row
                  ON table_row.oid = constraint_row.conrelid
                JOIN pg_namespace AS namespace_row
                  ON namespace_row.oid = table_row.relnamespace
                WHERE namespace_row.nspname = current_schema()
                  AND table_row.relname = $1
                  AND constraint_row.contype = 'c'
                  AND constraint_row.convalidated
                "#,
            )
            .bind(table)
            .fetch_all(&self.pool)
            .await?;
            let valid = definitions.iter().any(|definition| {
                let definition = definition.to_ascii_lowercase();
                required_fragments
                    .iter()
                    .all(|fragment| definition.contains(fragment))
            });
            if !valid {
                anyhow::bail!(
                    "Yunxi identity schema table {table} is missing a validated CHECK constraint containing {required_fragments:?}"
                );
            }
        }

        for (table, index, column) in [
            (
                "yunxi_external_identities",
                "yunxi_external_identities_person_idx",
                "person_id",
            ),
            (
                "yunxi_external_conversations",
                "yunxi_external_conversations_conversation_idx",
                "conversation_id",
            ),
        ] {
            let exists = query_scalar::<Postgres, bool>(
                r#"
                SELECT EXISTS (
                    SELECT 1
                    FROM pg_index AS index_row
                    JOIN pg_class AS table_row
                      ON table_row.oid = index_row.indrelid
                    JOIN pg_namespace AS namespace_row
                      ON namespace_row.oid = table_row.relnamespace
                    JOIN pg_class AS index_table
                      ON index_table.oid = index_row.indexrelid
                    JOIN pg_attribute AS column_row
                      ON column_row.attrelid = index_row.indrelid
                     AND column_row.attname = $3
                    WHERE namespace_row.nspname = current_schema()
                      AND table_row.relname = $1
                      AND index_table.relname = $2
                      AND index_row.indnatts = 1
                      AND index_row.indnkeyatts = 1
                      AND column_row.attnum = ANY(index_row.indkey)
                      AND index_row.indpred IS NULL
                      AND index_row.indexprs IS NULL
                      AND index_row.indisvalid
                      AND index_row.indisready
                      AND NOT index_row.indisunique
                )
                "#,
            )
            .bind(table)
            .bind(index)
            .bind(column)
            .fetch_one(&self.pool)
            .await?;
            if !exists {
                anyhow::bail!("Yunxi identity schema is missing index {index}");
            }
        }
        Ok(())
    }

    async fn resolve_conversation_in_transaction(
        transaction: &mut Transaction<'_, Postgres>,
        external: &ExternalConversation,
    ) -> Result<ConversationId, IdentityStoreError> {
        let route = ExternalConversationRoute::from_external(external);
        lock_conversation_route(transaction, &route)
            .await
            .map_err(IdentityStoreError::storage)?;
        if let Some(conversation_id) = query_scalar::<Postgres, Uuid>(
            "SELECT conversation_id FROM yunxi_external_conversations
             WHERE platform = $1 AND external_id = $2",
        )
        .bind(external.platform().as_str())
        .bind(external.external_id())
        .fetch_optional(&mut **transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        {
            if !owner_lock::lock_and_owner_exists(
                transaction,
                DurableOwner::Conversation(conversation_id),
            )
            .await
            .map_err(IdentityStoreError::storage)?
            {
                return Err(IdentityStoreError::storage(std::io::Error::other(
                    "canonical conversation disappeared during route resolution",
                )));
            }
            let stored_kind = query_scalar::<Postgres, String>(
                "SELECT kind FROM yunxi_conversations WHERE id = $1",
            )
            .bind(conversation_id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
            ensure_kind(external.kind(), parse_stored_kind(&stored_kind)?)?;
            return Ok(ConversationId::from_uuid(conversation_id));
        }

        let candidate = ConversationId::new();
        query("INSERT INTO yunxi_conversations (id, kind) VALUES ($1, $2)")
            .bind(candidate.into_uuid())
            .bind(external.kind().as_str())
            .execute(&mut **transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        let winner = query_scalar::<Postgres, Uuid>(
            r#"
            INSERT INTO yunxi_external_conversations AS current_mapping
                (platform, external_id, conversation_id)
            VALUES ($1, $2, $3)
            ON CONFLICT (platform, external_id) DO UPDATE
            SET conversation_id = current_mapping.conversation_id
            RETURNING current_mapping.conversation_id
            "#,
        )
        .bind(external.platform().as_str())
        .bind(external.external_id())
        .bind(candidate.into_uuid())
        .fetch_one(&mut **transaction)
        .await
        .map_err(IdentityStoreError::storage)?;
        if winner != candidate.into_uuid() {
            query("DELETE FROM yunxi_conversations WHERE id = $1")
                .bind(candidate.into_uuid())
                .execute(&mut **transaction)
                .await
                .map_err(IdentityStoreError::storage)?;
        }
        if !owner_lock::lock_and_owner_exists(transaction, DurableOwner::Conversation(winner))
            .await
            .map_err(IdentityStoreError::storage)?
        {
            return Err(IdentityStoreError::storage(std::io::Error::other(
                "canonical conversation disappeared while its route was being created",
            )));
        }
        let stored_kind =
            query_scalar::<Postgres, String>("SELECT kind FROM yunxi_conversations WHERE id = $1")
                .bind(winner)
                .fetch_one(&mut **transaction)
                .await
                .map_err(IdentityStoreError::storage)?;
        ensure_kind(external.kind(), parse_stored_kind(&stored_kind)?)?;
        Ok(ConversationId::from_uuid(winner))
    }

    pub(crate) async fn resolve_identity(
        &self,
        external: &ExternalIdentity,
    ) -> Result<PersonId, IdentityStoreError> {
        let candidate = PersonId::new();
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(IdentityStoreError::storage)?;
        // Identity resolution can create the subject key used by legacy
        // memory projections.  Serialize it with memory maintenance first,
        // then use the canonical Person lock, matching unlink/erasure order.
        owner_lock::lock_memory_maintenance(&mut transaction)
            .await
            .map_err(IdentityStoreError::storage)?;

        // Do not hold a mapping row lock while acquiring the owner lock.  The
        // deletion path follows this same read -> owner lock -> FOR UPDATE
        // sequence, so unlink and resolve cannot deadlock each other.
        if let Some(existing) = query_scalar::<Postgres, Uuid>(
            "SELECT person_id FROM yunxi_external_identities
             WHERE platform = $1 AND external_id = $2",
        )
        .bind(external.platform().as_str())
        .bind(external.external_id())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?
        {
            if !owner_lock::lock_and_owner_exists(&mut transaction, DurableOwner::Person(existing))
                .await
                .map_err(IdentityStoreError::storage)?
            {
                return Err(IdentityStoreError::storage(std::io::Error::other(
                    "external identity points to a missing canonical person",
                )));
            }
            let locked_person = query_scalar::<Postgres, Uuid>(
                "SELECT person_id FROM yunxi_external_identities
                 WHERE platform = $1 AND external_id = $2
                 FOR UPDATE",
            )
            .bind(external.platform().as_str())
            .bind(external.external_id())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
            if locked_person != Some(existing) {
                return Err(IdentityStoreError::storage(std::io::Error::other(
                    "external identity changed while resolution was acquiring its owner lock",
                )));
            }
            transaction
                .commit()
                .await
                .map_err(IdentityStoreError::storage)?;
            return Ok(PersonId::from_uuid(existing));
        }

        query("INSERT INTO yunxi_persons (id) VALUES ($1)")
            .bind(candidate.into_uuid())
            .execute(&mut *transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        let winner = query_scalar::<Postgres, Uuid>(
            r#"
            INSERT INTO yunxi_external_identities AS current_mapping
                (platform, external_id, person_id)
            VALUES ($1, $2, $3)
            ON CONFLICT (platform, external_id) DO UPDATE
            SET person_id = current_mapping.person_id
            RETURNING current_mapping.person_id
            "#,
        )
        .bind(external.platform().as_str())
        .bind(external.external_id())
        .bind(candidate.into_uuid())
        .fetch_one(&mut *transaction)
        .await
        .map_err(IdentityStoreError::storage)?;
        if winner != candidate.into_uuid() {
            query("DELETE FROM yunxi_persons WHERE id = $1")
                .bind(candidate.into_uuid())
                .execute(&mut *transaction)
                .await
                .map_err(IdentityStoreError::storage)?;
        }
        if !owner_lock::lock_and_owner_exists(&mut transaction, DurableOwner::Person(winner))
            .await
            .map_err(IdentityStoreError::storage)?
        {
            return Err(IdentityStoreError::storage(std::io::Error::other(
                "resolved external identity points to a missing canonical person",
            )));
        }
        transaction
            .commit()
            .await
            .map_err(IdentityStoreError::storage)?;
        Ok(PersonId::from_uuid(winner))
    }

    pub(crate) async fn resolve_conversation(
        &self,
        external: &ExternalConversation,
    ) -> Result<ConversationId, IdentityStoreError> {
        if external.kind() == ConversationKind::Direct {
            return Err(IdentityStoreError::storage(std::io::Error::other(
                "direct conversation resolution requires a canonical Person owner",
            )));
        }
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(IdentityStoreError::storage)?;
        owner_lock::lock_memory_maintenance(&mut transaction)
            .await
            .map_err(IdentityStoreError::storage)?;
        let conversation_id =
            Self::resolve_conversation_in_transaction(&mut transaction, external).await?;
        transaction
            .commit()
            .await
            .map_err(IdentityStoreError::storage)?;
        Ok(conversation_id)
    }
}

impl IdentityStore for PostgresIdentityStore {
    fn resolve_external_identity<'a>(
        &'a self,
        external: &'a ExternalIdentity,
    ) -> IdentityStoreFuture<'a, PersonId> {
        Box::pin(async move { self.resolve_identity(external).await })
    }

    fn resolve_external_conversation<'a>(
        &'a self,
        external: &'a ExternalConversation,
    ) -> IdentityStoreFuture<'a, ConversationId> {
        Box::pin(async move { self.resolve_conversation(external).await })
    }
}

impl ConversationMemberStore for PostgresIdentityStore {
    fn upsert<'a>(
        &'a self,
        member: &'a ConversationMember,
    ) -> ConversationMemberStoreFuture<'a, ConversationMember> {
        Box::pin(async move {
            member
                .validate()
                .map_err(|error| ConversationMemberStoreError::InvalidRequest {
                    reason: error.to_string(),
                })?;
            let mut transaction = self
                .pool
                .begin()
                .await
                .map_err(ConversationMemberStoreError::storage)?;
            if !owner_lock::lock_and_owner_exists(
                &mut transaction,
                DurableOwner::Person(member.person_id().into_uuid()),
            )
            .await
            .map_err(ConversationMemberStoreError::storage)?
            {
                return Err(ConversationMemberStoreError::InvalidRequest {
                    reason: "canonical person does not exist".to_owned(),
                });
            }
            if !owner_lock::lock_and_owner_exists(
                &mut transaction,
                DurableOwner::Conversation(member.conversation_id().into_uuid()),
            )
            .await
            .map_err(ConversationMemberStoreError::storage)?
            {
                return Err(ConversationMemberStoreError::InvalidRequest {
                    reason: "canonical conversation does not exist".to_owned(),
                });
            }
            query(
                "INSERT INTO yunxi_conversation_members
                    (conversation_id, person_id, role)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (conversation_id, person_id) DO UPDATE SET
                    role = EXCLUDED.role, updated_at = NOW()",
            )
            .bind(member.conversation_id().into_uuid())
            .bind(member.person_id().into_uuid())
            .bind(member.role())
            .execute(&mut *transaction)
            .await
            .map_err(ConversationMemberStoreError::storage)?;
            transaction
                .commit()
                .await
                .map_err(ConversationMemberStoreError::storage)?;
            Ok(member.clone())
        })
    }

    fn get(
        &self,
        conversation_id: ConversationId,
        person_id: PersonId,
    ) -> ConversationMemberStoreFuture<'_, Option<ConversationMember>> {
        Box::pin(async move {
            let row = query(
                "SELECT role FROM yunxi_conversation_members
                 WHERE conversation_id = $1 AND person_id = $2",
            )
            .bind(conversation_id.into_uuid())
            .bind(person_id.into_uuid())
            .fetch_optional(&self.pool)
            .await
            .map_err(ConversationMemberStoreError::storage)?;
            let Some(row) = row else {
                return Ok(None);
            };
            let role = row
                .try_get::<Option<String>, _>("role")
                .map_err(ConversationMemberStoreError::storage)?;
            let member = ConversationMember::new(conversation_id, person_id)
                .with_role(role)
                .map_err(|error| ConversationMemberStoreError::InvalidRequest {
                    reason: error.to_string(),
                })?;
            Ok(Some(member))
        })
    }

    fn list(
        &self,
        conversation_id: ConversationId,
        limit: usize,
    ) -> ConversationMemberStoreFuture<'_, Vec<ConversationMember>> {
        Box::pin(async move {
            let limit = limit.min(256);
            if limit == 0 {
                return Ok(Vec::new());
            }
            let rows = query(
                "SELECT person_id, role FROM yunxi_conversation_members
                 WHERE conversation_id = $1 ORDER BY updated_at DESC, person_id LIMIT $2",
            )
            .bind(conversation_id.into_uuid())
            .bind(i64::try_from(limit).unwrap_or(256))
            .fetch_all(&self.pool)
            .await
            .map_err(ConversationMemberStoreError::storage)?;
            rows.into_iter()
                .map(|row| {
                    let person_id = row
                        .try_get::<Uuid, _>("person_id")
                        .map_err(ConversationMemberStoreError::storage)?;
                    let role = row
                        .try_get::<Option<String>, _>("role")
                        .map_err(ConversationMemberStoreError::storage)?;
                    ConversationMember::new(conversation_id, PersonId::from_uuid(person_id))
                        .with_role(role)
                        .map_err(|error| ConversationMemberStoreError::InvalidRequest {
                            reason: error.to_string(),
                        })
                })
                .collect()
        })
    }

    fn remove(
        &self,
        conversation_id: ConversationId,
        person_id: PersonId,
    ) -> ConversationMemberStoreFuture<'_, bool> {
        Box::pin(async move {
            let result = query(
                "DELETE FROM yunxi_conversation_members
                 WHERE conversation_id = $1 AND person_id = $2",
            )
            .bind(conversation_id.into_uuid())
            .bind(person_id.into_uuid())
            .execute(&self.pool)
            .await
            .map_err(ConversationMemberStoreError::storage)?;
            Ok(result.rows_affected() != 0)
        })
    }
}

fn portable_error(message: impl Into<String>) -> IdentityStoreError {
    IdentityStoreError::storage(std::io::Error::other(message.into()))
}

fn portable_probe_limit(maximum: usize) -> i64 {
    i64::try_from(maximum.saturating_add(1)).unwrap_or(i64::MAX)
}

fn ensure_portable_bound(
    field: &str,
    actual: usize,
    maximum: usize,
) -> Result<(), IdentityStoreError> {
    if actual > maximum {
        return Err(portable_error(format!(
            "portable person has {actual} {field}, above maximum {maximum}"
        )));
    }
    Ok(())
}

fn validate_portable_export(export: &PortablePersonExport) -> Result<(), IdentityStoreError> {
    if export.version != PORTABLE_PERSON_EXPORT_VERSION {
        return Err(portable_error(format!(
            "unsupported Yunxi person export version {}",
            export.version
        )));
    }
    ensure_portable_bound(
        "external identities",
        export.external_identities.len(),
        MAX_PORTABLE_EXTERNAL_IDENTITIES,
    )?;
    ensure_portable_bound("memories", export.memories.len(), MAX_PORTABLE_MEMORIES)?;
    ensure_portable_bound(
        "open loops",
        export.open_loops.len(),
        MAX_PORTABLE_OPEN_LOOPS,
    )?;
    ensure_portable_bound("goals", export.goals.len(), MAX_PORTABLE_GOALS)?;

    let mut external_identities = HashSet::with_capacity(export.external_identities.len());
    for external in &export.external_identities {
        let platform = PlatformId::new(external.platform.clone())
            .map_err(|error| portable_error(format!("invalid portable platform: {error}")))?;
        ExternalIdentity::new(platform, external.external_id.clone())
            .map_err(|error| portable_error(format!("invalid portable identity: {error}")))?;
        if !external_identities.insert((&external.platform, &external.external_id)) {
            return Err(portable_error(
                "portable person contains a duplicate external identity",
            ));
        }
    }

    let mut memory_ids = HashSet::with_capacity(export.memories.len());
    for memory in &export.memories {
        if memory.scope() != MemoryScope::Person(export.person_id) {
            return Err(portable_error(
                "portable memory scope does not match exported person",
            ));
        }
        let draft = MemoryDraft::new(
            memory.scope(),
            memory.kind(),
            memory.content(),
            memory.occurred_at(),
        )
        .and_then(|draft| draft.with_importance(memory.importance()))
        .and_then(|draft| draft.with_tags(memory.tags().iter().cloned()))
        .map_err(|error| portable_error(format!("portable memory is invalid: {error}")))?;
        let validated = Memory::from_draft(memory.id(), &draft, memory.created_at())
            .map_err(|error| portable_error(format!("portable memory is invalid: {error}")))?;
        if validated != *memory {
            return Err(portable_error("portable memory is not in canonical form"));
        }
        if !memory_ids.insert(memory.id()) {
            return Err(portable_error(
                "portable person contains a duplicate memory ID",
            ));
        }
    }

    if let Some(relation) = export.relation {
        if relation.person_id != export.person_id {
            return Err(portable_error(
                "portable relation person does not match export",
            ));
        }
        relation
            .validate()
            .map_err(|error| portable_error(format!("portable relation is invalid: {error}")))?;
    }
    if let Some(affect) = export.affect {
        affect
            .validate()
            .map_err(|error| portable_error(format!("portable affect is invalid: {error}")))?;
    }

    let mut open_loop_ids = HashSet::with_capacity(export.open_loops.len());
    for item in &export.open_loops {
        if item.owner() != Owner::Person(export.person_id) {
            return Err(portable_error(
                "portable open-loop owner does not match exported person",
            ));
        }
        validate_portable_open_loop(item)?;
        if !open_loop_ids.insert(item.id()) {
            return Err(portable_error(
                "portable person contains a duplicate open-loop ID",
            ));
        }
    }

    let mut goal_ids = HashSet::with_capacity(export.goals.len());
    for goal in &export.goals {
        if goal.owner() != Owner::Person(export.person_id) {
            return Err(portable_error(
                "portable goal owner does not match exported person",
            ));
        }
        validate_portable_goal(goal)?;
        if !goal_ids.insert(goal.id()) {
            return Err(portable_error(
                "portable person contains a duplicate goal ID",
            ));
        }
    }
    Ok(())
}

fn row_to_portable_memory(row: &sqlx_postgres::PgRow) -> Result<Memory, IdentityStoreError> {
    let scope_kind = row
        .try_get::<String, _>("scope_kind")
        .map_err(IdentityStoreError::storage)?;
    let scope_id = row
        .try_get::<Option<Uuid>, _>("scope_id")
        .map_err(IdentityStoreError::storage)?;
    // 拼写归 Core（`MemoryScopeKind`）：这里只负责"种类 + id 形状"是否自洽。
    let scope_kind = MemoryScopeKind::from_str(&scope_kind)
        .map_err(|error| portable_error(format!("stored memory scope is invalid: {error}")))?;
    let scope = match (scope_kind, scope_id) {
        (MemoryScopeKind::Person, Some(id)) => MemoryScope::Person(PersonId::from_uuid(id)),
        (MemoryScopeKind::Conversation, Some(id)) => {
            MemoryScope::Conversation(ConversationId::from_uuid(id))
        }
        (MemoryScopeKind::Global, None) => MemoryScope::Global,
        _ => return Err(portable_error("stored memory scope is invalid")),
    };
    let kind = MemoryKind::from_str(
        &row.try_get::<String, _>("kind")
            .map_err(IdentityStoreError::storage)?,
    )
    .map_err(|error| portable_error(format!("stored memory kind is invalid: {error}")))?;
    let tags = serde_json::from_value::<Vec<String>>(
        row.try_get::<serde_json::Value, _>("tags")
            .map_err(IdentityStoreError::storage)?,
    )
    .map_err(|error| portable_error(format!("stored memory tags are invalid: {error}")))?;
    let importance = row
        .try_get::<i16, _>("importance")
        .map_err(IdentityStoreError::storage)?;
    let importance = u8::try_from(importance)
        .map_err(|_| portable_error("stored memory importance is invalid"))?;
    let draft = MemoryDraft::new(
        scope,
        kind,
        row.try_get::<String, _>("content")
            .map_err(IdentityStoreError::storage)?,
        row.try_get::<DateTime<Utc>, _>("occurred_at")
            .map_err(IdentityStoreError::storage)?,
    )
    .and_then(|draft| draft.with_importance(importance))
    .and_then(|draft| draft.with_tags(tags))
    .map_err(|error| portable_error(format!("stored memory is invalid: {error}")))?;
    Memory::from_draft(
        MemoryId::from_uuid(
            row.try_get::<Uuid, _>("id")
                .map_err(IdentityStoreError::storage)?,
        ),
        &draft,
        row.try_get::<DateTime<Utc>, _>("created_at")
            .map_err(IdentityStoreError::storage)?,
    )
    .map_err(|error| portable_error(format!("stored memory is invalid: {error}")))
}

fn row_to_portable_relation(
    row: &sqlx_postgres::PgRow,
    person_id: PersonId,
) -> Result<RelationState, IdentityStoreError> {
    let state = RelationState {
        person_id,
        familiarity: row
            .try_get::<f64, _>("familiarity")
            .map_err(IdentityStoreError::storage)? as f32,
        affinity: row
            .try_get::<f64, _>("affinity")
            .map_err(IdentityStoreError::storage)? as f32,
        trust: row
            .try_get::<f64, _>("trust")
            .map_err(IdentityStoreError::storage)? as f32,
        comfort: row
            .try_get::<f64, _>("comfort")
            .map_err(IdentityStoreError::storage)? as f32,
        tension: row
            .try_get::<f64, _>("tension")
            .map_err(IdentityStoreError::storage)? as f32,
    };
    state
        .validate()
        .map_err(|error| portable_error(format!("stored relation is invalid: {error}")))?;
    Ok(state)
}

fn row_to_portable_affect(row: &sqlx_postgres::PgRow) -> Result<AffectState, IdentityStoreError> {
    let state = AffectState {
        valence: row
            .try_get::<f64, _>("valence")
            .map_err(IdentityStoreError::storage)? as f32,
        arousal: row
            .try_get::<f64, _>("arousal")
            .map_err(IdentityStoreError::storage)? as f32,
        social_energy: row
            .try_get::<f64, _>("social_energy")
            .map_err(IdentityStoreError::storage)? as f32,
        curiosity: row
            .try_get::<f64, _>("curiosity")
            .map_err(IdentityStoreError::storage)? as f32,
    };
    state
        .validate()
        .map_err(|error| portable_error(format!("stored affect is invalid: {error}")))?;
    Ok(state)
}

fn row_to_portable_open_loop(row: &sqlx_postgres::PgRow) -> Result<OpenLoop, IdentityStoreError> {
    let owner_kind = row
        .try_get::<String, _>("owner_kind")
        .map_err(IdentityStoreError::storage)?;
    let owner_id = row
        .try_get::<Option<Uuid>, _>("owner_id")
        .map_err(IdentityStoreError::storage)?;
    let owner = Owner::from_parts(&owner_kind, owner_id)
        .ok_or_else(|| portable_error("stored open-loop owner is invalid"))?;
    let kind = OpenLoopKind::from_str(
        &row.try_get::<String, _>("kind")
            .map_err(IdentityStoreError::storage)?,
    )
    .map_err(|error| portable_error(format!("stored open-loop kind is invalid: {error}")))?;
    let status = OpenLoopStatus::from_str(
        &row.try_get::<String, _>("status")
            .map_err(IdentityStoreError::storage)?,
    )
    .map_err(|error| portable_error(format!("stored open-loop status is invalid: {error}")))?;
    let salience = row
        .try_get::<i16, _>("salience")
        .map_err(IdentityStoreError::storage)?;
    let salience = u8::try_from(salience)
        .map_err(|_| portable_error("stored open-loop salience is invalid"))?;
    let version = row
        .try_get::<i64, _>("version")
        .map_err(IdentityStoreError::storage)?;
    let version = u64::try_from(version)
        .map_err(|_| portable_error("stored open-loop version is invalid"))?;
    let item = OpenLoop::restore(
        row.try_get::<Uuid, _>("id")
            .map_err(IdentityStoreError::storage)?
            .into(),
        owner,
        kind,
        row.try_get::<String, _>("summary")
            .map_err(IdentityStoreError::storage)?,
        row.try_get::<Option<Uuid>, _>("source_message_id")
            .map_err(IdentityStoreError::storage)?
            .map(Into::into),
        row.try_get::<Option<DateTime<Utc>>, _>("due_at")
            .map_err(IdentityStoreError::storage)?,
        row.try_get::<Option<DateTime<Utc>>, _>("expires_at")
            .map_err(IdentityStoreError::storage)?,
        salience,
        status,
        row.try_get::<DateTime<Utc>, _>("created_at")
            .map_err(IdentityStoreError::storage)?,
        row.try_get::<DateTime<Utc>, _>("updated_at")
            .map_err(IdentityStoreError::storage)?,
        row.try_get::<Option<DateTime<Utc>>, _>("resolved_at")
            .map_err(IdentityStoreError::storage)?,
        row.try_get::<Option<DateTime<Utc>>, _>("triggered_at")
            .map_err(IdentityStoreError::storage)?,
        version,
        row.try_get::<Option<String>, _>("dedupe_key")
            .map_err(IdentityStoreError::storage)?,
    )
    .map_err(|error| portable_error(format!("stored open loop is invalid: {error}")))?;
    validate_portable_open_loop(&item)?;
    Ok(item)
}

fn validate_portable_open_loop(item: &OpenLoop) -> Result<(), IdentityStoreError> {
    let restored = OpenLoop::restore(
        item.id(),
        item.owner(),
        item.kind(),
        item.summary(),
        item.source_message_id(),
        item.due_at(),
        item.expires_at(),
        item.salience(),
        item.status(),
        item.created_at(),
        item.updated_at(),
        item.resolved_at(),
        item.triggered_at(),
        item.version(),
        item.dedupe_key().map(str::to_owned),
    )
    .map_err(|error| portable_error(format!("portable open loop is invalid: {error}")))?;
    if restored != *item
        || item.updated_at() < item.created_at()
        || item
            .resolved_at()
            .is_some_and(|at| at < item.created_at() || at > item.updated_at())
        || item
            .triggered_at()
            .is_some_and(|at| at < item.created_at() || at > item.updated_at())
        || item.version() > i64::MAX as u64
    {
        return Err(portable_error(
            "portable open-loop lifecycle state is invalid",
        ));
    }
    Ok(())
}

/// 导出/导入的可携带拼写：**出处是 Core**（`GoalKind::as_str`），这里不再自己列一遍。
fn portable_goal_kind_name(kind: GoalKind) -> &'static str {
    kind.as_str()
}

fn parse_portable_goal_kind(value: &str) -> Result<GoalKind, IdentityStoreError> {
    value
        .parse()
        .map_err(|_| portable_error("stored goal kind is invalid"))
}

fn portable_goal_state_name(state: GoalState) -> &'static str {
    state.as_str()
}

fn parse_portable_goal_state(value: &str) -> Result<GoalState, IdentityStoreError> {
    value
        .parse()
        .map_err(|_| portable_error("stored goal state is invalid"))
}

fn row_to_portable_goal(row: &sqlx_postgres::PgRow) -> Result<Goal, IdentityStoreError> {
    let owner_kind = row
        .try_get::<String, _>("owner_kind")
        .map_err(IdentityStoreError::storage)?;
    let owner_id = row
        .try_get::<Option<Uuid>, _>("owner_id")
        .map_err(IdentityStoreError::storage)?;
    let owner = Owner::from_parts(&owner_kind, owner_id)
        .ok_or_else(|| portable_error("stored goal owner is invalid"))?;
    let kind = parse_portable_goal_kind(
        &row.try_get::<String, _>("kind")
            .map_err(IdentityStoreError::storage)?,
    )?;
    let state = parse_portable_goal_state(
        &row.try_get::<String, _>("state")
            .map_err(IdentityStoreError::storage)?,
    )?;
    let goal = serde_json::from_value::<Goal>(serde_json::json!({
        "id": row.try_get::<Uuid, _>("id").map_err(IdentityStoreError::storage)?,
        "owner": owner,
        "kind": kind,
        "title": row.try_get::<String, _>("title").map_err(IdentityStoreError::storage)?,
        "details": row.try_get::<Option<String>, _>("details").map_err(IdentityStoreError::storage)?,
        "state": state,
        "due_at": row.try_get::<Option<DateTime<Utc>>, _>("due_at").map_err(IdentityStoreError::storage)?,
        "created_at": row.try_get::<DateTime<Utc>, _>("created_at").map_err(IdentityStoreError::storage)?,
        "updated_at": row.try_get::<DateTime<Utc>, _>("updated_at").map_err(IdentityStoreError::storage)?,
        "completed_at": row.try_get::<Option<DateTime<Utc>>, _>("completed_at").map_err(IdentityStoreError::storage)?,
    }))
    .map_err(|error| portable_error(format!("stored goal is invalid: {error}")))?;
    validate_portable_goal(&goal)?;
    Ok(goal)
}

fn validate_portable_goal(goal: &Goal) -> Result<(), IdentityStoreError> {
    goal.validate()
        .map_err(|error| portable_error(format!("portable goal is invalid: {error}")))?;
    if goal.updated_at() < goal.created_at()
        || (goal.state() == GoalState::Completed) != goal.completed_at().is_some()
        || goal
            .completed_at()
            .is_some_and(|at| at < goal.created_at() || at > goal.updated_at())
    {
        return Err(portable_error("portable goal lifecycle state is invalid"));
    }
    Ok(())
}

fn parse_stored_kind(value: &str) -> Result<ConversationKind, IdentityStoreError> {
    ConversationKind::from_str(value).map_err(IdentityStoreError::storage)
}

fn ensure_kind(
    requested: ConversationKind,
    stored: ConversationKind,
) -> Result<(), IdentityStoreError> {
    if requested != stored {
        return Err(IdentityStoreError::ConversationKindMismatch { requested, stored });
    }
    Ok(())
}
