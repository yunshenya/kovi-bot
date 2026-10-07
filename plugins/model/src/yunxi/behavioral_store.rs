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
        transaction.commit().await?;
        Ok(())
    }

    pub(crate) async fn load_active(&self) -> anyhow::Result<Vec<QuietPersistRow>> {
        let rows = query(
            "SELECT id, kind, scope, person_id, conversation_id, source, salience, confidence,
                    created_at, expires_at, lifted_reason, status, item_key, qq_group_id, qq_user_id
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
}
