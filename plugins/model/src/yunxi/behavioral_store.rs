//! Persistence for Core [`yunxi_core::BehavioralItem`] rows.
//!
//! New table, `CREATE TABLE IF NOT EXISTS`. QQ columns are nullable host
//! locators so a restart can rebuild the inbound overlay; Core never sees them.

use crate::quiet_commitment::QuietPersistRow;
use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;
use sqlx_postgres::PgRow;
use uuid::Uuid;
use yunxi_core::{BehavioralItem, BehavioralItemId, ConversationId, LiftedReason, PersonId};

#[derive(Debug, Clone)]
pub(crate) struct PostgresBehavioralStore {
    pool: PgPool,
}

impl PostgresBehavioralStore {
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_behavioral_items (
                id UUID PRIMARY KEY,
                kind TEXT NOT NULL,
                scope TEXT NOT NULL,
                person_id UUID,
                conversation_id UUID,
                source TEXT NOT NULL,
                salience DOUBLE PRECISION NOT NULL,
                confidence DOUBLE PRECISION NOT NULL,
                created_at TIMESTAMPTZ NOT NULL,
                expires_at TIMESTAMPTZ,
                lifted_reason TEXT,
                status TEXT NOT NULL,
                item_key TEXT NOT NULL,
                qq_group_id BIGINT,
                qq_user_id BIGINT
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE INDEX IF NOT EXISTS yunxi_behavioral_items_active
               ON yunxi_behavioral_items (status, expires_at)"#,
        )
        .execute(&mut *transaction)
        .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS summary TEXT")
            .execute(&mut *transaction)
            .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS source_line TEXT")
            .execute(&mut *transaction)
            .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS due_at TIMESTAMPTZ")
            .execute(&mut *transaction)
            .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS why_it_matters TEXT")
            .execute(&mut *transaction)
            .await?;
        query(
            "ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS valence DOUBLE PRECISION",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE INDEX IF NOT EXISTS yunxi_behavioral_items_due
               ON yunxi_behavioral_items (status, due_at)"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE INDEX IF NOT EXISTS yunxi_behavioral_items_person_key
               ON yunxi_behavioral_items (person_id, item_key, status)"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE INDEX IF NOT EXISTS yunxi_behavioral_items_feeling
               ON yunxi_behavioral_items (kind, status, person_id)"#,
        )
        .execute(&mut *transaction)
        .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS started_at TIMESTAMPTZ")
            .execute(&mut *transaction)
            .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS ended_at TIMESTAMPTZ")
            .execute(&mut *transaction)
            .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS related_ids TEXT")
            .execute(&mut *transaction)
            .await?;
        query("ALTER TABLE yunxi_behavioral_items ADD COLUMN IF NOT EXISTS participant_ids TEXT")
            .execute(&mut *transaction)
            .await?;
        query(
            r#"CREATE INDEX IF NOT EXISTS yunxi_behavioral_items_episode
               ON yunxi_behavioral_items (kind, status, person_id, created_at DESC)"#,
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub(crate) async fn load_active(&self) -> anyhow::Result<Vec<QuietPersistRow>> {
        let rows = query(
            "SELECT id, kind, scope, person_id, conversation_id, source, salience, confidence,
                    created_at, expires_at, lifted_reason, status, item_key, qq_group_id, qq_user_id,
                    summary, source_line, due_at, why_it_matters, valence,
                    started_at, ended_at, related_ids, participant_ids
             FROM yunxi_behavioral_items
             WHERE status = 'active'
               AND (expires_at IS NULL OR expires_at > NOW())",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            items.push(row_from_pg(&row)?);
        }
        Ok(items)
    }

    pub(crate) async fn replace_active_quiet(
        &self,
        items: &[QuietPersistRow],
    ) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        query("DELETE FROM yunxi_behavioral_items WHERE item_key = 'quiet' AND status = 'active'")
            .execute(&mut *transaction)
            .await?;
        for row in items {
            let item = &row.item;
            query(
                "INSERT INTO yunxi_behavioral_items (
                    id, kind, scope, person_id, conversation_id, source, salience, confidence,
                    created_at, expires_at, lifted_reason, status, item_key, qq_group_id, qq_user_id
                 ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)
                 ON CONFLICT (id) DO UPDATE SET
                    kind = EXCLUDED.kind,
                    scope = EXCLUDED.scope,
                    person_id = EXCLUDED.person_id,
                    conversation_id = EXCLUDED.conversation_id,
                    source = EXCLUDED.source,
                    salience = EXCLUDED.salience,
                    confidence = EXCLUDED.confidence,
                    expires_at = EXCLUDED.expires_at,
                    lifted_reason = EXCLUDED.lifted_reason,
                    status = EXCLUDED.status,
                    item_key = EXCLUDED.item_key,
                    qq_group_id = EXCLUDED.qq_group_id,
                    qq_user_id = EXCLUDED.qq_user_id",
            )
            .bind(*item.id.as_uuid())
            .bind(item.kind.as_str())
            .bind(item.scope.as_str())
            .bind(item.person_id.map(|id| *id.as_uuid()))
            .bind(item.conversation_id.map(|id| *id.as_uuid()))
            .bind(item.source.as_str())
            .bind(f64::from(item.salience))
            .bind(f64::from(item.confidence))
            .bind(item.created_at)
            .bind(item.expires_at)
            .bind(item.lifted_reason.map(LiftedReason::as_str))
            .bind(item.status.as_str())
            .bind(item.key.as_str())
            .bind(row.qq_group_id)
            .bind(row.qq_user_id)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    pub(crate) async fn upsert_item(&self, row: &QuietPersistRow) -> anyhow::Result<()> {
        let item = &row.item;
        query(
            "INSERT INTO yunxi_behavioral_items (
                id, kind, scope, person_id, conversation_id, source, salience, confidence,
                created_at, expires_at, lifted_reason, status, item_key, qq_group_id, qq_user_id,
                summary, source_line, due_at, why_it_matters, valence,
                started_at, ended_at, related_ids, participant_ids
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24)
             ON CONFLICT (id) DO UPDATE SET
                kind = EXCLUDED.kind,
                scope = EXCLUDED.scope,
                person_id = EXCLUDED.person_id,
                conversation_id = EXCLUDED.conversation_id,
                source = EXCLUDED.source,
                salience = EXCLUDED.salience,
                confidence = EXCLUDED.confidence,
                expires_at = EXCLUDED.expires_at,
                lifted_reason = EXCLUDED.lifted_reason,
                status = EXCLUDED.status,
                item_key = EXCLUDED.item_key,
                qq_group_id = EXCLUDED.qq_group_id,
                qq_user_id = EXCLUDED.qq_user_id,
                summary = EXCLUDED.summary,
                source_line = EXCLUDED.source_line,
                due_at = EXCLUDED.due_at,
                why_it_matters = EXCLUDED.why_it_matters,
                valence = EXCLUDED.valence,
                started_at = EXCLUDED.started_at,
                ended_at = EXCLUDED.ended_at,
                related_ids = EXCLUDED.related_ids,
                participant_ids = EXCLUDED.participant_ids",
        )
        .bind(*item.id.as_uuid())
        .bind(item.kind.as_str())
        .bind(item.scope.as_str())
        .bind(item.person_id.map(|id| *id.as_uuid()))
        .bind(item.conversation_id.map(|id| *id.as_uuid()))
        .bind(item.source.as_str())
        .bind(f64::from(item.salience))
        .bind(f64::from(item.confidence))
        .bind(item.created_at)
        .bind(item.expires_at)
        .bind(item.lifted_reason.map(LiftedReason::as_str))
        .bind(item.status.as_str())
        .bind(item.key.as_str())
        .bind(row.qq_group_id)
        .bind(row.qq_user_id)
        .bind(item.summary.as_str())
        .bind(item.source_line.as_str())
        .bind(item.due_at)
        .bind(item.why_it_matters.as_str())
        .bind(f64::from(item.valence))
        .bind(item.started_at)
        .bind(item.ended_at)
        .bind(encode_ids(item.related_ids.iter().map(|id| *id.as_uuid())))
        .bind(encode_ids(item.participant_ids.iter().map(|id| *id.as_uuid())))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn update_status(
        &self,
        id: yunxi_core::BehavioralItemId,
        status: yunxi_core::BehavioralStatus,
        lifted_reason: LiftedReason,
    ) -> anyhow::Result<()> {
        query(
            "UPDATE yunxi_behavioral_items
             SET status = $2, lifted_reason = $3
             WHERE id = $1",
        )
        .bind(*id.as_uuid())
        .bind(status.as_str())
        .bind(lifted_reason.as_str())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) async fn delete_person(&self, person_id: PersonId) -> anyhow::Result<u64> {
        let result = query("DELETE FROM yunxi_behavioral_items WHERE person_id = $1")
            .bind(*person_id.as_uuid())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    #[allow(dead_code)]
    pub(crate) async fn delete_conversation(
        &self,
        conversation_id: ConversationId,
    ) -> anyhow::Result<u64> {
        let result = query("DELETE FROM yunxi_behavioral_items WHERE conversation_id = $1")
            .bind(*conversation_id.as_uuid())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    pub(crate) async fn delete_group_qq(&self, group_id: i64) -> anyhow::Result<u64> {
        let result = query("DELETE FROM yunxi_behavioral_items WHERE qq_group_id = $1")
            .bind(group_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }
}

fn encode_ids(ids: impl IntoIterator<Item = Uuid>) -> Option<String> {
    let encoded = ids
        .into_iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    (!encoded.is_empty()).then_some(encoded)
}

fn decode_uuids(value: Option<String>) -> Vec<Uuid> {
    value
        .unwrap_or_default()
        .split(',')
        .filter_map(|part| part.trim().parse().ok())
        .collect()
}

fn decode_item_ids(value: Option<String>) -> Vec<BehavioralItemId> {
    decode_uuids(value)
        .into_iter()
        .map(BehavioralItemId::from_uuid)
        .collect()
}

fn decode_person_ids(value: Option<String>) -> Vec<PersonId> {
    decode_uuids(value)
        .into_iter()
        .map(PersonId::from_uuid)
        .collect()
}

fn row_from_pg(row: &PgRow) -> anyhow::Result<QuietPersistRow> {
    let kind: String = row.try_get("kind")?;
    let scope: String = row.try_get("scope")?;
    let source: String = row.try_get("source")?;
    let status: String = row.try_get("status")?;
    let lifted: Option<String> = row.try_get("lifted_reason")?;
    Ok(QuietPersistRow {
        item: BehavioralItem {
            id: BehavioralItemId::from_uuid(row.try_get::<Uuid, _>("id")?),
            kind: kind.parse().map_err(|error| anyhow::anyhow!("{error}"))?,
            scope: scope.parse().map_err(|error| anyhow::anyhow!("{error}"))?,
            person_id: row
                .try_get::<Option<Uuid>, _>("person_id")?
                .map(PersonId::from_uuid),
            conversation_id: row
                .try_get::<Option<Uuid>, _>("conversation_id")?
                .map(ConversationId::from_uuid),
            source: source.parse().map_err(|error| anyhow::anyhow!("{error}"))?,
            salience: row.try_get::<f64, _>("salience")? as f32,
            confidence: row.try_get::<f64, _>("confidence")? as f32,
            created_at: row.try_get::<DateTime<Utc>, _>("created_at")?,
            expires_at: row.try_get::<Option<DateTime<Utc>>, _>("expires_at")?,
            lifted_reason: lifted
                .map(|value| value.parse::<LiftedReason>())
                .transpose()
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            status: status.parse().map_err(|error| anyhow::anyhow!("{error}"))?,
            key: row.try_get("item_key")?,
            summary: row
                .try_get::<Option<String>, _>("summary")?
                .unwrap_or_default(),
            source_line: row
                .try_get::<Option<String>, _>("source_line")?
                .unwrap_or_default(),
            due_at: row.try_get("due_at")?,
            why_it_matters: row
                .try_get::<Option<String>, _>("why_it_matters")?
                .unwrap_or_default(),
            valence: row
                .try_get::<Option<f64>, _>("valence")?
                .map(|value| value as f32)
                .unwrap_or(0.0),
            started_at: row.try_get("started_at")?,
            ended_at: row.try_get("ended_at")?,
            related_ids: decode_item_ids(row.try_get("related_ids")?),
            participant_ids: decode_person_ids(row.try_get("participant_ids")?),
        },
        qq_group_id: row.try_get("qq_group_id")?,
        qq_user_id: row.try_get("qq_user_id")?,
    })
}

#[cfg(test)]
mod tests {
    use super::PostgresBehavioralStore;
    use crate::quiet_commitment::QuietPersistRow;
    use chrono::{Duration, Utc};
    use yunxi_core::{BehavioralItem, BehavioralSource, ConversationId, PersonId, QuietScopeKind};

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_behavioral_store_round_trips_quiet_items() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let store = PostgresBehavioralStore::new(pool);
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize behavioral schema");

                let now = Utc::now();
                let person = PersonId::new();
                let conversation = ConversationId::new();
                let item = BehavioralItem::quiet_boundary(
                    QuietScopeKind::Person,
                    Some(person),
                    Some(conversation),
                    BehavioralSource::UserUtterance,
                    now,
                    now + Duration::hours(4),
                    0.9,
                );
                store
                    .replace_active_quiet(&[QuietPersistRow {
                        item: item.clone(),
                        qq_group_id: Some(641_996_763),
                        qq_user_id: Some(3_052_405_886),
                    }])
                    .await
                    .expect("should persist");
                let loaded = store.load_active().await.expect("should load");
                assert!(
                    loaded.iter().any(|row| {
                        row.item.id == item.id
                            && row.item.key == "quiet"
                            && row.qq_user_id == Some(3_052_405_886)
                    }),
                    "persisted quiet boundary must reload with QQ locators"
                );
                store
                    .delete_person(person)
                    .await
                    .expect("should delete person rows");
            });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_behavioral_store_round_trips_own_promises() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let store = PostgresBehavioralStore::new(pool);
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize behavioral schema");

                let now = Utc::now();
                let person = PersonId::new();
                let conversation = ConversationId::new();
                let item = BehavioralItem::own_promise(
                    QuietScopeKind::Person,
                    Some(person),
                    Some(conversation),
                    "明天提醒你".to_owned(),
                    "明天提醒你带伞".to_owned(),
                    now,
                    Some(now + Duration::hours(20)),
                    Some(now + Duration::days(2)),
                    0.88,
                );
                let id = item.id;
                store
                    .upsert_item(&QuietPersistRow {
                        item: item.clone(),
                        qq_group_id: None,
                        qq_user_id: Some(3_052_405_886),
                    })
                    .await
                    .expect("should persist own promise");
                let loaded = store.load_active().await.expect("should load");
                let row = loaded
                    .iter()
                    .find(|row| row.item.id == id)
                    .expect("own promise must reload");
                assert_eq!(row.item.summary, "明天提醒你");
                assert_eq!(row.item.source_line, "明天提醒你带伞");
                assert_eq!(row.item.key, "own");
                assert!(row.item.due_at.is_some());
                assert_eq!(row.qq_user_id, Some(3_052_405_886));
                store
                    .update_status(
                        id,
                        yunxi_core::BehavioralStatus::Cancelled,
                        yunxi_core::LiftedReason::Fulfilled,
                    )
                    .await
                    .expect("should mark fulfilled");
                let after = store.load_active().await.expect("should load");
                assert!(
                    after.iter().all(|row| row.item.id != id),
                    "fulfilled own promise must leave the active set"
                );
                store
                    .delete_person(person)
                    .await
                    .expect("should delete person rows");
            });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_behavioral_store_round_trips_open_threads() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let store = PostgresBehavioralStore::new(pool);
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize behavioral schema");

