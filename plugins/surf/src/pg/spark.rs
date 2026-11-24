// SPDX-License-Identifier: GPL-3.0-only
//! 抖音续火花的运行状态（`surf_spark_runtime` 单行表）。
//!
//! 进程内那份是缓存，这张表是重启后的事实来源。`running` / `login_polling`
//! 这类「此刻正在做」的标记在重启后没有意义，[`load`] 会统一清掉——否则一个
//! 崩溃留下的 `running = true` 会让之后每一轮都以为自己还在跑。

use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_postgres::PgPool;

use crate::spark::{SparkLastResult, SparkRuntime};

type RuntimeRow = (
    String,
    f64,
    bool,
    f64,
    bool,
    Option<f64>,
    Option<String>,
    Option<bool>,
    Option<String>,
);

pub async fn load(pool: &PgPool) -> Result<SparkRuntime, sqlx_core::Error> {
    let row: Option<RuntimeRow> = query_as(
        "SELECT sent_date, retry_at, running, login_offered_at, login_polling,
                last_result_at, last_result_at_text, last_result_ok, last_result_summary
           FROM surf_spark_runtime
          WHERE id = 1",
    )
    .fetch_optional(pool)
    .await?;
    let Some((
        sent_date,
        retry_at,
        running,
        login_offered_at,
        login_polling,
        at,
        at_text,
        ok,
        summary,
    )) = row
    else {
        return Ok(SparkRuntime::default());
    };
    // 四列是一个整体：缺任何一列就当没有上次结果，不拼半条出来。
    let last_result = match (at, at_text, ok, summary) {
        (Some(at), Some(at_text), Some(ok), Some(summary)) => Some(SparkLastResult {
            at,
            at_text,
            ok,
            summary,
        }),
        _ => None,
    };
    Ok(SparkRuntime {
        sent_date,
        retry_at,
        running,
        login_offered_at,
        login_polling,
        last_result,
        ..Default::default()
    }
    .after_restart())
}

pub async fn store(pool: &PgPool, runtime: &SparkRuntime) -> Result<(), sqlx_core::Error> {
    let (at, at_text, ok, summary) = match &runtime.last_result {
        Some(result) => (
            Some(result.at),
            Some(result.at_text.as_str()),
            Some(result.ok),
            Some(result.summary.as_str()),
        ),
        None => (None, None, None, None),
    };
    query(
        "INSERT INTO surf_spark_runtime
             (id, sent_date, retry_at, running, login_offered_at, login_polling,
              last_result_at, last_result_at_text, last_result_ok, last_result_summary)
         VALUES (1, $1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (id) DO UPDATE SET
             sent_date = EXCLUDED.sent_date,
             retry_at = EXCLUDED.retry_at,
             running = EXCLUDED.running,
             login_offered_at = EXCLUDED.login_offered_at,
             login_polling = EXCLUDED.login_polling,
             last_result_at = EXCLUDED.last_result_at,
             last_result_at_text = EXCLUDED.last_result_at_text,
             last_result_ok = EXCLUDED.last_result_ok,
             last_result_summary = EXCLUDED.last_result_summary,
             updated_at = NOW()",
    )
    .bind(&runtime.sent_date)
    .bind(runtime.retry_at)
    .bind(runtime.running)
    .bind(runtime.login_offered_at)
    .bind(runtime.login_polling)
    .bind(at)
    .bind(at_text)
    .bind(ok)
    .bind(summary)
    .execute(pool)
    .await?;
    Ok(())
}
