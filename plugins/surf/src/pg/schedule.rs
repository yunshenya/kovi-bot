// SPDX-License-Identifier: GPL-3.0-only
//! 定时任务的运行时覆盖（`surf_task_overrides`）。
//!
//! 每个任务最多一行；缺行等于「全部沿用配置」。名单存 JSONB（和 surf 其它
//! 形状一样用 `Json<T>` 绑定）：这里不需要按名单查询，但类型化绑定比手拼
//! 字符串少一层编解码。读坏一行只告警、不拖垮启动——坏名单按「没覆盖」处理，
//! 沿用配置比静默不发更安全。

use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_core::types::Json;
use sqlx_postgres::PgPool;

use crate::schedule::{ScheduleBook, TaskOverride, is_task};

type OverrideRow = (String, String, f64, Option<Json<Vec<String>>>, String, f64);

pub async fn load(pool: &PgPool) -> Result<ScheduleBook, sqlx_core::Error> {
    let rows: Vec<OverrideRow> = query_as(
        "SELECT task, daily_hhmm, next_at, targets, skip_date, paused_until
           FROM surf_task_overrides",
    )
    .fetch_all(pool)
    .await?;
    let mut book = ScheduleBook::default();
    for (task, daily_hhmm, next_at, targets, skip_date, paused_until) in rows {
        if !is_task(&task) {
            tracing::warn!("surf: 忽略未知定时任务覆盖 task={task}");
            continue;
        }
        book.tasks.insert(
            task,
            TaskOverride {
                daily_hhmm,
                next_at,
                targets: targets.map(|Json(list)| list),
                skip_date,
                paused_until,
            },
        );
    }
    Ok(book)
}

pub async fn store(pool: &PgPool, book: &ScheduleBook) -> Result<(), sqlx_core::Error> {
    for (task, item) in &book.tasks {
        if !is_task(task) {
            continue;
        }
        let targets = item.targets.clone().map(Json);
        query(
            "INSERT INTO surf_task_overrides
                 (task, daily_hhmm, next_at, targets, skip_date, paused_until)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (task) DO UPDATE SET
                 daily_hhmm = EXCLUDED.daily_hhmm,
                 next_at = EXCLUDED.next_at,
                 targets = EXCLUDED.targets,
                 skip_date = EXCLUDED.skip_date,
                 paused_until = EXCLUDED.paused_until,
                 updated_at = NOW()",
        )
        .bind(task)
        .bind(&item.daily_hhmm)
        .bind(item.next_at)
        .bind(targets)
        .bind(&item.skip_date)
        .bind(item.paused_until)
        .execute(pool)
        .await?;
    }
    Ok(())
}