                let now = Utc::now();
                let person = PersonId::new();
                let conversation = ConversationId::new();
                let item = BehavioralItem::open_thread(
                    QuietScopeKind::Person,
                    Some(person),
                    Some(conversation),
                    "exam".to_owned(),
                    "明天考试".to_owned(),
                    "对方紧张，过后问一声更自然".to_owned(),
                    "我明天考试".to_owned(),
                    now,
                    Some(now + Duration::hours(20)),
                    Some(now + Duration::days(3)),
                    0.86,
                );
                let id = item.id;
                store
                    .upsert_item(&QuietPersistRow {
                        item: item.clone(),
                        qq_group_id: None,
                        qq_user_id: Some(3_052_405_886),
                    })
                    .await
                    .expect("should persist open thread");
                let loaded = store.load_active().await.expect("should load");
                let row = loaded
                    .iter()
                    .find(|row| row.item.id == id)
                    .expect("open thread must reload");
                assert_eq!(row.item.summary, "明天考试");
                assert_eq!(row.item.key, "exam");
                assert_eq!(row.item.why_it_matters, "对方紧张，过后问一声更自然");
                assert!(row.item.due_at.is_some());
                assert_eq!(row.qq_user_id, Some(3_052_405_886));
                store
                    .update_status(
                        id,
                        yunxi_core::BehavioralStatus::Cancelled,
                        yunxi_core::LiftedReason::Fulfilled,
                    )
                    .await
                    .expect("should mark resolved");
                let after = store.load_active().await.expect("should load");
                assert!(
                    after.iter().all(|row| row.item.id != id),
                    "resolved open thread must leave the active set"
                );
                store
                    .delete_person(person)
                    .await
                    .expect("should delete person rows");
            });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_behavioral_store_round_trips_feelings() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let store = PostgresBehavioralStore::new(pool);
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize behavioral schema");

                let now = Utc::now();
                let person = PersonId::new();
                let conversation = ConversationId::new();
                let item = BehavioralItem::feeling(
                    yunxi_core::FeelingKind::Awkwardness,
                    QuietScopeKind::Person,
                    Some(person),
                    Some(conversation),
                    -0.45,
                    0.55,
                    "被当众说别插嘴".to_owned(),
                    now,
                    0.82,
                );
                let id = item.id;
                store
                    .upsert_item(&QuietPersistRow {
                        item: item.clone(),
                        qq_group_id: Some(641_996_763),
                        qq_user_id: Some(3_052_405_886),
                    })
                    .await
                    .expect("should persist feeling");
                let loaded = store.load_active().await.expect("should load");
                let row = loaded
                    .iter()
                    .find(|row| row.item.id == id)
                    .expect("feeling must reload");
                assert_eq!(row.item.key, "awkwardness");
                assert!((row.item.valence + 0.45).abs() < 1e-5);
                assert_eq!(row.item.summary, "被当众说别插嘴");
                store
                    .delete_person(person)
                    .await
                    .expect("should delete person rows");
            });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_behavioral_store_round_trips_episodes() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                let store = PostgresBehavioralStore::new(pool);
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize behavioral schema");

                let now = Utc::now();
                let person = PersonId::new();
                let conversation = ConversationId::new();
                let related = yunxi_core::BehavioralItemId::new();
                let item = BehavioralItem::episode(
                    QuietScopeKind::Person,
                    Some(person),
                    Some(conversation),
                    "late_night_talk".to_owned(),
                    "那晚你们熬夜聊到很晚".to_owned(),
                    0.4,
                    0.72,
                    now - Duration::hours(3),
                    now,
                    vec![related],
                    vec![person],
                    now,
                    None,
                    Some(now + Duration::days(365)),
                    0.9,
                );
                let id = item.id;
                store
                    .upsert_item(&QuietPersistRow {
                        item: item.clone(),
                        qq_group_id: None,
                        qq_user_id: Some(3_052_405_886),
                    })
                    .await
                    .expect("should persist episode");
                let loaded = store.load_active().await.expect("should load");
                let row = loaded
                    .iter()
                    .find(|row| row.item.id == id)
                    .expect("episode must reload");
                assert_eq!(row.item.key, "late_night_talk");
                assert_eq!(row.item.summary, "那晚你们熬夜聊到很晚");
                assert!((row.item.valence - 0.4).abs() < 1e-5);
                assert_eq!(row.item.related_ids, vec![related]);
                assert_eq!(row.item.participant_ids, vec![person]);
                assert!(row.item.started_at.is_some());
                store
                    .delete_person(person)
                    .await
                    .expect("should delete person rows");
            });
    }
}
