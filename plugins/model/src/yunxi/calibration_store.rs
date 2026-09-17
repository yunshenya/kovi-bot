//! 校准账本的落库实现（Core 的 [`yunxi_core::CalibrationStore`] 端口）。
//!
//! 这张表存的是"她最近在哪些工具/领域上不准"：置信度、命中/落空计数、以及
//! 最近一次修订的完整读数。**语义全部归 Core**（见 `calibration.rs`），这里只
//! 做两件事：整份读出来、整份写回去。
//!
//! # 为什么是整份写回
//!
//! 账本最大 `CalibrationTuning::max_scopes`（默认 256）条，而它一次复盘拍最多
//! 落一次库。整份写回让"库里那一份 = Core 内存里那一份"成为一个不需要证明的
//! 事实——按行做增量写要额外维护"哪几条变过"，那是第二套状态，也是第二处会
//! 漂开的地方。
//!
//! 一次写入是一个事务：先删后插，全程拿着 [`owner_lock::lock_calibration`]，
//! 所以另一个进程读到的要么是旧的一份、要么是新的一份，不会是两半拼起来的。

use super::owner_lock;
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use yunxi_core::{
    CalibrationScope, CalibrationStore, CalibrationStoreError, CalibrationStoreFuture,
    ConfidenceRecord,
};

const CALIBRATION_TABLE: &str = "yunxi_calibration";

#[derive(Clone)]
pub(crate) struct PostgresCalibrationStore {
    pool: PgPool,
}

impl PostgresCalibrationStore {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(&format!(
            r#"CREATE TABLE IF NOT EXISTS {CALIBRATION_TABLE} (
                scope_level TEXT NOT NULL CHECK (scope_level IN ('tool', 'domain')),
                scope_name TEXT NOT NULL,
                confidence REAL NOT NULL CHECK (confidence BETWEEN 0 AND 1),
                hits INTEGER NOT NULL CHECK (hits >= 0),
                misses INTEGER NOT NULL CHECK (misses >= 0),
                updated_at TIMESTAMPTZ NOT NULL,
                last_revision JSONB,
                PRIMARY KEY (scope_level, scope_name)
            )"#
        ))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }
}

/// Core 的作用域 → 落库的两列。拼写表只有这一份（在 Core 里没有第二处
/// 需要它：scope 是纯内存键，落库只发生在这个适配器里）。
const fn scope_parts(scope: &CalibrationScope) -> (&'static str, &str) {
    match scope {
        CalibrationScope::Tool { name } => ("tool", name.as_str()),
        CalibrationScope::Domain { name } => ("domain", name.as_str()),
    }
}

fn scope_from_parts(level: &str, name: &str) -> Option<CalibrationScope> {
    match level {
        "tool" => Some(CalibrationScope::tool(name)),
        "domain" => Some(CalibrationScope::domain(name)),
        _ => None,
    }
}

fn storage(error: sqlx_core::error::Error) -> CalibrationStoreError {
    CalibrationStoreError::storage(error)
}

impl CalibrationStore for PostgresCalibrationStore {
    fn load(&self) -> CalibrationStoreFuture<'_, Vec<ConfidenceRecord>> {
        Box::pin(async move {
            let rows = query(&format!("SELECT * FROM {CALIBRATION_TABLE}"))
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?;
            let mut records = Vec::with_capacity(rows.len());
            for row in rows {
                use sqlx_core::row::Row;
                let level: String = row.try_get("scope_level").map_err(storage)?;
                let name: String = row.try_get("scope_name").map_err(storage)?;
                let Some(scope) = scope_from_parts(&level, &name) else {
                    // 认不出的作用域按"这一行不该在这里"处理：跳过它而不是让
                    // 整个账本读不出来——账本读不出来的代价是所有工具一起失忆。
                    kovi::log::warn!("Yunxi calibration row has an unknown scope level: {level}");
                    continue;
                };
                let revision: Option<serde_json::Value> =
                    row.try_get("last_revision").map_err(storage)?;
                let record = ConfidenceRecord::restore(
                    scope,
                    row.try_get("confidence").map_err(storage)?,
                    u32::try_from(row.try_get::<i32, _>("hits").map_err(storage)?.max(0))
                        .unwrap_or(u32::MAX),
                    u32::try_from(row.try_get::<i32, _>("misses").map_err(storage)?.max(0))
                        .unwrap_or(u32::MAX),
                    row.try_get("updated_at").map_err(storage)?,
                    revision
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(CalibrationStoreError::storage)?,
                )
                .map_err(CalibrationStoreError::from)?;
                records.push(record);
            }
            Ok(records)
        })
    }

    fn save(&self, records: &[ConfidenceRecord]) -> CalibrationStoreFuture<'_, ()> {
        let records = records.to_vec();
        Box::pin(async move {
            let mut transaction = self.pool.begin().await.map_err(storage)?;
            owner_lock::lock_calibration(&mut transaction)
                .await
                .map_err(storage)?;
            query(&format!("DELETE FROM {CALIBRATION_TABLE}"))
                .execute(&mut *transaction)
                .await
                .map_err(storage)?;
            for record in &records {
                let (level, name) = scope_parts(record.scope());
                let revision = record
                    .last_revision()
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(CalibrationStoreError::storage)?;
                query(&format!(
                    r#"INSERT INTO {CALIBRATION_TABLE}
                       (scope_level, scope_name, confidence, hits, misses, updated_at, last_revision)
                       VALUES ($1, $2, $3, $4, $5, $6, $7)"#
                ))
                .bind(level)
                .bind(name)
                .bind(record.stored_confidence())
                .bind(i32::try_from(record.hits()).unwrap_or(i32::MAX))
                .bind(i32::try_from(record.misses()).unwrap_or(i32::MAX))
                .bind(record.updated_at())
                .bind(revision)
                .execute(&mut *transaction)
                .await
                .map_err(storage)?;
            }
            transaction.commit().await.map_err(storage)?;
            Ok(())
        })
    }
}
