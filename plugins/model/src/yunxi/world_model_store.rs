//! Persistent World Model v4 store (host-side infrastructure).
//!
//! SQL is infrastructure (v4 §126): the core stays platform-neutral; this
//! module maps the in-memory [`yunxi_core::WorldModel`] onto Postgres tables
//! for restart recovery (v4 §130) and gives data deletion a real boundary
//! (v4 §241–§242). Schema changes are additive + idempotent and run under
//! the same advisory-lock migration gate as every other Yunxi table.

use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgPool, PgRow, Postgres};
use yunxi_core::WorldModel;
use yunxi_core::world_model::{
    EntityKind, EntityState, Hypothesis, HypothesisStatus, Observation, ObservationKind,
    ObservationSource, Situation, SituationKind, SituationState, SocialSceneKind, SocialSceneState,
    StateProperty, UncertaintyType, WorldScope, WorldUncertainty,
};
use yunxi_core::{ConversationId, PersonId};

// scope encoding for `scope_kind` columns.
const SCOPE_PERSON: &str = "person";
const SCOPE_CONVERSATION: &str = "conversation";
const SCOPE_GLOBAL: &str = "global";

pub(crate) struct PostgresWorldModelStore {
    pool: PgPool,
}

/// 一次 [`PostgresWorldModelStore::load_world`] 的结果。
///
/// 把"装载出来的世界"与"跳过了多少坏行"分开返回：调用方必须能区分
/// "库里本来就空"和"装载不完整"，否则单行坏数据会被当成"没有持久化状态"，
/// 下一次整表重写就把世界历史清空了。
pub(crate) struct LoadedWorld {
    /// `None` = 没有任何一行被成功重建（库里本来就空，或所有行都坏了——后者看
    /// [`WorldLoadReport::skipped_rows`]）。
    pub(crate) world: Option<WorldModel>,
    /// 本次装载的坏行统计。
    pub(crate) report: WorldLoadReport,
}

/// [`PostgresWorldModelStore::load_world`] 的坏行统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WorldLoadReport {
    /// 被跳过的坏行条数；`0` 表示装载完整。
    pub(crate) skipped_rows: u64,
}

impl WorldLoadReport {
    /// 装载是否完整（没有任何一行因坏数据被跳过）。
    #[must_use]
    pub(crate) const fn is_complete(self) -> bool {
        self.skipped_rows == 0
    }
}

/// 逐行重建 + 坏行跳过计数。
///
/// `build` 只在**单行**范围内失败时返回 `Err`：这里把它记成一次跳过（带表名、行
/// id/key 与错误的 `[YUNXI_WORLD]` 日志），而不是让整个 `load_world` 返回 `Err`。
/// 表级/连接级错误仍由调用方的 `fetch_all(..)?` 上抛。
fn collect_rows<T>(
    report: &mut WorldLoadReport,
    table: &'static str,
    rows: Vec<PgRow>,
    key_column: &str,
    build: impl Fn(&PgRow) -> anyhow::Result<T>,
) -> Vec<T> {
    let mut collected = Vec::with_capacity(rows.len());
    for row in rows {
        match build(&row) {
            Ok(value) => collected.push(value),
            Err(error) => {
                report.skipped_rows += 1;
                eprintln!(
                    "[YUNXI_WORLD] load_world 跳过坏行 table={table} key={} error={error}",
                    row_key(&row, key_column)
                );
            }
        }
    }
    collected
}

/// 坏行日志用的行标识：能读出 id/conversation_id 就打出来，读不出就标明列不可读。
/// 定位坏行本身也必须 fail-soft，否则日志会变成新的 panic 点。
fn row_key(row: &PgRow, column: &str) -> String {
    match row.try_get::<uuid::Uuid, _>(column) {
        Ok(id) => id.to_string(),
        Err(_) => format!("<{column} 不可读>"),
    }
}

