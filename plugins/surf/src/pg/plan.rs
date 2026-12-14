// SPDX-License-Identifier: GPL-3.0-only
//! 她自己的一份安排（`surf_plans`）。
//!
//! 所有未结束的安排和日程覆盖都要恢复。只有终态历史限制为最近 1000 条。
//!
//! 读坏一行只告警、跳过：一条脏数据不该让整个后台 tick 起不来。

use chrono::{DateTime, Utc};
use sqlx_core::row::Row;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_core::types::Json;
use sqlx_postgres::PgPool;

use crate::js::Val;
use crate::plan;

/// 列顺序与 [`load`] / [`store`] 的绑定一一对应。
const COLUMNS: &str = "id, key, source, kind, title, goal, done_when, verify, due_at, \
                       repeat_kind, repeat_hhmm, status, attempts, last_error, last_result, \
                       payload, created_at, updated_at, started_at, finished_at";

fn ms_to_dt(ms: f64) -> Option<DateTime<Utc>> {
    if !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    DateTime::<Utc>::from_timestamp_millis(ms as i64)
}

fn known_status(status: &str) -> bool {
    matches!(
        status,
        plan::STATUS_PLANNED
            | plan::STATUS_RUNNING
            | plan::STATUS_VERIFYING
            | plan::STATUS_DONE
            | plan::STATUS_FAILED
            | plan::STATUS_BLOCKED
            | plan::STATUS_CANCELLED
            | plan::STATUS_PAUSED
    )
}

pub async fn load(pool: &PgPool) -> Result<Vec<Val>, sqlx_core::Error> {
    // 只拼接编译期列名，其余参数均通过 bind 传递。
    let sql = format!(
        "SELECT {COLUMNS} FROM surf_plans WHERE kind = $1 OR status <> ALL($2)
         UNION ALL
         (SELECT {COLUMNS} FROM surf_plans WHERE kind <> $1 AND status = ANY($2)
          ORDER BY updated_at DESC, id LIMIT 1000)
         ORDER BY updated_at DESC, id"
    );
    let rows = sqlx_core::query::query(AssertSqlSafe(sql))
        .bind(plan::KIND_ROUTINE)
        .bind(
            &[
                plan::STATUS_DONE,
                plan::STATUS_CANCELLED,
                plan::STATUS_FAILED,
            ][..],
        )
        .fetch_all(pool)
        .await?;
    let mut plans = Vec::with_capacity(rows.len());
    for row in rows {
        let status: String = row.try_get("status")?;
        if !known_status(&status) {
            tracing::warn!("surf: 忽略未知状态的安排 status={status}");
            continue;
        }
        let id: String = row.try_get("id")?;
        let due: DateTime<Utc> = row.try_get("due_at")?;
        let created: DateTime<Utc> = row.try_get("created_at")?;
        let updated: DateTime<Utc> = row.try_get("updated_at")?;
        let started: Option<DateTime<Utc>> = row.try_get("started_at")?;
        let finished: Option<DateTime<Utc>> = row.try_get("finished_at")?;
        let payload: Json<serde_json::Value> = row.try_get("payload")?;
        plans.push(
            Val::obj()
                .with("id", id)
                .with("key", row.try_get::<String, _>("key")?)
                .with("source", row.try_get::<String, _>("source")?)
                .with("kind", row.try_get::<String, _>("kind")?)
                .with("title", row.try_get::<String, _>("title")?)
                .with("goal", row.try_get::<String, _>("goal")?)
                .with("doneWhen", row.try_get::<String, _>("done_when")?)
                .with("verify", row.try_get::<String, _>("verify")?)
                .with("dueAt", due.timestamp_millis() as f64)
                .with("repeatKind", row.try_get::<String, _>("repeat_kind")?)
                .with("repeatHhmm", row.try_get::<String, _>("repeat_hhmm")?)
                .with("status", status)
                .with("attempts", f64::from(row.try_get::<i32, _>("attempts")?))
                .with("lastError", row.try_get::<String, _>("last_error")?)
                .with("lastResult", row.try_get::<String, _>("last_result")?)
                .with("payload", Val::from_json(&payload.0))
                .with("createdAt", created.timestamp_millis() as f64)
                .with("updatedAt", updated.timestamp_millis() as f64)
                .with(
                    "startedAt",
                    started.map_or(0.0, |at| at.timestamp_millis() as f64),
                )
                .with(
                    "finishedAt",
                    finished.map_or(0.0, |at| at.timestamp_millis() as f64),
                ),
        );
    }
    Ok(plans)
}

