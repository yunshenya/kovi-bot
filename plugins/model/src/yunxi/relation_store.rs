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
    pub(crate) async fn seed_if_absent(
        &self,
        state: RelationState,
    ) -> Result<bool, RelationStoreError> {
        state
            .validate()
            .map_err(|_| RelationStoreError::InvalidState)?;
        let result = query(
            "INSERT INTO yunxi_relations
                (person_id, familiarity, affinity, trust, comfort, tension)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (person_id) DO NOTHING",
        )
        .bind(state.person_id.into_uuid())
        .bind(f64::from(state.familiarity))
        .bind(f64::from(state.affinity))
        .bind(f64::from(state.trust))
        .bind(f64::from(state.comfort))
        .bind(f64::from(state.tension))
        .execute(&self.pool)
        .await
        .map_err(RelationStoreError::storage)?;
        Ok(result.rows_affected() == 1)
    }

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

#[cfg(test)]
mod tests {
    use super::{PostgresRelationStore, decay_sql, elapsed_for_drift};
    use crate::yunxi::identity_store::PostgresIdentityStore;
    use chrono::{Duration as ChronoDuration, Utc};
    use sqlx_core::query::query;
    use sqlx_core::query_scalar::query_scalar;
    use sqlx_postgres::PgPoolOptions;
    use yunxi_core::{MINIMUM_DRIFT, PersonId, RelationState, RelationStore};

    /// 死区必须是**绑定的参数**，不能是 SQL 里的字面量（审计 A11）。
    ///
    /// 这条钉的是"同一个数只写一份"：Rust 读路径用 `MINIMUM_DRIFT`，SQL 写路径也绑它。
    /// 写死 `INTERVAL '60 seconds'` 时两边看着一致，改一处就分叉，而分叉的表现是
    /// 库里衰减过、读出来又衰减一次的静默偏差。
    #[test]
    fn relation_decay_sql_binds_the_core_dead_band_instead_of_restating_it() {
        assert_eq!(MINIMUM_DRIFT, std::time::Duration::from_secs(60));
        let sql = decay_sql("affinity", "$2", "r", "$13");
        assert!(sql.contains("make_interval(secs => $13)"), "{sql}");
        assert!(
            !sql.contains("INTERVAL"),
            "死区不能写死在 SQL 文本里（要么绑参数，要么由 Core 生成）：{sql}"
        );
        // 半衰期同样只能是占位符：数值本身归 Core（`relation_half_lives`）。
        assert!(sql.contains("/ $2"), "{sql}");
    }