impl PostgresWorldModelStore {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_world_observations (
                id UUID PRIMARY KEY,
                source_event_id UUID NOT NULL,
                scope_kind TEXT NOT NULL CHECK (scope_kind IN ('person', 'conversation', 'global')),
                scope_id UUID,
                kind TEXT NOT NULL,
                source TEXT NOT NULL,
                content TEXT NOT NULL,
                facet TEXT,
                confidence REAL NOT NULL,
                observed_at TIMESTAMPTZ NOT NULL,
                expires_at TIMESTAMPTZ,
                version BIGINT NOT NULL,
                CHECK ((scope_kind = 'global' AND scope_id IS NULL) OR (scope_kind <> 'global' AND scope_id IS NOT NULL))
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_world_observations_scope_idx
             ON yunxi_world_observations (scope_kind, scope_id, observed_at DESC)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_world_observations_expiry_idx
             ON yunxi_world_observations (expires_at)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_world_entities (
                id UUID PRIMARY KEY,
                kind TEXT NOT NULL,
                linked_person UUID,
                linked_conversation UUID,
                confidence REAL NOT NULL,
                last_observed_at TIMESTAMPTZ NOT NULL,
                version BIGINT NOT NULL,
                properties JSONB NOT NULL DEFAULT '[]'::jsonb
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_world_entities_scope_idx
             ON yunxi_world_entities (linked_person, linked_conversation)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_world_situations (
                id UUID PRIMARY KEY,
                kind TEXT NOT NULL,
                state TEXT NOT NULL,
                detail TEXT,
                conversation_id UUID,
                persons JSONB NOT NULL DEFAULT '[]'::jsonb,
                participants JSONB NOT NULL DEFAULT '[]'::jsonb,
                related_goals JSONB NOT NULL DEFAULT '[]'::jsonb,
                related_open_loops JSONB NOT NULL DEFAULT '[]'::jsonb,
                confidence REAL NOT NULL,
                started_at TIMESTAMPTZ NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL,
                ended_at TIMESTAMPTZ,
                version BIGINT NOT NULL
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_world_situations_conv_idx
             ON yunxi_world_situations (conversation_id, updated_at DESC)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_world_hypotheses (
                id UUID PRIMARY KEY,
                proposition_key TEXT NOT NULL,
                proposition_text TEXT NOT NULL,
                scope_kind TEXT NOT NULL CHECK (scope_kind IN ('person', 'conversation', 'global')),
                scope_id UUID,
                confidence REAL NOT NULL,
                status TEXT NOT NULL,
                evidence_for JSONB NOT NULL DEFAULT '[]'::jsonb,
                evidence_against JSONB NOT NULL DEFAULT '[]'::jsonb,
                created_at TIMESTAMPTZ NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL,
                expires_at TIMESTAMPTZ,
                version BIGINT NOT NULL
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_world_hypotheses_scope_idx
             ON yunxi_world_hypotheses (scope_kind, scope_id, status)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_world_scenes (
                conversation_id UUID PRIMARY KEY,
                scene_kind TEXT NOT NULL,
                activity_level REAL NOT NULL,
                interruption_cost REAL NOT NULL,
                bot_addressed BOOLEAN NOT NULL,
                participants JSONB NOT NULL DEFAULT '[]'::jsonb,
                floor JSONB NOT NULL DEFAULT '[]'::jsonb,
                recent_speakers JSONB NOT NULL DEFAULT '[]'::jsonb,
                conversation_version BIGINT NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_world_uncertainties (
                id UUID PRIMARY KEY,
                uncertainty_type TEXT NOT NULL,
                scope_kind TEXT NOT NULL CHECK (scope_kind IN ('person', 'conversation', 'global')),
                scope_id UUID,
                note TEXT NOT NULL,
                observed_at TIMESTAMPTZ NOT NULL,
                expires_at TIMESTAMPTZ,
                version BIGINT NOT NULL
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_world_causal (
                id UUID PRIMARY KEY,
                cause_kind TEXT NOT NULL,
                cause_label TEXT NOT NULL,
                effect_kind TEXT NOT NULL,
                effect_label TEXT NOT NULL,
                strength REAL NOT NULL,
                confidence REAL NOT NULL,
                source TEXT NOT NULL,
                scope_kind TEXT NOT NULL CHECK (scope_kind IN ('global', 'tool_specific', 'person_specific', 'conversation_specific', 'host_specific')),
                scope_id TEXT,
                evidence_occurrences BIGINT NOT NULL,
                version BIGINT NOT NULL
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE INDEX IF NOT EXISTS yunxi_world_causal_scope_idx
             ON yunxi_world_causal (scope_kind, scope_id)",
        )
        .execute(&mut *transaction)
        .await?;
        query(
            "CREATE TABLE IF NOT EXISTS yunxi_world_meta (
                key TEXT PRIMARY KEY,
                value JSONB NOT NULL
            )",
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Persist the whole bounded world state (snapshot upsert, v4 §128:
    /// long-lived state in tables, transient state stays runtime-only).
    pub(crate) async fn save_world(&self, world: &WorldModel) -> anyhow::Result<()> {
        world
            .validate()
            .map_err(|error| anyhow::anyhow!("World Model 校验失败，拒绝持久化: {error}"))?;
        let mut transaction = self.pool.begin().await?;
        // 用快照专用的建议锁，而不是建表迁移那把：一是别让每次落盘都挡住迁移与
        // 热重载，二是擦除路径现在取同一把锁，两边不再可能交错。
        super::schema::lock_world_snapshot(&mut transaction).await?;
        for table in [
            "yunxi_world_observations",
            "yunxi_world_entities",
            "yunxi_world_situations",
            "yunxi_world_hypotheses",
            "yunxi_world_scenes",
            "yunxi_world_uncertainties",
            "yunxi_world_causal",
        ] {
            query(&format!("DELETE FROM {table}"))
                .execute(&mut *transaction)
                .await?;
        }
        for observation in world.observations() {
            let (scope_kind, scope_id) = encode_scope(observation.scope());
            query(
                r#"INSERT INTO yunxi_world_observations
                   (id, source_event_id, scope_kind, scope_id, kind, source, content,
                    facet, confidence, reaffirmation_count, observed_at, expires_at, version)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)"#,
            )
            .bind(observation.id().into_uuid())
            .bind(observation.source_event_id().into_uuid())
            .bind(scope_kind)
            .bind(scope_id)
            .bind(enum_label(observation.kind()))
            .bind(enum_label(observation.source()))
            .bind(observation.payload().content())
            .bind(observation.payload().facet())
            .bind(observation.confidence())
            .bind(i32::try_from(observation.reaffirmation_count()).unwrap_or(i32::MAX))
            .bind(observation.observed_at())
            .bind(observation.expires_at())
            .bind(observation.version() as i64)
            .execute(&mut *transaction)
            .await?;
        }
        for entity in world.entities().iter() {
            query(
                r#"INSERT INTO yunxi_world_entities
                   (id, kind, linked_person, linked_conversation, confidence,
                    last_observed_at, version, properties)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
            )
            .bind(entity.id().into_uuid())
            .bind(entity_kind_label(entity.kind()))
            .bind(entity.linked_person().map(PersonId::into_uuid))
            .bind(entity.linked_conversation().map(ConversationId::into_uuid))
            .bind(entity.confidence())
            .bind(entity.last_observed_at())
            .bind(entity.version() as i64)
            .bind(serde_json::to_value(entity.properties())?)
            .execute(&mut *transaction)
            .await?;
        }
        for situation in world.situations() {
            query(
                r#"INSERT INTO yunxi_world_situations
                   (id, kind, state, detail, conversation_id, persons, participants,
                    related_goals, related_open_loops, confidence, started_at,
                    updated_at, ended_at, version)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)"#,
            )
            .bind(situation.id().into_uuid())
            .bind(situation_kind_label(situation.kind()))
            .bind(situation_state_label(situation.state()))
            .bind(situation.detail())
            .bind(situation.conversation_id().map(ConversationId::into_uuid))
            .bind(serde_json::to_value(situation.persons())?)
            .bind(serde_json::to_value(situation.participants())?)
            .bind(serde_json::to_value(situation.related_goals())?)
            .bind(serde_json::to_value(situation.related_open_loops())?)
            .bind(situation.confidence())
            .bind(situation.started_at())
            .bind(situation.updated_at())
            .bind(situation.ended_at())
            .bind(situation.version() as i64)
            .execute(&mut *transaction)
            .await?;
        }
        for hypothesis in world.hypotheses() {
            let (scope_kind, scope_id) = encode_scope(hypothesis.scope());
            query(
                r#"INSERT INTO yunxi_world_hypotheses
                   (id, proposition_key, proposition_text, scope_kind, scope_id,
                    confidence, status, evidence_for, evidence_against, created_at,
                    updated_at, expires_at, version)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)"#,
            )
            .bind(hypothesis.id().into_uuid())
            .bind(hypothesis.proposition().key())
            .bind(hypothesis.proposition().text())
            .bind(scope_kind)
            .bind(scope_id)
            .bind(hypothesis.confidence())
            .bind(hypothesis_status_label(hypothesis.status()))
            .bind(serde_json::to_value(hypothesis.evidence_for())?)
            .bind(serde_json::to_value(hypothesis.evidence_against())?)
            .bind(hypothesis.created_at())
            .bind(hypothesis.updated_at())
            .bind(hypothesis.expires_at())
            .bind(hypothesis.version() as i64)
            .execute(&mut *transaction)
            .await?;
        }
        for scene in world.social_scenes() {
            query(
                r#"INSERT INTO yunxi_world_scenes
                   (conversation_id, scene_kind, activity_level, interruption_cost,
                    bot_addressed, participants, floor, recent_speakers,
                    conversation_version, updated_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"#,
            )
            .bind(scene.conversation_id().into_uuid())
            .bind(scene_kind_label(scene.scene_kind()))
            .bind(scene.activity_level())
            .bind(scene.interruption_cost())
            .bind(scene.bot_addressed())
            .bind(serde_json::to_value(scene.active_participants())?)
            .bind(serde_json::to_value(scene.current_floor())?)
            .bind(serde_json::to_value(scene.recent_speaking_order())?)
            .bind(scene.conversation_version() as i64)
            .bind(scene.updated_at())
            .execute(&mut *transaction)
            .await?;
        }
        for uncertainty in world.uncertainties() {
            let (scope_kind, scope_id) = encode_scope(uncertainty.scope());
            query(
                r#"INSERT INTO yunxi_world_uncertainties
                   (id, uncertainty_type, scope_kind, scope_id, note, observed_at,
                    expires_at, version)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
            )
            .bind(uncertainty.id().into_uuid())
            .bind(uncertainty_type_label(uncertainty.uncertainty_type()))
            .bind(scope_kind)
            .bind(scope_id)
            .bind(uncertainty.note())
            .bind(uncertainty.observed_at())
            .bind(uncertainty.expires_at())
            .bind(uncertainty.version() as i64)
            .execute(&mut *transaction)
            .await?;
        }
        query(
            r#"INSERT INTO yunxi_world_meta (key, value) VALUES ('version', $1)
               ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"#,
        )
        .bind(serde_json::json!({ "version": world.version() }))
        .execute(&mut *transaction)
        .await?;
        for relation in world.causal().relations() {
            let (scope_kind, scope_id) = encode_causal_scope(relation.scope());
            query(
                r#"INSERT INTO yunxi_world_causal
                   (id, cause_kind, cause_label, effect_kind, effect_label, strength,
                    confidence, source, scope_kind, scope_id, evidence_occurrences, version)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)"#,
            )
            .bind(relation.id().into_uuid())
            .bind(pattern_kind_label(relation.cause().kind()))
            .bind(relation.cause().label())
            .bind(pattern_kind_label(relation.effect().kind()))
            .bind(relation.effect().label())
            .bind(relation.strength())
            .bind(relation.confidence())
            .bind(causal_source_label(relation.source()))
            .bind(scope_kind)
            .bind(scope_id)
            .bind(relation.evidence_occurrences() as i64)
            .bind(relation.version() as i64)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Restore the persisted world (v4 §130).
    ///
    /// **逐行 fail-soft**：单行坏数据（旧版本写下的超长文本、`version = 0`、认不出的
    /// 枚举串、终态情境缺 `ended_at`……）只跳过该行并计数，不让整份装载失败。失败的
    /// 下场不是"少读一行"：宿主 `restore_from_store` 是 fail-soft（只打日志、内存留空），
    /// 下一条新观察置脏后 `save_world` 会七张表 `DELETE` + 按空快照全量重写，把整份
    /// 世界历史清掉——**不可逆**。
    ///
    /// 只有真正无法继续的情况才返回 `Err`（例如表不存在、连接失败：那是整表
    /// `fetch_all` 的错误，不在这里被吞）。跳过的每一行都有一条 `[YUNXI_WORLD]` 日志
    /// （表名 + 行 id/key + 错误），条数在 [`WorldLoadReport::skipped_rows`] 里返回，
    /// 调用方据此判断"装载不完整"，而不是把"跳过"降级成静默忽略。
    pub(crate) async fn load_world(&self) -> anyhow::Result<LoadedWorld> {
        let mut report = WorldLoadReport::default();
        let rows = query("SELECT * FROM yunxi_world_observations")
            .fetch_all(&self.pool)
            .await?;
        let observations =
            collect_rows(&mut report, "yunxi_world_observations", rows, "id", |row| {
                let scope = decode_scope(
                    row.try_get::<String, _>("scope_kind")?.as_str(),
                    row.try_get::<Option<uuid::Uuid>, _>("scope_id")?,
                )?;
                Ok(Observation::restore(
                    yunxi_core::ObservationId::from_uuid(row.try_get("id")?),
                    yunxi_core::EventId::from_uuid(row.try_get("source_event_id")?),
                    scope,
                    decode_observation_kind(row.try_get::<String, _>("kind")?),
                    decode_observation_source(row.try_get::<String, _>("source")?),
                    yunxi_core::world_model::ObservationPayload::new(
                        row.try_get::<String, _>("content")?,
                        row.try_get::<Option<String>, _>("facet")?
                            .map(|f| f as String),
                    )?,
                    row.try_get::<f32, _>("confidence")?,
                    u32::try_from(row.try_get::<i32, _>("reaffirmation_count")?.max(0))
                        .unwrap_or(u32::MAX),
                    row.try_get("observed_at")?,
                    row.try_get("expires_at")?,
                    u64::try_from(row.try_get::<i64, _>("version")?).unwrap_or(1),
                )?)
            });
        let rows = query("SELECT * FROM yunxi_world_entities")
            .fetch_all(&self.pool)
            .await?;
        let entities = collect_rows(&mut report, "yunxi_world_entities", rows, "id", |row| {
            let properties: Vec<StateProperty> = serde_json::from_value(row.try_get("properties")?)
                .map_err(json_error("yunxi_world_entities.properties"))?;
            let mut entity = EntityState::new(
                yunxi_core::EntityId::from_uuid(row.try_get("id")?),
                decode_entity_kind(row.try_get::<String, _>("kind")?),
                row.try_get::<Option<uuid::Uuid>, _>("linked_person")?
                    .map(PersonId::from_uuid),
                row.try_get::<Option<uuid::Uuid>, _>("linked_conversation")?
                    .map(ConversationId::from_uuid),
                row.try_get::<f32, _>("confidence")?,
                row.try_get("last_observed_at")?,
            )?;
            for property in properties {
                entity.apply(
                    &yunxi_core::world_model::EntityUpdateAction::Set(property),
                    entity.last_observed_at(),
                )?;
            }
            Ok(entity)
        });
        let rows = query("SELECT * FROM yunxi_world_situations")
            .fetch_all(&self.pool)
            .await?;
        let situations = collect_rows(&mut report, "yunxi_world_situations", rows, "id", |row| {
            Ok(Situation::restore(
                yunxi_core::SituationId::from_uuid(row.try_get("id")?),
                decode_situation_kind(row.try_get::<String, _>("kind")?),
                decode_situation_state(row.try_get::<String, _>("state")?),
                row.try_get::<Option<String>, _>("detail")?,
                serde_json::from_value(row.try_get("participants")?)
                    .map_err(json_error("situation participants"))?,
                serde_json::from_value(row.try_get("persons")?)
                    .map_err(json_error("situation persons"))?,
                row.try_get::<Option<uuid::Uuid>, _>("conversation_id")?
                    .map(ConversationId::from_uuid),
                serde_json::from_value(row.try_get("related_goals")?)
                    .map_err(json_error("situation related_goals"))?,
                serde_json::from_value(row.try_get("related_open_loops")?)
                    .map_err(json_error("situation related_open_loops"))?,
                row.try_get::<f32, _>("confidence")?,
                row.try_get("started_at")?,
                row.try_get("updated_at")?,
                row.try_get("ended_at")?,
                row.try_get::<i64, _>("version")? as u64,
            )?)
        });
        let rows = query("SELECT * FROM yunxi_world_hypotheses")
            .fetch_all(&self.pool)
            .await?;
        let hypotheses = collect_rows(&mut report, "yunxi_world_hypotheses", rows, "id", |row| {
            let proposition = yunxi_core::world_model::WorldProposition::new(
                row.try_get::<String, _>("proposition_text")?,
            )?;
            // `restore` 而不是 `new` + `add_evidence`：后者会把 status 重置成
            // Active、updated_at 拉回 created_at、version 归 1——已经判定过的
            // 假设重启后会被当成"还在观察"，而基于 updated_at 的 freshness 分级
            // （喂着 prune_expired 与快照）也随之偏移。库里这三列本来就存着。
            Ok(Hypothesis::restore(
                yunxi_core::HypothesisId::from_uuid(row.try_get("id")?),
                proposition,
                decode_scope(
                    row.try_get::<String, _>("scope_kind")?.as_str(),
                    row.try_get::<Option<uuid::Uuid>, _>("scope_id")?,
                )?,
                row.try_get::<f32, _>("confidence")?,
                serde_json::from_value(row.try_get("evidence_for")?)
                    .map_err(json_error("evidence_for"))?,
                serde_json::from_value(row.try_get("evidence_against")?)
                    .map_err(json_error("evidence_against"))?,
                decode_hypothesis_status(row.try_get::<String, _>("status")?.as_str()),
                row.try_get("created_at")?,
                row.try_get("updated_at")?,
                row.try_get("expires_at")?,
                row.try_get::<i64, _>("version")? as u64,
            )?)
        });
        let rows = query("SELECT * FROM yunxi_world_scenes")
            .fetch_all(&self.pool)
            .await?;
        let scenes = collect_rows(
            &mut report,
            "yunxi_world_scenes",
            rows,
            "conversation_id",
            |row| {
                Ok(SocialSceneState::restore(
                    ConversationId::from_uuid(row.try_get("conversation_id")?),
                    serde_json::from_value(row.try_get("participants")?)
                        .map_err(json_error("scene participants"))?,
                    serde_json::from_value(row.try_get("floor")?)
                        .map_err(json_error("scene floor"))?,
                    serde_json::from_value(row.try_get("recent_speakers")?)
                        .map_err(json_error("scene recent_speakers"))?,
                    row.try_get("bot_addressed")?,
                    row.try_get::<f32, _>("activity_level")?,
                    row.try_get::<f32, _>("interruption_cost")?,
                    decode_scene_kind(row.try_get::<String, _>("scene_kind")?),
                    row.try_get::<i64, _>("conversation_version")? as u64,
                    row.try_get("updated_at")?,
                )?)
            },
        );
        let rows = query("SELECT * FROM yunxi_world_uncertainties")
            .fetch_all(&self.pool)
            .await?;
        let uncertainties = collect_rows(
            &mut report,
            "yunxi_world_uncertainties",
            rows,
            "id",
            |row| {
                Ok(WorldUncertainty::new(
                    yunxi_core::UncertaintyId::from_uuid(row.try_get("id")?),
                    decode_uncertainty_type(row.try_get::<String, _>("uncertainty_type")?),
                    decode_scope(
                        row.try_get::<String, _>("scope_kind")?.as_str(),
                        row.try_get::<Option<uuid::Uuid>, _>("scope_id")?,
                    )?,
                    row.try_get::<String, _>("note")?,
                    row.try_get("observed_at")?,
                    row.try_get("expires_at")?,
                )?)
            },
        );
        let version: u64 = query("SELECT value FROM yunxi_world_meta WHERE key = 'version'")
            .fetch_optional(&self.pool)
            .await?
            .map(|row| {
                let value: serde_json::Value = row.get("value");
                value
                    .get("version")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1)
            })
            .unwrap_or(1);
        let mut causal = Vec::new();
        let rows = query("SELECT * FROM yunxi_world_causal")
            .fetch_all(&self.pool)
            .await?;
        for row in rows {
            let relation = yunxi_core::CausalRelation::new(
                yunxi_core::CausalRelationId::from_uuid(row.try_get("id")?),
                yunxi_core::WorldPattern::new(
                    decode_pattern_kind(row.try_get::<String, _>("cause_kind")?),
                    row.try_get::<String, _>("cause_label")?,
                )?,
                yunxi_core::WorldPattern::new(
                    decode_pattern_kind(row.try_get::<String, _>("effect_kind")?),
                    row.try_get::<String, _>("effect_label")?,
                )?,
                row.try_get::<f32, _>("strength")?,
                row.try_get::<f32, _>("confidence")?,
                decode_causal_source(row.try_get::<String, _>("source")?),
                decode_causal_scope(
                    row.try_get::<String, _>("scope_kind")?,
                    row.try_get::<Option<String>, _>("scope_id")?,
                )?,
                row.try_get::<i64, _>("evidence_occurrences")? as u32,
            )?;
            causal.push(relation);
        }
        if observations.is_empty()
            && entities.is_empty()
            && situations.is_empty()
            && hypotheses.is_empty()
            && scenes.is_empty()
            && uncertainties.is_empty()
            && causal.is_empty()
        {
            return Ok(LoadedWorld {
                world: None,
                report,
            });
        }
        let mut world = WorldModel::restore_from_parts(
            observations,
            entities,
            situations,
            hypotheses,
            scenes,
            yunxi_core::EnvironmentState::default(),
            Vec::new(),
            uncertainties,
            version,
        )?;
        for relation in causal {
            // Duplicates are impossible after a snapshot restore; errors here
            // mean corrupted rows → fail-soft by skipping that relation.
            let relation_id = relation.id().into_uuid();
            if let Err(error) = world.add_causal_relation(relation) {
                report.skipped_rows += 1;
                eprintln!(
                    "[YUNXI_WORLD] load_world 跳过坏行 table=yunxi_world_causal key={relation_id} error={error}"
                );
            }
        }
        Ok(LoadedWorld {
            world: Some(world),
            report,
        })
    }

    /// Delete person-linked world rows inside the caller's erasure
    /// transaction (v4 §242). Returns the number of rows removed.
    ///
    /// **规范化 id 与影子 id 都必须进谓词。** 写入侧存的是
    /// [`super::world_model::ShadowScope`] 派生的确定性 UUIDv5（种子
    /// `person:{qq}` / `direct:{qq}`），而 canonical `yunxi_persons.id` /
    /// `yunxi_conversations.id` 是随机 v4；两组 id 永不相交，只传 canonical 一侧
    /// 会让 `rows_affected` 恒为 0（评审 K2）。所以调用方把两套都放进切片，
    /// 这里只做 `= ANY(..)`。
    pub(crate) async fn delete_person_domain_rows(
        transaction: &mut Transaction<'_, Postgres>,
        person_scope_ids: &[uuid::Uuid],
        conversation_scope_ids: &[uuid::Uuid],
    ) -> anyhow::Result<u64> {
        if person_scope_ids.is_empty() && conversation_scope_ids.is_empty() {
            return Ok(0);
        }
        let person_scope_text: Vec<String> =
            person_scope_ids.iter().map(|id| id.to_string()).collect();
        let conversation_scope_text: Vec<String> = conversation_scope_ids
            .iter()
            .map(|id| id.to_string())
            .collect();
        let mut deleted = 0;
        deleted += query(
            r#"DELETE FROM yunxi_world_observations
               WHERE (scope_kind = 'person' AND scope_id = ANY($1::uuid[]))
                  OR (scope_kind = 'conversation' AND scope_id = ANY($2::uuid[]))"#,
        )
        .bind(person_scope_ids)
        .bind(conversation_scope_ids)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        deleted += query(
            r#"DELETE FROM yunxi_world_hypotheses
               WHERE (scope_kind = 'person' AND scope_id = ANY($1::uuid[]))
                  OR (scope_kind = 'conversation' AND scope_id = ANY($2::uuid[]))"#,
        )
        .bind(person_scope_ids)
        .bind(conversation_scope_ids)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        deleted += query(
            r#"DELETE FROM yunxi_world_entities
               WHERE linked_person = ANY($1::uuid[])
                  OR linked_conversation = ANY($2::uuid[])"#,
        )
        .bind(person_scope_ids)
        .bind(conversation_scope_ids)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        // `persons` 是 JSONB 的 UUID 字符串数组。`@>`（"包含全部"）在收多个 id 时
        // 语义是错的——它要求同一行同时列出**每一个**人。擦除要的是"包含其中任意
        // 一个"：`?|` 对 jsonb 数组判"这些字符串里有没有一个在顶层元素中"，配
        // text[] 正好。
        deleted += query(
            r#"DELETE FROM yunxi_world_situations
               WHERE conversation_id = ANY($1::uuid[]) OR persons ?| $2::text[]"#,
        )
        .bind(conversation_scope_ids)
        .bind(&person_scope_text)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        deleted += query(
            r#"DELETE FROM yunxi_world_scenes
               WHERE conversation_id = ANY($1::uuid[])"#,
        )
        .bind(conversation_scope_ids)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        deleted += query(
            r#"DELETE FROM yunxi_world_uncertainties
               WHERE (scope_kind = 'person' AND scope_id = ANY($1::uuid[]))
                  OR (scope_kind = 'conversation' AND scope_id = ANY($2::uuid[]))"#,
        )
        .bind(person_scope_ids)
        .bind(conversation_scope_ids)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        deleted += query(
            "DELETE FROM yunxi_world_causal
             WHERE (scope_kind = 'person_specific' AND scope_id = ANY($1::text[]))
                OR (scope_kind = 'conversation_specific' AND scope_id = ANY($2::text[]))",
        )
        .bind(&person_scope_text)
        .bind(&conversation_scope_text)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        Ok(deleted)
    }

    /// Delete one conversation's world rows (group erasure).
    ///
    /// 与 [`Self::delete_person_domain_rows`] 同因：写入侧的群作用域是
    /// `group:{gid}` 的确定性影子 id，规范化 conversation id 删不到，所以调用方
    /// 把两者一起放进切片。
    pub(crate) async fn delete_conversation_domain_rows(
        transaction: &mut Transaction<'_, Postgres>,
        conversation_scope_ids: &[uuid::Uuid],
    ) -> anyhow::Result<u64> {
        if conversation_scope_ids.is_empty() {
            return Ok(0);
        }
        let conversation_scope_text: Vec<String> = conversation_scope_ids
            .iter()
            .map(|id| id.to_string())
            .collect();
        let mut deleted = 0;
        for query_sql in [
            "DELETE FROM yunxi_world_observations WHERE scope_kind = 'conversation' AND scope_id = ANY($1::uuid[])",
            "DELETE FROM yunxi_world_hypotheses WHERE scope_kind = 'conversation' AND scope_id = ANY($1::uuid[])",
            "DELETE FROM yunxi_world_entities WHERE linked_conversation = ANY($1::uuid[])",
            "DELETE FROM yunxi_world_situations WHERE conversation_id = ANY($1::uuid[])",
            "DELETE FROM yunxi_world_scenes WHERE conversation_id = ANY($1::uuid[])",
            "DELETE FROM yunxi_world_uncertainties WHERE scope_kind = 'conversation' AND scope_id = ANY($1::uuid[])",
        ] {
            let rows = query(query_sql)
                .bind(conversation_scope_ids)
                .execute(&mut **transaction)
                .await?;
            deleted += rows.rows_affected();
        }
        deleted += query(
            "DELETE FROM yunxi_world_causal
             WHERE scope_kind = 'conversation_specific' AND scope_id = ANY($1::text[])",
        )
        .bind(&conversation_scope_text)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        Ok(deleted)
    }
}

// ---- encoding helpers (label round-trips with the storage row) ----

fn encode_scope(scope: WorldScope) -> (&'static str, Option<uuid::Uuid>) {
    match scope {
        WorldScope::Global => (SCOPE_GLOBAL, None),
        WorldScope::Person { person_id } => (SCOPE_PERSON, Some(person_id.into_uuid())),
        WorldScope::Conversation { conversation_id } => {
            (SCOPE_CONVERSATION, Some(conversation_id.into_uuid()))
        }
    }
}

fn decode_scope(kind: &str, scope_id: Option<uuid::Uuid>) -> anyhow::Result<WorldScope> {
    match (kind, scope_id) {
        (SCOPE_GLOBAL, None) => Ok(WorldScope::Global),
        (SCOPE_PERSON, Some(id)) => Ok(WorldScope::Person {
            person_id: PersonId::from_uuid(id),
        }),
        (SCOPE_CONVERSATION, Some(id)) => Ok(WorldScope::Conversation {
            conversation_id: ConversationId::from_uuid(id),
        }),
        _ => anyhow::bail!("无法解码 World Model scope: {kind:?} {scope_id:?}"),
    }
}

fn enum_label<T: std::fmt::Debug>(value: T) -> String {
    format!("{value:?}").to_lowercase()
}

fn decode_observation_kind(label: String) -> ObservationKind {
    match label.as_str() {
        "messagereceived" => ObservationKind::MessageReceived,
        "toolresult" => ObservationKind::ToolResult,
        "actionresult" => ObservationKind::ActionResult,
        "hoststate" => ObservationKind::HostState,
        "systemstate" => ObservationKind::SystemState,
        "conversationevent" => ObservationKind::ConversationEvent,
        _ => ObservationKind::SystemState,
    }
}

fn decode_observation_source(label: String) -> ObservationSource {
    match label.as_str() {
        "directuserstatement" => ObservationSource::DirectUserStatement,
        "toolresult" => ObservationSource::ToolResult,
        "platformevent" => ObservationSource::PlatformEvent,
        "systemstate" => ObservationSource::SystemState,
        "modelextraction" => ObservationSource::ModelExtraction,
        "derivedobservation" => ObservationSource::DerivedObservation,
        _ => ObservationSource::DerivedObservation,
    }
}

fn entity_kind_label(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Person => "person",
        EntityKind::Conversation => "conversation",
        EntityKind::Host => "host",
        EntityKind::Tool => "tool",
        EntityKind::Place => "place",
        EntityKind::Topic => "topic",
        EntityKind::Resource => "resource",
        EntityKind::ExternalService => "external_service",
        EntityKind::GoalContext => "goal_context",
        EntityKind::Unknown => "unknown",
    }
}

fn decode_entity_kind(label: String) -> EntityKind {
    match label.as_str() {
        "person" => EntityKind::Person,
        "conversation" => EntityKind::Conversation,
        "host" => EntityKind::Host,
        "tool" => EntityKind::Tool,
        "place" => EntityKind::Place,
        "topic" => EntityKind::Topic,
        "resource" => EntityKind::Resource,
        "external_service" => EntityKind::ExternalService,
        "goal_context" => EntityKind::GoalContext,
        _ => EntityKind::Unknown,
    }
}

fn situation_kind_label(kind: SituationKind) -> &'static str {
    match kind {
        SituationKind::FutureEvent => "future_event",
        SituationKind::ToolTask => "tool_task",
        SituationKind::AgentTask => "agent_task",
        SituationKind::BuildTask => "build_task",
        SituationKind::ConversationState => "conversation_state",
        SituationKind::Unknown => "unknown",
    }
}

fn decode_situation_kind(label: String) -> SituationKind {
    match label.as_str() {
        "future_event" => SituationKind::FutureEvent,
        "tool_task" => SituationKind::ToolTask,
        "agent_task" => SituationKind::AgentTask,
        "build_task" => SituationKind::BuildTask,
        "conversation_state" => SituationKind::ConversationState,
        _ => SituationKind::Unknown,
    }
}

fn situation_state_label(state: SituationState) -> &'static str {
    match state {
        SituationState::Planned => "planned",
        SituationState::InProgress => "in_progress",
        SituationState::OutcomeUnknown => "outcome_unknown",
        SituationState::Completed => "completed",
        SituationState::Failed => "failed",
        SituationState::Expired => "expired",
        SituationState::Unknown => "unknown",
    }
}

fn decode_situation_state(label: String) -> SituationState {
    match label.as_str() {
        "planned" => SituationState::Planned,
        "in_progress" => SituationState::InProgress,
        "outcome_unknown" => SituationState::OutcomeUnknown,
        "completed" => SituationState::Completed,
        "failed" => SituationState::Failed,
        "expired" => SituationState::Expired,
        _ => SituationState::Unknown,
    }
}

fn hypothesis_status_label(status: HypothesisStatus) -> &'static str {
    match status {
        HypothesisStatus::Active => "active",
        HypothesisStatus::Supported => "supported",
        HypothesisStatus::Rejected => "rejected",
        HypothesisStatus::Superseded => "superseded",
        HypothesisStatus::Expired => "expired",
        HypothesisStatus::Unknown => "unknown",
    }
}

/// 与 [`hypothesis_status_label`] 成对：装载路径要按库里那个字符串还原状态，
/// 而不是一律当 Active（那会让已经判定过的假设在重启后"复活"）。
fn decode_hypothesis_status(label: &str) -> HypothesisStatus {
    match label {
        "active" => HypothesisStatus::Active,
        "supported" => HypothesisStatus::Supported,
        "rejected" => HypothesisStatus::Rejected,
        "superseded" => HypothesisStatus::Superseded,
        "expired" => HypothesisStatus::Expired,
        _ => HypothesisStatus::Unknown,
    }
}

fn scene_kind_label(kind: SocialSceneKind) -> &'static str {
    match kind {
        SocialSceneKind::DirectConversation => "direct_conversation",
        SocialSceneKind::GroupDiscussion => "group_discussion",
        SocialSceneKind::RapidGroupChat => "rapid_group_chat",
        SocialSceneKind::IdleGroup => "idle_group",
        SocialSceneKind::TaskConversation => "task_conversation",
        SocialSceneKind::Unknown => "unknown",
    }
}

