use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;
use std::time::Duration;
use yunxi_core::{
    MINIMUM_DRIFT, PersonId, RelationNudge, RelationState, RelationStore, RelationStoreError,
    RelationStoreFuture, drift_relation_state, relation_half_lives,
};

/// 一个维度"按流逝时间朝 0 衰减"的 SQL 表达式，与 `drift_relation_state` 同一口径：
/// 同一个 `2^(-t/half_life)`，同样忽略死区内的抖动与时钟回拨。
///
/// 为什么要写进 SQL 而不是在 Rust 里算好再写：关系行只有一根 `updated_at` 时钟，
/// 而每一列各有自己的写者。一个只写自己那几列的写者如果把 `updated_at` 推到
/// `NOW()` 却不落别列的漂移，那些列攒下的衰减就被永久吞掉（`comfort` 的半衰期只有
/// 30 天，这是实打实的）。把漂移放进同一条 UPDATE 里，任何写者都不会丢别人的衰减。
///
/// **死区绑定成参数**（`dead_band_param`），值取自 Core 的 [`MINIMUM_DRIFT`]：写死
/// `INTERVAL '60 seconds'` 就等于把"读路径与写路径同一个数"这条保证复制成了两份
/// （审计 A11）。
///
/// 只插值 `'static` 的列名、表限定符与占位符名，没有任何请求数据进入 SQL 文本。
fn decay_sql(
    column: &'static str,
    half_life_param: &'static str,
    qualifier: &'static str,
    dead_band_param: &'static str,
) -> String {
    format!(
        "CASE WHEN NOW() - {qualifier}.updated_at < make_interval(secs => {dead_band_param}) \
         THEN {qualifier}.{column} \
         ELSE LEAST(1.0, GREATEST(-1.0, {qualifier}.{column} * power(0.5::float8, \
              (EXTRACT(EPOCH FROM (NOW() - {qualifier}.updated_at))::float8) / {half_life_param}))) END"
    )
}

/// 把一个"朝 `target` 混合 `rate`"的拉拽写进 SQL；未提供时（绑定为 NULL）保持衰减
/// 后的值不变。
///
/// 用 `COALESCE(目标, 当前值)` 让"这条通道这次不碰这一列"退化成恒等操作，于是同一个
/// 语句模板能服务任意子集的更新，不必为每种组合写一条 SQL。
fn pull_sql(decayed: &str, target_param: &'static str, rate_param: &'static str) -> String {
    format!(
        "LEAST(1.0, GREATEST(-1.0, ({decayed}) + \
         (COALESCE({target_param}::float8, ({decayed})) - ({decayed})) \
         * COALESCE({rate_param}::float8, 0.0)))"
    )
}

fn row_to_relation(
    row: &sqlx_postgres::PgRow,
    person_id: PersonId,
) -> Result<RelationState, RelationStoreError> {
    Ok(RelationState {
        person_id,
        familiarity: row
            .try_get::<f64, _>("familiarity")
            .map_err(RelationStoreError::storage)? as f32,
        affinity: row
            .try_get::<f64, _>("affinity")
            .map_err(RelationStoreError::storage)? as f32,
        trust: row
            .try_get::<f64, _>("trust")
            .map_err(RelationStoreError::storage)? as f32,
        comfort: row
            .try_get::<f64, _>("comfort")
            .map_err(RelationStoreError::storage)? as f32,
        tension: row
            .try_get::<f64, _>("tension")
            .map_err(RelationStoreError::storage)? as f32,
    })
}

#[derive(Debug, Clone)]
pub(crate) struct PostgresRelationStore {
    pool: PgPool,
}