pub async fn store(pool: &PgPool, plans: &[Val]) -> Result<(), sqlx_core::Error> {
    // 调度器只在整批落库后才执行。后面的行写失败时，不能单独留下 running。
    let mut tx = pool.begin().await?;
    for plan in plans {
        let id = plan.get("id").to_string_or_empty();
        if id.is_empty() {
            continue;
        }
        let due = ms_to_dt(plan.get("dueAt").to_number()).unwrap_or(DateTime::<Utc>::MIN_UTC);
        let created = ms_to_dt(plan.get("createdAt").to_number()).unwrap_or(due);
        let updated = ms_to_dt(plan.get("updatedAt").to_number()).unwrap_or(due);
        let started = ms_to_dt(plan.get("startedAt").to_number());
        let finished = ms_to_dt(plan.get("finishedAt").to_number());
        let payload = plan.get("payload").to_json();
        let payload = if payload.is_object() {
            payload
        } else {
            serde_json::json!({})
        };
        sqlx_core::query::query(
            "INSERT INTO surf_plans (id, key, source, kind, title, goal, done_when, verify, \
                 due_at, repeat_kind, repeat_hhmm, status, attempts, last_error, last_result, \
                 payload, created_at, updated_at, started_at, finished_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                 $16, $17, $18, $19, $20) \
             ON CONFLICT (id) DO UPDATE SET \
                 key = EXCLUDED.key, source = EXCLUDED.source, kind = EXCLUDED.kind, \
                 title = EXCLUDED.title, goal = EXCLUDED.goal, done_when = EXCLUDED.done_when, \
                 verify = EXCLUDED.verify, due_at = EXCLUDED.due_at, \
                 repeat_kind = EXCLUDED.repeat_kind, repeat_hhmm = EXCLUDED.repeat_hhmm, \
                 status = EXCLUDED.status, attempts = EXCLUDED.attempts, \
                 last_error = EXCLUDED.last_error, last_result = EXCLUDED.last_result, \
                 payload = EXCLUDED.payload, updated_at = EXCLUDED.updated_at, \
                 started_at = EXCLUDED.started_at, finished_at = EXCLUDED.finished_at",
        )
        .bind(&id)
        .bind(plan.get("key").to_string_or_empty())
        .bind(plan.get("source").to_string_or_empty())
        .bind(plan.get("kind").to_string_or_empty())
        .bind(plan.get("title").to_string_or_empty())
        .bind(plan.get("goal").to_string_or_empty())
        .bind(plan.get("doneWhen").to_string_or_empty())
        .bind(plan.get("verify").to_string_or_empty())
        .bind(due)
        .bind(plan.get("repeatKind").to_string_or_empty())
        .bind(plan.get("repeatHhmm").to_string_or_empty())
        .bind(plan.get("status").to_string_or_empty())
        .bind(plan.get("attempts").to_number() as i32)
        .bind(plan.get("lastError").to_string_or_empty())
        .bind(plan.get("lastResult").to_string_or_empty())
        .bind(Json(payload))
        .bind(created)
        .bind(updated)
        .bind(started)
        .bind(finished)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_timestamp_means_absent_not_the_epoch() {
        assert!(ms_to_dt(0.0).is_none());
        assert!(ms_to_dt(-1.0).is_none());
        assert!(ms_to_dt(f64::NAN).is_none());
        assert!(ms_to_dt(1_700_000_000_000.0).is_some());
    }

    #[test]
    fn unknown_status_is_not_written_into_the_host_state() {
        assert!(known_status(plan::STATUS_PLANNED));
        assert!(known_status(plan::STATUS_BLOCKED));
        assert!(!known_status("whatever"));
    }
}