fn decode_scene_kind(label: String) -> SocialSceneKind {
    match label.as_str() {
        "direct_conversation" => SocialSceneKind::DirectConversation,
        "group_discussion" => SocialSceneKind::GroupDiscussion,
        "rapid_group_chat" => SocialSceneKind::RapidGroupChat,
        "idle_group" => SocialSceneKind::IdleGroup,
        "task_conversation" => SocialSceneKind::TaskConversation,
        _ => SocialSceneKind::Unknown,
    }
}

fn uncertainty_type_label(kind: UncertaintyType) -> &'static str {
    match kind {
        UncertaintyType::StateUnknown => "state_unknown",
        UncertaintyType::TemporalUnknown => "temporal_unknown",
        UncertaintyType::SourceConflict => "source_conflict",
        UncertaintyType::StaleState => "stale_state",
        UncertaintyType::InsufficientEvidence => "insufficient_evidence",
        UncertaintyType::PredictionUncertain => "prediction_uncertain",
    }
}

fn pattern_kind_label(kind: yunxi_core::PatternKind) -> &'static str {
    match kind {
        yunxi_core::PatternKind::Tool => "tool",
        yunxi_core::PatternKind::Host => "host",
        yunxi_core::PatternKind::Environment => "environment",
        yunxi_core::PatternKind::User => "user",
        yunxi_core::PatternKind::Situation => "situation",
        yunxi_core::PatternKind::Unknown => "unknown",
    }
}