impl PostgresRelationStore {
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_relations (
                person_id UUID PRIMARY KEY REFERENCES yunxi_persons(id) ON DELETE CASCADE,
                familiarity DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (familiarity BETWEEN -1 AND 1),
                affinity DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (affinity BETWEEN -1 AND 1),
                trust DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (trust BETWEEN -1 AND 1),
                comfort DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (comfort BETWEEN -1 AND 1),
                tension DOUBLE PRECISION NOT NULL DEFAULT 0 CHECK (tension BETWEEN -1 AND 1),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Bootstrap a canonical row from legacy state without racing with or
    /// replacing a Core-owned evolution that already exists.
    /// 把一条相处证据记进关系：张力按同一刻度累积，好感与信任按同一条证据的
    /// 方向移动。
    ///
    /// 为什么是"一条语句 + 拉拽"而不是"读出来改好再写回去"：关系行只有一根
    /// `updated_at` 时钟，而每一列各有自己的写者。整行回写会把别列在别处攒下的
    /// 变化（以及它们的漂移）一起抹掉——2026-09-14 的张力事故就是这么来的。
    /// 这里把漂移与本列的拉拽放进**同一条 UPDATE**，于是：
    ///
    /// - 本列的变化相对**库里的当前值**计算，并发写者不会互相覆盖；
    /// - 别列的漂移在同一条语句里落地，谁都不会吞掉别人的衰减。
    ///
    /// 行不存在时返回 `Ok(None)`（调用方只记日志）——证据不该凭空造一条关系行，
    /// 建档是 `seed_if_absent` 与回合回写的事。
    pub(crate) async fn nudge(
        &self,
        person_id: PersonId,
        nudge: RelationNudge,
    ) -> Result<Option<RelationState>, RelationStoreError> {
        if !nudge.validate() {
            return Err(RelationStoreError::InvalidState);
        }
        if nudge.is_empty() {
            return self.get(person_id).await;
        }
        // 每一列的 SET 表达式都**直接引用被更新的那一行**（`target.`），不要先用
        // CTE/自连接把旧值算成一张派生表再 `SET col = decayed.col`。
        //
        // 为什么：`UPDATE ... FROM` 的自连接版本会先把旧值扫成派生行，取行锁发生在
        // 那之后。并发提交后 Postgres 的 EPQ 会重新读目标行的**新**版本并重算 SET
        // 表达式，但派生表里那一份旧值不会被重算——于是整行（五列 + `updated_at`）
        // 按旧快照写回，把并发写者刚提交的值覆盖掉。直接引用目标行时，EPQ 重算的
        // 就是新版本，本列的拉拽相对**库里的当前值**计算（这正是这个函数存在的理由，
        // 见上面的文档注释）。
        let familiarity = decay_sql("familiarity", "$8", "target", "$13");
        let comfort = decay_sql("comfort", "$9", "target", "$13");
        let affinity = pull_sql(&decay_sql("affinity", "$10", "target", "$13"), "$2", "$3");
        let trust = pull_sql(&decay_sql("trust", "$11", "target", "$13"), "$4", "$5");
        let tension = pull_sql(&decay_sql("tension", "$12", "target", "$13"), "$6", "$7");
        let sql = format!(
            "UPDATE yunxi_relations AS target SET
                 familiarity = {familiarity},
                 comfort = {comfort},
                 affinity = {affinity},
                 trust = {trust},
                 tension = {tension},
                 updated_at = NOW()
             WHERE target.person_id = $1
             RETURNING target.familiarity, target.affinity, target.trust,
                       target.comfort, target.tension",
            familiarity = familiarity,
            comfort = comfort,
            affinity = affinity,
            trust = trust,
            tension = tension,
        );
        let (affinity_target, affinity_rate) = pull_params(nudge.affinity);
        let (trust_target, trust_rate) = pull_params(nudge.trust);
        let (tension_target, tension_rate) = pull_params(nudge.tension);
        let row = query(&sql)
            .bind(person_id.into_uuid())
            .bind(affinity_target)
            .bind(affinity_rate)
            .bind(trust_target)
            .bind(trust_rate)
            .bind(tension_target)
            .bind(tension_rate)
            .bind(relation_half_lives::FAMILIARITY_SECONDS)
            .bind(relation_half_lives::COMFORT_SECONDS)
            .bind(relation_half_lives::AFFINITY_SECONDS)
            .bind(relation_half_lives::TRUST_SECONDS)
            .bind(relation_half_lives::TENSION_SECONDS)
            .bind(MINIMUM_DRIFT.as_secs_f64())
            .fetch_optional(&self.pool)
            .await
            .map_err(RelationStoreError::storage)?;
        row.as_ref()
            .map(|row| row_to_relation(row, person_id))
            .transpose()
    }
}

fn pull_params(pull: Option<yunxi_core::RelationPull>) -> (Option<f64>, Option<f64>) {
    match pull {
        Some(pull) => (Some(f64::from(pull.target)), Some(f64::from(pull.rate))),
        None => (None, None),
    }
}

impl RelationStore for PostgresRelationStore {
    fn nudge<'a>(
        &'a self,
        person_id: PersonId,
        nudge: RelationNudge,
    ) -> RelationStoreFuture<'a, Option<RelationState>> {
        Box::pin(async move { PostgresRelationStore::nudge(self, person_id, nudge).await })
    }

    fn get<'a>(&'a self, person_id: PersonId) -> RelationStoreFuture<'a, Option<RelationState>> {
        Box::pin(async move {
            let row = query(
                "SELECT familiarity, affinity, trust, comfort, tension, updated_at
                 FROM yunxi_relations WHERE person_id = $1",
            )
            .bind(person_id.into_uuid())
            .fetch_optional(&self.pool)
            .await
            .map_err(RelationStoreError::storage)?;
            let Some(row) = row else {
                return Ok(None);
            };
            let stored_state = RelationState {
                person_id,
                familiarity: row
                    .try_get::<f64, _>("familiarity")
                    .map_err(RelationStoreError::storage)? as f32,
                affinity: row
                    .try_get::<f64, _>("affinity")
                    .map_err(RelationStoreError::storage)? as f32,
                trust: row
                    .try_get::<f64, _>("trust")
                    .map_err(RelationStoreError::storage)? as f32,
                comfort: row
                    .try_get::<f64, _>("comfort")
                    .map_err(RelationStoreError::storage)? as f32,
                tension: row
                    .try_get::<f64, _>("tension")
                    .map_err(RelationStoreError::storage)? as f32,
            };
            stored_state.validate().map_err(|error| {
                RelationStoreError::storage(std::io::Error::other(error.to_string()))
            })?;
            let updated_at = row
                .try_get::<DateTime<Utc>, _>("updated_at")
                .map_err(RelationStoreError::storage)?;
            let state =
                drift_relation_state(stored_state, elapsed_for_drift(updated_at, Utc::now()));
            Ok(Some(state))
        })
    }

    /// 写回"这个人跟她处得怎么样"里**属于这一轮结构演化**的两维：
    /// `familiarity`（这次互动本身让她更熟悉对方）与 `comfort`（这次互动的相处口径）。
    ///
    /// **另外三维不在这条路径里写。** `tension` / `affinity` / `trust` 是相处证据的
    /// 量，只有 delta 通道（[`PostgresRelationStore::nudge`]）能改。原因是一次线上
    /// 事故：Core 每回合收尾会用**回合开始时的快照**整行回写关系，而相处证据是在回合
    /// 进行中到账的——证据写 0.0256，回合收尾写回 0，静默门控因此永远越不了线
    /// （2026-09-14）。同一个坑对好感与信任一样成立，所以三者一起交给 delta 通道。
    ///
    /// 这条 UPDATE 同时把三维的漂移落到库里：它们各自还有自己的写者，而
    /// `updated_at` 是共享的，不在这里落漂移就等于把它们的衰减抹掉。
    ///
    /// 返回值是**库里当前的真实值**（`RETURNING`），不是入参里那份快照，免得调用方
    /// 拿着过期值再写一遍。
    fn set<'a>(&'a self, state: RelationState) -> RelationStoreFuture<'a, RelationState> {
        Box::pin(async move {
            state
                .validate()
                .map_err(|_| RelationStoreError::InvalidState)?;
            let affinity = decay_sql("affinity", "$6", "r", "$10");
            let trust = decay_sql("trust", "$7", "r", "$10");
            let tension = decay_sql("tension", "$8", "r", "$10");
            let sql = format!(
                "INSERT INTO yunxi_relations AS r
                    (person_id, familiarity, affinity, trust, comfort, tension)
                 VALUES ($1, $2, $3, $4, $5, $9)
                 ON CONFLICT (person_id) DO UPDATE SET
                    familiarity = EXCLUDED.familiarity,
                    comfort = EXCLUDED.comfort,
                    affinity = {affinity},
                    trust = {trust},
                    tension = {tension},
                    updated_at = NOW()
                 RETURNING familiarity, affinity, trust, comfort, tension",
                affinity = affinity,
                trust = trust,
                tension = tension,
            );
            let row = query(&sql)
                .bind(state.person_id.into_uuid())
                .bind(f64::from(state.familiarity))
                .bind(f64::from(state.affinity))
                .bind(f64::from(state.trust))
                .bind(f64::from(state.comfort))
                .bind(relation_half_lives::AFFINITY_SECONDS)
                .bind(relation_half_lives::TRUST_SECONDS)
                .bind(relation_half_lives::TENSION_SECONDS)
                .bind(f64::from(state.tension))
                .bind(MINIMUM_DRIFT.as_secs_f64())
                .fetch_one(&self.pool)
                .await
                .map_err(RelationStoreError::storage)?;
            row_to_relation(&row, state.person_id)
        })
    }
}

fn elapsed_for_drift(updated_at: DateTime<Utc>, now: DateTime<Utc>) -> Duration {
    let Ok(elapsed) = now.signed_duration_since(updated_at).to_std() else {
        return Duration::ZERO;
    };
    if elapsed < MINIMUM_DRIFT {
        Duration::ZERO
    } else {
        elapsed
    }
}