    #[test]
    fn relation_drift_elapsed_ignores_clock_skew_and_subminute_jitter() {
        let now = Utc::now();
        assert_eq!(
            elapsed_for_drift(now + ChronoDuration::hours(1), now),
            std::time::Duration::ZERO
        );
        assert_eq!(
            elapsed_for_drift(now - ChronoDuration::seconds(59), now),
            std::time::Duration::ZERO
        );
        assert_eq!(
            elapsed_for_drift(now - ChronoDuration::seconds(61), now),
            std::time::Duration::from_secs(61)
        );
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_relation_store_reads_optional_state() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                PostgresIdentityStore::new(pool.clone())
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresRelationStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize relation schema");

                let person_id = PersonId::new();
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create isolated person");

                assert_eq!(
                    store
                        .get(person_id)
                        .await
                        .expect("should read missing relation"),
                    None
                );

                let bootstrap = RelationState {
                    person_id,
                    familiarity: 0.1,
                    affinity: 0.2,
                    trust: 0.3,
                    comfort: 0.4,
                    tension: 0.0,
                };
                assert!(
                    store
                        .seed_if_absent(bootstrap)
                        .await
                        .expect("first legacy seed should insert")
                );
                assert_eq!(
                    store
                        .get(person_id)
                        .await
                        .expect("bootstrap should be readable"),
                    Some(bootstrap)
                );

                let expected = RelationState {
                    person_id,
                    familiarity: 0.25,
                    affinity: 0.5,
                    trust: -0.25,
                    comfort: 0.75,
                    tension: -0.5,
                };
                // `set` 只写它自己那两维（familiarity / comfort）：入参里的
                // affinity / trust / tension 是回合开始时的快照，写进去就会覆盖掉
                // 回合期间到账的相处证据（2026-09-14 事故，好感与信任同形）。
                let persisted = store.set(expected).await.expect("should persist relation");
                assert_eq!(persisted.familiarity, expected.familiarity);
                assert_eq!(persisted.comfort, expected.comfort);
                assert_eq!(
                    persisted.affinity, bootstrap.affinity,
                    "整行回写不得改动好感（快照里写 0.5 也不行）"
                );
                assert_eq!(
                    persisted.trust, bootstrap.trust,
                    "整行回写不得改动信任（快照里写 -0.25 也不行）"
                );
                assert_eq!(
                    persisted.tension, bootstrap.tension,
                    "整行回写不得改动张力（快照里写 -0.5 也不行）"
                );
                let after_writeback = store
                    .get(person_id)
                    .await
                    .expect("should reload relation")
                    .expect("relation exists");
                assert_eq!(after_writeback.familiarity, expected.familiarity);
                assert_eq!(after_writeback.comfort, expected.comfort);
                assert_eq!(after_writeback.affinity, bootstrap.affinity);
                assert_eq!(after_writeback.trust, bootstrap.trust);
                assert_eq!(after_writeback.tension, bootstrap.tension);

                // 相处证据的 delta 通道：一条 0.15 强度的不友好同时推高张力、压低
                // 好感与信任，且三者的位移都相对**库里的当前值**计算。
                let hostile = yunxi_core::relation_evidence_nudge(0.15);
                let nudged = RelationStore::nudge(&store, person_id, hostile)
                    .await
                    .expect("should nudge relation")
                    .expect("relation exists");
                // 张力混合率 0.2：0 时一条 0.15 强度的证据给出 0.2×0.15 = 0.03。
                assert!(
                    (nudged.tension - 0.2 * 0.15).abs() < 1e-6,
                    "首条证据应当按 (1-tension)×0.2×强度 累积：{}",
                    nudged.tension
                );
                assert!(
                    nudged.affinity < bootstrap.affinity,
                    "不友好必须压低好感：{} -> {}",
                    bootstrap.affinity,
                    nudged.affinity
                );
                assert!(nudged.trust < bootstrap.trust);
                assert_eq!(
                    store
                        .get(person_id)
                        .await
                        .expect("should reload relation")
                        .expect("relation exists"),
                    nudged,
                    "delta 通道的写入必须落库"
                );

                // 反方向：善意同时降温、抬高好感与信任。
                let warm = yunxi_core::relation_evidence_nudge(-0.5);
                let warmed = store
                    .nudge(person_id, warm)
                    .await
                    .expect("should nudge relation")
                    .expect("relation exists");
                assert!(warmed.tension < nudged.tension, "善意必须降温");
                assert!(
                    warmed.affinity > nudged.affinity,
                    "善意必须抬高好感：{} -> {}",
                    nudged.affinity,
                    warmed.affinity
                );
                assert!(warmed.trust > nudged.trust);

                // 紧跟一次整行回写：证据（张力/好感/信任）一个都不许被抹掉。
                let after_evidence_writeback = store
                    .set(RelationState {
                        tension: 0.0,
                        affinity: 0.0,
                        trust: 0.0,
                        ..expected
                    })
                    .await
                    .expect("should persist relation");
                assert_eq!(after_evidence_writeback.tension, warmed.tension);
                assert_eq!(after_evidence_writeback.affinity, warmed.affinity);
                assert_eq!(after_evidence_writeback.trust, warmed.trust);

                let legacy_seed = RelationState {
                    person_id,
                    familiarity: 1.0,
                    affinity: -1.0,
                    trust: 1.0,
                    comfort: -1.0,
                    tension: 1.0,
                };
                assert!(
                    !store
                        .seed_if_absent(legacy_seed)
                        .await
                        .expect("legacy seed should be accepted")
                );
                // legacy 建档只能补空行，不能改动证据通道写下的任何一列。
                let current = RelationState {
                    tension: after_evidence_writeback.tension,
                    affinity: after_evidence_writeback.affinity,
                    trust: after_evidence_writeback.trust,
                    ..expected
                };
                assert_eq!(
                    store
                        .get(person_id)
                        .await
                        .expect("legacy seed must preserve Core relation"),
                    Some(current)
                );

                query(
                    "UPDATE yunxi_relations
                     SET updated_at = NOW() - INTERVAL '365 days'
                     WHERE person_id = $1",
                )
                .bind(person_id.into_uuid())
                .execute(&pool)
                .await
                .expect("should age stored relation state");
                let drifted = store
                    .get(person_id)
                    .await
                    .expect("should apply elapsed relation drift")
                    .expect("relation should still exist");
                assert_eq!(drifted.person_id, person_id);
                assert!(drifted.familiarity.abs() < expected.familiarity.abs());
                assert!(drifted.affinity.abs() < current.affinity.abs());
                assert!(drifted.trust.abs() < current.trust.abs());
                assert!(drifted.comfort.abs() < expected.comfort.abs());
                assert!(drifted.tension.abs() < current.tension.abs());
                drifted
                    .validate()
                    .expect("drifted relation should be valid");

                // **漂移不会被别的写者吞掉。** 把行的时钟拨老一年，然后让证据通道
                // 记一条：它必须把别列的漂移一起落库，而不是只写自己那一列再顺手把
                // `updated_at` 推到 NOW() —— `comfort` 的半衰期只有 30 天，被吞掉的
                // 衰减是实打实的。
                query(
                    "UPDATE yunxi_relations
                     SET updated_at = NOW() - INTERVAL '365 days'
                     WHERE person_id = $1",
                )
                .bind(person_id.into_uuid())
                .execute(&pool)
                .await
                .expect("should age stored relation state again");
                let aged = store
                    .get(person_id)
                    .await
                    .expect("should apply elapsed relation drift")
                    .expect("relation should still exist");
                let after_nudge = store
                    .nudge(person_id, yunxi_core::relation_evidence_nudge(0.1))
                    .await
                    .expect("should nudge relation")
                    .expect("relation exists");
                // 一年之后 familiarity（半年半衰期）、affinity（一年）、comfort（30 天）
                // 都应当已经明显回落，而不是原封不动地停在旧值上。
                assert!(
                    after_nudge.familiarity < expected.familiarity,
                    "证据通道必须把别列的漂移一起落库：familiarity {} 未衰减",
                    after_nudge.familiarity
                );
                assert!(after_nudge.comfort < expected.comfort);
                assert!(after_nudge.comfort < after_evidence_writeback.comfort);
                assert!(
                    after_nudge.affinity < aged.affinity.max(current.affinity),
                    "好感也应当在同一条语句里落地漂移"
                );

                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean up isolated person");
            });
    }

    /// 死区在 SQL 那一侧也要按 Core 的 `MINIMUM_DRIFT` 生效（审计 A11）。
    ///
    /// 这条钉的是**边界本身**，不是"有没有漂移"：30 秒必须一点不减（死区），61 秒必须
    /// 已经开始减（出了死区）。把死区写死成 0 或换个数，两次断言里必有一次红。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_relation_nudge_honours_the_core_drift_dead_band() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                PostgresIdentityStore::new(pool.clone())
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = PostgresRelationStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize relation schema");
                let person_id = PersonId::new();
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create isolated person");
                let seeded = RelationState {
                    person_id,
                    familiarity: 0.5,
                    affinity: 0.5,
                    trust: 0.5,
                    comfort: 0.4,
                    tension: 0.0,
                };
                store
                    .seed_if_absent(seeded)
                    .await
                    .expect("should seed the relation row");

                let age = |seconds: i64| {
                    let pool = pool.clone();
                    async move {
                        query(
                            "UPDATE yunxi_relations
                             SET updated_at = NOW() - make_interval(secs => $2::float8)
                             WHERE person_id = $1",
                        )
                        .bind(person_id.into_uuid())
                        .bind(seconds as f64)
                        .execute(&pool)
                        .await
                        .expect("should age the stored relation");
                    }
                };

                // 死区内：`comfort`（半衰期 30 天）一点都不能减。
                age(30).await;
                let inside = store
                    .nudge(person_id, yunxi_core::relation_evidence_nudge(0.1))
                    .await
                    .expect("should nudge relation")
                    .expect("relation exists");
                assert_eq!(
                    inside.comfort, seeded.comfort,
                    "死区内的抖动不许衰减：{} != {}",
                    inside.comfort, seeded.comfort
                );

                // 出死区：同一条语句里必须开始落地漂移（30 天半衰期，1 分钟的变化很小，
                // 但不是零）。
                age(61).await;
                let outside = store
                    .nudge(person_id, yunxi_core::relation_evidence_nudge(0.1))
                    .await
                    .expect("should nudge relation")
                    .expect("relation exists");
                assert!(
                    outside.comfort < seeded.comfort,
                    "出了死区必须衰减：{} 未小于 {}",
                    outside.comfort,
                    seeded.comfort
                );
                assert!(
                    outside.comfort > seeded.comfort * 0.9999,
                    "一分钟的衰减不该是可见的量级：{}",
                    outside.comfort
                );

                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean up isolated person");
            });
    }

    /// `nudge` 的每一条 SET 表达式都必须读**被更新的那一行**，不能先把旧值算成
    /// 派生表（CTE / 自连接）再整行写回。
    ///
    /// 这条用真实并发复现丢更新：先占住行锁，让 `nudge` 的 UPDATE 排在锁上，再由
    /// 持锁方提交一个新值。`nudge` 拿到锁之后必须基于**新值**继续拉拽。
    /// 用自连接 CTE 的版本会按阻塞前的旧快照写回，于是这里的断言会红。
    ///
    /// 判据是"SET 表达式在 EPQ 之后被重算"这条 Postgres 语义，所以它不能只靠单线程
    /// 往返来测——那正是这个 bug 能潜伏至今的原因。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_relation_nudge_sees_a_commit_that_landed_while_it_waited_for_the_lock() {
        use std::sync::Arc;

        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                PostgresIdentityStore::new(pool.clone())
                    .initialize_schema()
                    .await
                    .expect("should initialize identity schema");
                let store = Arc::new(PostgresRelationStore::new(pool.clone()));
                store
                    .initialize_schema()
                    .await
                    .expect("should initialize relation schema");
                let person_id = PersonId::new();
                query("INSERT INTO yunxi_persons (id) VALUES ($1)")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should create isolated person");
                store
                    .seed_if_absent(RelationState {
                        person_id,
                        familiarity: 0.5,
                        affinity: 0.2,
                        trust: 0.5,
                        comfort: 0.4,
                        tension: 0.0,
                    })
                    .await
                    .expect("should seed the relation row");
                // 留在漂移死区内，让本例只观察"拉拽相对哪个当前值算"。
                query(
                    "UPDATE yunxi_relations
                     SET updated_at = NOW() - make_interval(secs => 30::float8)
                     WHERE person_id = $1",
                )
                .bind(person_id.into_uuid())
                .execute(&pool)
                .await
                .expect("should age the stored relation");

                // 持锁方用单独一条连接，避免和 `nudge` 抢池里的同一条。
                let mut holder = pool.acquire().await.expect("should acquire a connection");
                query("BEGIN")
                    .execute(&mut *holder)
                    .await
                    .expect("should open the lock holder transaction");
                query("SELECT affinity FROM yunxi_relations WHERE person_id = $1 FOR UPDATE")
                    .bind(person_id.into_uuid())
                    .fetch_one(&mut *holder)
                    .await
                    .expect("should hold the row lock");

                let nudging = {
                    let store = Arc::clone(&store);
                    kovi::tokio::spawn(async move {
                        // 只碰 affinity：目标 1.0、速率 0.5。
                        RelationStore::nudge(
                            store.as_ref(),
                            person_id,
                            yunxi_core::RelationNudge {
                                tension: None,
                                affinity: Some(yunxi_core::RelationPull::new(1.0, 0.5)),
                                trust: None,
                            },
                        )
                        .await
                    })
                };

                // 等到 `nudge` 的 UPDATE 真的排在行锁上，再放行——不能用固定 sleep 猜。
                //
                // 判据故意不看 `pg_stat_activity.query`：那一列被 `track_activity_query_size`
                // 截断（默认 1024 字节），长语句里想匹配的片段可能在截断点之后，于是这条
                // 等待永远看不见（实测过：自连接 CTE 版本就是这样漏掉的）。本例里只有
                // `nudge` 一个后端可能在等锁，所以"同库有后端在 Lock 上等"就是它。
                let mut waiting = false;
                for _ in 0..200 {
                    let count: i64 = query_scalar(
                        "SELECT COUNT(*) FROM pg_stat_activity
                         WHERE datname = current_database()
                           AND pid <> pg_backend_pid()
                           AND wait_event_type = 'Lock'",
                    )
                    .fetch_one(&pool)
                    .await
                    .expect("should read pg_stat_activity");
                    if count > 0 {
                        waiting = true;
                        break;
                    }
                    kovi::tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                assert!(
                    waiting,
                    "nudge 没有在行锁上等待，本例复现不出并发，判据失效"
                );

                // 持锁方提交一个新值：0.2 → 0.9。
                query("UPDATE yunxi_relations SET affinity = 0.9 WHERE person_id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&mut *holder)
                    .await
                    .expect("should commit a newer affinity");
                query("COMMIT")
                    .execute(&mut *holder)
                    .await
                    .expect("should release the row lock");

                let nudged = nudging
                    .await
                    .expect("nudge task should not panic")
                    .expect("should nudge relation")
                    .expect("relation exists");

                // 基于 0.9 拉向 1.0：0.9 + (1.0 - 0.9) * 0.5 = 0.95。
                // 基于阻塞前的 0.2 会得到 0.6 —— 那就是被这条测试抓到的丢更新。
                assert!(
                    (nudged.affinity - 0.95).abs() < 1e-4,
                    "nudge 必须基于持锁方刚提交的新值：得到 {}，应为 0.95（0.6 表示按旧快照写回）",
                    nudged.affinity
                );

                query("DELETE FROM yunxi_persons WHERE id = $1")
                    .bind(person_id.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("should clean up isolated person");
            });
    }
}