fn decode_pattern_kind(label: String) -> yunxi_core::PatternKind {
    match label.as_str() {
        "tool" => yunxi_core::PatternKind::Tool,
        "host" => yunxi_core::PatternKind::Host,
        "environment" => yunxi_core::PatternKind::Environment,
        "user" => yunxi_core::PatternKind::User,
        "situation" => yunxi_core::PatternKind::Situation,
        _ => yunxi_core::PatternKind::Unknown,
    }
}

fn causal_source_label(source: yunxi_core::CausalSource) -> &'static str {
    match source {
        yunxi_core::CausalSource::Seed => "seed",
        yunxi_core::CausalSource::ObservedRepeatedPattern => "observed_repeated_pattern",
        yunxi_core::CausalSource::ToolBehavior => "tool_behavior",
        yunxi_core::CausalSource::Reflection => "reflection",
        yunxi_core::CausalSource::DomainRule => "domain_rule",
    }
}

fn decode_causal_source(label: String) -> yunxi_core::CausalSource {
    match label.as_str() {
        "seed" => yunxi_core::CausalSource::Seed,
        "observed_repeated_pattern" => yunxi_core::CausalSource::ObservedRepeatedPattern,
        "tool_behavior" => yunxi_core::CausalSource::ToolBehavior,
        "reflection" => yunxi_core::CausalSource::Reflection,
        "domain_rule" => yunxi_core::CausalSource::DomainRule,
        _ => yunxi_core::CausalSource::ObservedRepeatedPattern,
    }
}

fn encode_causal_scope(scope: yunxi_core::CausalScope) -> (&'static str, Option<String>) {
    use yunxi_core::CausalScope;
    match scope {
        CausalScope::Global => ("global", None),
        CausalScope::ToolSpecific { tool } => ("tool_specific", Some(tool)),
        CausalScope::PersonSpecific { person_id } => {
            ("person_specific", Some(person_id.into_uuid().to_string()))
        }
        CausalScope::ConversationSpecific { conversation_id } => (
            "conversation_specific",
            Some(conversation_id.into_uuid().to_string()),
        ),
        CausalScope::HostSpecific { host } => ("host_specific", Some(host.as_str().to_owned())),
    }
}

fn decode_causal_scope(
    kind: String,
    scope_id: Option<String>,
) -> anyhow::Result<yunxi_core::CausalScope> {
    use yunxi_core::CausalScope;
    match (kind.as_str(), scope_id.as_deref()) {
        ("global", None) => Ok(CausalScope::Global),
        ("tool_specific", Some(tool)) => Ok(CausalScope::ToolSpecific {
            tool: tool.to_owned(),
        }),
        ("person_specific", Some(id)) => Ok(CausalScope::PersonSpecific {
            person_id: PersonId::from_uuid(uuid::Uuid::parse_str(id)?),
        }),
        ("conversation_specific", Some(id)) => Ok(CausalScope::ConversationSpecific {
            conversation_id: ConversationId::from_uuid(uuid::Uuid::parse_str(id)?),
        }),
        ("host_specific", Some(host)) => Ok(CausalScope::HostSpecific {
            host: yunxi_core::HostId::new(host.to_owned())?,
        }),
        _ => anyhow::bail!("无法解码 causal scope: {kind:?} {scope_id:?}"),
    }
}

fn decode_uncertainty_type(label: String) -> UncertaintyType {
    match label.as_str() {
        "state_unknown" => UncertaintyType::StateUnknown,
        "temporal_unknown" => UncertaintyType::TemporalUnknown,
        "source_conflict" => UncertaintyType::SourceConflict,
        "stale_state" => UncertaintyType::StaleState,
        "insufficient_evidence" => UncertaintyType::InsufficientEvidence,
        "prediction_uncertain" => UncertaintyType::PredictionUncertain,
        _ => UncertaintyType::StateUnknown,
    }
}

fn json_error(context: &'static str) -> impl Fn(serde_json::Error) -> anyhow::Error {
    move |error| anyhow::anyhow!("{context} JSON 解码失败: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person_observation(
        person: PersonId,
        content: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Observation {
        use yunxi_core::world_model::{ObservationDraft, ObservationPayload};
        let draft = ObservationDraft::new(
            WorldScope::Person { person_id: person },
            ObservationKind::SystemState,
            ObservationSource::SystemState,
            ObservationPayload::new(content, None::<&str>).expect("payload"),
            0.8,
            Some(3600),
        )
        .expect("draft");
        draft
            .build(
                yunxi_core::world_model::ObservationId::new(),
                yunxi_core::EventId::new(),
                now,
            )
            .expect("observation")
    }

    async fn person_observation_rows(pool: &PgPool, person: uuid::Uuid) -> i64 {
        sqlx_core::query_scalar::query_scalar(
            "SELECT COUNT(*) FROM yunxi_world_observations \
             WHERE scope_kind = 'person' AND scope_id = $1",
        )
        .bind(person)
        .fetch_one(pool)
        .await
        .expect("应统计观察行")
    }

    /// `save_world` 是**整表重写**（先 DELETE 全表、再按快照 INSERT），所以
    /// "删库里的行"这件事单独做是没有意义的：只要内存快照还在，下一次持久化就会
    /// 把删掉的行原样写回来。这条测试把该机制钉住，说明为什么擦除必须连带
    /// `restore_from_store()` 让内存态重新对齐（见
    /// `yunxi::erasure_tests::erasure_then_persist_does_not_resurrect_the_deleted_person`）。
    ///
    /// 如果哪天 `save_world` 改成不再整表重写，这条会失败——那时候擦除路径也
    /// 应当跟着重新评估，不要只改测试。
    /// 落盘与擦除必须互斥，而且落盘不该再占用建表迁移那把锁。
    ///
    /// 用"持锁 + 超时"来验证接线：另一条连接把快照锁拿在手里时，`save_world` 与
    /// 擦除路径都必须等；而建表锁被占住时，`save_world` 应当照常完成（它以前和
    /// 迁移共用同一把锁，于是每次落盘都会挡住迁移与热重载）。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_world_snapshot_and_erasure_share_one_lock_without_blocking_migrations() {
        // 这些用例共享世界模型那几张物理表：`save_world` 整表重写会擦掉别人的行。
        let _guard = crate::yunxi::db_test_serial();
        use sqlx_core::query_scalar::query_scalar;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = PostgresWorldModelStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");

                let person = PersonId::new();
                let now = chrono::Utc::now();
                let mut world = WorldModel::new();
                world
                    .observe(person_observation(person, "锁验证用的观察", now))
                    .expect("应写入观察");

                // 1) 别人握着建表迁移锁时，落盘照常完成。
                let mut migration = pool.begin().await.expect("应开启迁移事务");
                super::super::schema::lock(&mut migration)
                    .await
                    .expect("应取得建表锁");
                let saved = kovi::tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    store.save_world(&world),
                )
                .await;
                assert!(
                    matches!(saved, Ok(Ok(()))),
                    "落盘不该再和建表迁移共用一把锁: {saved:?}"
                );

                // 2) 别人握着快照锁时，落盘与擦除都必须等它释放。
                let mut holder = pool.begin().await.expect("应开启持锁事务");
                super::super::schema::lock_world_snapshot(&mut holder)
                    .await
                    .expect("应取得快照锁");

                let blocked_save = kovi::tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    store.save_world(&world),
                )
                .await;
                assert!(blocked_save.is_err(), "快照锁被占时落盘应当等待");

                let blocked_erase = kovi::tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    async {
                        let mut transaction = pool.begin().await.expect("应开启擦除事务");
                        super::super::schema::lock_world_snapshot(&mut transaction).await?;
                        anyhow::Ok(())
                    },
                )
                .await;
                assert!(blocked_erase.is_err(), "擦除路径必须取同一把快照锁");

                holder.commit().await.expect("应释放快照锁");
                // 释放之后两边都能继续。
                let after = kovi::tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    store.save_world(&world),
                )
                .await;
                assert!(matches!(after, Ok(Ok(()))), "锁释放后落盘应完成: {after:?}");
                let lock_free: bool = query_scalar(
                    "SELECT pg_try_advisory_xact_lock(hashtext('kovi-bot'), hashtext('yunxi-world-snapshot-v1'))",
                )
                .fetch_one(&pool)
                .await
                .expect("应能查询锁状态");
                // 注意：`pg_try_advisory_xact_lock` 在自动提交语句里随即释放，
                // 这里只确认键可用（返回 true 表示当前没有人在持锁）。
                assert!(lock_free, "快照锁应当已经释放");

                migration.commit().await.expect("应释放迁移锁");
            });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_save_world_is_a_full_rewrite_so_erasure_must_resync_the_runtime() {
        let _guard = crate::yunxi::db_test_serial();
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = PostgresWorldModelStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");

                let person = PersonId::new();
                let person_uuid = person.into_uuid();
                let now = chrono::Utc::now();
                let mut world = WorldModel::new();
                world
                    .observe(person_observation(person, "私聊里说过的内容", now))
                    .expect("应写入观察");

                // 运行中的世界状态已经落过盘。
                store.save_world(&world).await.expect("首次持久化");
                assert_eq!(person_observation_rows(&pool, person_uuid).await, 1);

                // 宿主执行数据删除：identity_store 在擦除事务里调这个方法。
                let mut transaction = pool.begin().await.expect("应开启事务");
                PostgresWorldModelStore::delete_person_domain_rows(
                    &mut transaction,
                    &[person_uuid],
                    &[],
                )
                .await
                .expect("擦除应成功");
                transaction.commit().await.expect("应提交");
                assert_eq!(
                    person_observation_rows(&pool, person_uuid).await,
                    0,
                    "擦除当下确实删掉了库里的行"
                );

                // 但持久化循环下一次 tick 的快照来自内存——只要那份没被清理，
                // 整表重写就会把它带回来。这正是宿主侧必须 restore 的原因。
                store.save_world(&world).await.expect("下一次持久化");
                assert_eq!(
                    person_observation_rows(&pool, person_uuid).await,
                    1,
                    "整表重写会把内存快照里的行原样写回：擦除必须让内存态重新对齐"
                );
            });
    }

    /// 假设的 `status` / `updated_at` / `version` 必须真的读回来。
    ///
    /// 装载路径此前用 `new` + `add_evidence` 重建：三列全部归零回到初始状态，
    /// 于是已经判定过（Supported / Refuted）的假设重启后"复活"成还在观察，
    /// 基于 `updated_at` 的 freshness 分级（喂着 prune_expired 与快照）也跟着偏移。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_hypothesis_status_and_version_survive_a_reload() {
        let _guard = crate::yunxi::db_test_serial();
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = PostgresWorldModelStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");

                let now = chrono::Utc::now();
                let observed_at = now - chrono::Duration::hours(2);
                let mut world = WorldModel::new();
                let mut hypothesis = Hypothesis::new(
                    yunxi_core::HypothesisId::new(),
                    yunxi_core::world_model::WorldProposition::new("重启后仍应记得已经判定过")
                        .expect("命题"),
                    WorldScope::Person {
                        person_id: PersonId::new(),
                    },
                    0.6,
                    observed_at,
                    None,
                )
                .expect("假设");
                // 判定成 Supported 需要至少一条支持证据（validate 会拦）。
                // Phase 6 起证据是一条**观察**，不是光秃秃一个 id：置信度要按证据
                // 自己的来源与把握修订，所以这里真的造一条观察出来。
                let payload = yunxi_core::world_model::ObservationPayload::new(
                    "重启后仍应记得已经判定过",
                    None::<&str>,
                )
                .expect("观察载荷");
                let observation = yunxi_core::world_model::ObservationDraft::new(
                    WorldScope::Person {
                        person_id: PersonId::new(),
                    },
                    yunxi_core::world_model::ObservationKind::MessageReceived,
                    yunxi_core::world_model::ObservationSource::DirectUserStatement,
                    payload,
                    0.9,
                    None,
                )
                .expect("观察草稿")
                .build(
                    yunxi_core::ObservationId::new(),
                    yunxi_core::EventId::new(),
                    now,
                )
                .expect("观察");
                hypothesis
                    .apply_observation(
                        &observation,
                        true,
                        yunxi_core::ConfidenceTuning::default(),
                        now,
                    )
                    .expect("证据");
                hypothesis
                    .resolve(HypothesisStatus::Supported, now)
                    .expect("判定");
                world
                    .upsert_hypothesis(hypothesis.clone())
                    .expect("写入世界");
                store.save_world(&world).await.expect("持久化");

                let loaded = store.load_world().await.expect("应能装载");
                assert!(loaded.report.is_complete(), "这条用例不该有坏行被跳过");
                let reloaded = loaded.world.expect("应有持久化状态");
                let stored = reloaded
                    .hypotheses()
                    .iter()
                    .find(|candidate| candidate.id() == hypothesis.id())
                    .expect("假设应当被装载回来");
                assert_eq!(
                    stored.status(),
                    HypothesisStatus::Supported,
                    "判定过的状态不该在重启后回到 Active"
                );
                assert_eq!(stored.version(), hypothesis.version(), "版本要读回来");
                assert_eq!(
                    stored.updated_at(),
                    hypothesis.updated_at(),
                    "updated_at 要读回来（freshness 分级用它）"
                );
                assert_eq!(stored.created_at(), hypothesis.created_at());
                assert_eq!(stored.evidence_for(), hypothesis.evidence_for());

                query("DELETE FROM yunxi_world_hypotheses WHERE id = $1")
                    .bind(hypothesis.id().into_uuid())
                    .execute(&pool)
                    .await
                    .expect("清理");
            });
    }

    /// 单行坏数据不能让**整份** `load_world` 失败，也不能被静默忽略。
    ///
    /// 旧行为是逐行 `?`：一行旧版本写下的超长正文就让整份装载返回 Err，宿主
    /// `restore_from_store` 的 fail-soft 分支只打日志、内存留空，下一条新观察置脏后
    /// `save_world` 七张表 `DELETE` + 全量重写，把世界历史清掉（评审 K1 残余）。
    /// 修法要求"跳过 + 计数 + 可见日志"，所以这条同时钉住 `Ok`（不整份中止）与
    /// `report.skipped_rows == 1`（不静默忽略），并确认好行照常装载。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_load_world_skips_a_bad_row_and_reports_it() {
        let _guard = crate::yunxi::db_test_serial();
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = PostgresWorldModelStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");

                let good = PersonId::new();
                let bad = PersonId::new();
                let now = chrono::Utc::now();
                let mut world = WorldModel::new();
                world
                    .observe(person_observation(good, "好行应当被装载回来", now))
                    .expect("应写入观察");
                store.save_world(&world).await.expect("持久化");

                // 直接写一行"当下校验过不了"的旧数据：`save_world` 先 validate 再整份
                // 写库，所以这种行只可能来自旧版本/手工迁移——正是要 fail-soft 的场景。
                let bad_id = uuid::Uuid::new_v4();
                let bad_content = "长".repeat(2_048);
                query(
                    "INSERT INTO yunxi_world_observations
                        (id, source_event_id, scope_kind, scope_id, kind, source,
                         content, facet, confidence, observed_at, expires_at, version)
                     VALUES ($1, $2, 'person', $3, 'systemstate', 'systemstate',
                             $4, NULL, 0.8, NOW(), NULL, 1)",
                )
                .bind(bad_id)
                .bind(uuid::Uuid::new_v4())
                .bind(bad.into_uuid())
                .bind(&bad_content)
                .execute(&pool)
                .await
                .expect("应写入坏行");

                let loaded = store
                    .load_world()
                    .await
                    .expect("一行坏数据不该让整份装载失败");
                assert_eq!(
                    loaded.report.skipped_rows, 1,
                    "坏行必须被跳过并计数（不能静默忽略）"
                );
                assert!(
                    !loaded.report.is_complete(),
                    "跳过了坏行就必须报告装载不完整"
                );
                let world = loaded.world.expect("好行还在，必须返回 Some");
                assert!(
                    world
                        .observations()
                        .iter()
                        .any(|observation| observation.scope()
                            == WorldScope::Person { person_id: good }),
                    "好行必须被装载回来"
                );
                assert!(
                    !world
                        .observations()
                        .iter()
                        .any(|observation| observation.scope()
                            == WorldScope::Person { person_id: bad }),
                    "坏行必须被跳过"
                );

                query("DELETE FROM yunxi_world_observations WHERE id = ANY($1)")
                    .bind(vec![bad_id])
                    .execute(&pool)
                    .await
                    .expect("清理坏行");
            });
    }

    /// `yunxi_world_situations.persons` 是 JSONB 数组。一次擦除收多个 person id 时，
    /// 语义必须是"包含其中**任意一个**"：旧的 `persons @> $2::jsonb`（"包含全部"）
    /// 要求同一行同时列出每一个 id，于是"只涉及其中一个人"的情境行一条都删不掉
    /// （评审 K2 里的多别名场景必然命中）。修法用 `?|` 配 text[]，这条把语义钉住。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_person_erasure_uses_any_person_semantics_for_situations() {
        let _guard = crate::yunxi::db_test_serial();
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = PostgresWorldModelStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");

                let first = PersonId::new();
                let second = PersonId::new();
                let unrelated = PersonId::new();
                let only_first = uuid::Uuid::new_v4();
                let both = uuid::Uuid::new_v4();
                let only_unrelated = uuid::Uuid::new_v4();
                for (situation_id, persons) in [
                    (only_first, vec![first]),
                    (both, vec![first, second]),
                    (only_unrelated, vec![unrelated]),
                ] {
                    query(
                        "INSERT INTO yunxi_world_situations
                            (id, kind, state, detail, conversation_id, persons,
                             participants, related_goals, related_open_loops,
                             confidence, started_at, updated_at, ended_at, version)
                         VALUES ($1, 'conversation_state', 'planned', NULL, NULL, $2,
                                 '[]', '[]', '[]', 0.8, NOW(), NOW(), NULL, 1)",
                    )
                    .bind(situation_id)
                    .bind(
                        serde_json::to_value(
                            persons
                                .iter()
                                .map(|person| person.into_uuid().to_string())
                                .collect::<Vec<_>>(),
                        )
                        .expect("persons 应能序列化"),
                    )
                    .execute(&pool)
                    .await
                    .expect("应写入情境");
                }

                let mut transaction = pool.begin().await.expect("应开启事务");
                let deleted = PostgresWorldModelStore::delete_person_domain_rows(
                    &mut transaction,
                    &[first.into_uuid(), second.into_uuid()],
                    &[],
                )
                .await
                .expect("擦除应成功");
                transaction.commit().await.expect("应提交");

                assert_eq!(
                    deleted, 2,
                    "只含其中一个人的情境行也必须被删：语义是\"包含任意一个\"而不是\"包含全部\""
                );
                let surviving = sqlx_core::query_scalar::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM yunxi_world_situations WHERE id = $1",
                )
                .bind(only_unrelated)
                .fetch_one(&pool)
                .await
                .expect("应统计情境行");
                assert_eq!(surviving, 1, "与擦除目标无关的情境行必须留着");

                query("DELETE FROM yunxi_world_situations WHERE id = ANY($1)")
                    .bind(vec![only_first, both, only_unrelated])
                    .execute(&pool)
                    .await
                    .expect("应清理情境行");
            });
    }

    #[test]
    fn scope_encoding_roundtrips() {
        let person = PersonId::new();
        let conversation = ConversationId::new();
        for scope in [
            WorldScope::Global,
            WorldScope::Person { person_id: person },
            WorldScope::Conversation {
                conversation_id: conversation,
            },
        ] {
            let (kind, id) = encode_scope(scope);
            assert_eq!(decode_scope(kind, id).expect("decodes"), scope);
        }
        assert!(decode_scope("bogus", None).is_err());
    }

    #[test]
    fn causal_scope_encoding_roundtrips() {
        let person = PersonId::new();
        let conversation = ConversationId::new();
        for scope in [
            yunxi_core::CausalScope::Global,
            yunxi_core::CausalScope::ToolSpecific {
                tool: "web_fetch".to_owned(),
            },
            yunxi_core::CausalScope::PersonSpecific { person_id: person },
            yunxi_core::CausalScope::ConversationSpecific {
                conversation_id: conversation,
            },
            yunxi_core::CausalScope::HostSpecific {
                host: yunxi_core::HostId::new("qq").expect("host"),
            },
        ] {
            let (kind, id) = encode_causal_scope(scope.clone());
            assert_eq!(
                decode_causal_scope(kind.to_owned(), id).expect("decodes"),
                scope
            );
        }
        assert!(decode_causal_scope("bogus".to_owned(), None).is_err());
    }

    #[test]
    fn enum_labels_decode_to_distinct_kinds() {
        for kind in [
            ObservationKind::MessageReceived,
            ObservationKind::ToolResult,
            ObservationKind::ActionResult,
            ObservationKind::HostState,
            ObservationKind::SystemState,
            ObservationKind::ConversationEvent,
        ] {
            assert_eq!(decode_observation_kind(enum_label(kind)), kind);
        }
        for kind in [
            EntityKind::Person,
            EntityKind::Conversation,
            EntityKind::Host,
            EntityKind::Tool,
            EntityKind::Place,
            EntityKind::Topic,
            EntityKind::Resource,
            EntityKind::ExternalService,
            EntityKind::GoalContext,
            EntityKind::Unknown,
        ] {
            assert_eq!(decode_entity_kind(entity_kind_label(kind).to_owned()), kind);
        }
        for state in [
            SituationState::Planned,
            SituationState::InProgress,
            SituationState::OutcomeUnknown,
            SituationState::Completed,
            SituationState::Failed,
            SituationState::Expired,
            SituationState::Unknown,
        ] {
            assert_eq!(
                decode_situation_state(situation_state_label(state).to_owned()),
                state
            );
        }
        for scene in [
            SocialSceneKind::DirectConversation,
            SocialSceneKind::GroupDiscussion,
            SocialSceneKind::RapidGroupChat,
            SocialSceneKind::IdleGroup,
            SocialSceneKind::TaskConversation,
            SocialSceneKind::Unknown,
        ] {
            assert_eq!(decode_scene_kind(scene_kind_label(scene).to_owned()), scene);
        }
        for status in [
            HypothesisStatus::Active,
            HypothesisStatus::Supported,
            HypothesisStatus::Rejected,
            HypothesisStatus::Superseded,
            HypothesisStatus::Expired,
            HypothesisStatus::Unknown,
        ] {
            assert_eq!(
                decode_hypothesis_status(hypothesis_status_label(status)),
                status
            );
        }
    }
}
