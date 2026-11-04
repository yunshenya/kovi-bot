//! surf 运行态的只读视图。
//!
//! 退役 legacy 之后，后台的「记忆」页读的是 `yunxi_*` 历史表（不再写入），而
//! 机器人**现在**的记忆在 `surf_memory_records`、花费在 `surf_token_daily`、
//! 发送失败在 `surf_audit_events`——三张表原先都没有后台读者。这里补一个
//! 只读汇总，让运维不必登录数据库就能判断"她现在的记忆卡与投递是否正常"。
//!
//! 每条查询独立降级：某张表还没迁移/缺权限时只记进 `errors`，不把整页打空。

use super::ApiError;
use axum::Json;
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_postgres::{PgPool, PgRow};
use tracing::warn;

/// 记忆卡列表最多回多少条（详情页/提示词里看全文，这里只做浏览）。
const MEMORY_LIMIT: i64 = 20;
/// 一条记忆在概览里最多显示多少字符。
const MEMORY_TEXT_CHARS: usize = 280;
/// 最近失败发送最多回多少条。
const FAILED_SEND_LIMIT: i64 = 10;

pub(crate) async fn state() -> Result<Json<Value>, ApiError> {
    let pool = crate::yunxi::database::pool_ref()
        .ok_or_else(|| ApiError::unavailable("PostgreSQL 连接池尚未初始化"))?;

    let mut errors: Vec<String> = Vec::new();
    let conversations = match conversations(pool).await {
        Ok(value) => value,
        Err(error) => {
            warn!("surf 会话汇总读取失败: {error}");
            errors.push(format!("conversations: {error}"));
            Value::Null
        }
    };
    let memory = match memory(pool).await {
        Ok(value) => value,
        Err(error) => {
            warn!("surf 记忆卡读取失败: {error}");
            errors.push(format!("memory: {error}"));
            Value::Null
        }
    };
    let deep = match deep_memory(pool).await {
        Ok(value) => value,
        Err(error) => {
            warn!("surf 深记忆读取失败: {error}");
            errors.push(format!("deep_memory: {error}"));
            Value::Null
        }
    };
    let usage = match usage(pool).await {
        Ok(value) => value,
        Err(error) => {
            warn!("surf 用量读取失败: {error}");
            errors.push(format!("usage: {error}"));
            Value::Null
        }
    };
    let sends = match failed_sends(pool).await {
        Ok(value) => value,
        Err(error) => {
            warn!("surf 发送失败读取失败: {error}");
            errors.push(format!("sends: {error}"));
            Value::Null
        }
    };

    Ok(Json(json!({
        "conversations": conversations,
        "memory": memory,
        "deep_memory": deep,
        "usage": usage,
        "sends": sends,
        "errors": errors,
    })))
}

async fn conversations(pool: &PgPool) -> Result<Value, sqlx_core::Error> {
    let row: PgRow = query(
        "SELECT count(*)::bigint AS total,
                count(*) FILTER (WHERE wake_suspended_until > NOW())::bigint AS suspended,
                count(*) FILTER (WHERE send_failure_streak > 0)::bigint AS failing,
                COALESCE(SUM(CASE WHEN jsonb_typeof(runtime->'heldOutbound') = 'array'
                                  THEN jsonb_array_length(runtime->'heldOutbound') ELSE 0 END), 0)::bigint AS held,
                COALESCE(SUM(CASE WHEN jsonb_typeof(runtime->'pendingWakeReasons') = 'array'
                                  THEN jsonb_array_length(runtime->'pendingWakeReasons') ELSE 0 END), 0)::bigint AS deferred
           FROM surf_conversations",
    )
    .fetch_one(pool)
    .await?;
    Ok(json!({
        "total": row.try_get::<i64, _>("total").unwrap_or(0),
        "suspended": row.try_get::<i64, _>("suspended").unwrap_or(0),
        "failing": row.try_get::<i64, _>("failing").unwrap_or(0),
        "held": row.try_get::<i64, _>("held").unwrap_or(0),
        "deferred": row.try_get::<i64, _>("deferred").unwrap_or(0),
    }))
}

async fn memory(pool: &PgPool) -> Result<Value, sqlx_core::Error> {
    let counts: PgRow = query(
        "SELECT count(*)::bigint AS total,
                count(*) FILTER (WHERE pinned)::bigint AS pinned
           FROM surf_memory_records",
    )
    .fetch_one(pool)
    .await?;
    let rows = query(
        "SELECT id, scope, text, importance, pinned, created_at::text AS created_at
           FROM surf_memory_records
          ORDER BY created_at DESC, id DESC
          LIMIT $1",
    )
    .bind(MEMORY_LIMIT)
    .fetch_all(pool)
    .await?;
    let recent: Vec<Value> = rows
        .iter()
        .map(|row| {
            let text = row.try_get::<String, _>("text").unwrap_or_default();
            json!({
                "id": row.try_get::<String, _>("id").unwrap_or_default(),
                "scope": row.try_get::<String, _>("scope").unwrap_or_default(),
                "text": truncate(&text, MEMORY_TEXT_CHARS),
                "importance": row.try_get::<i16, _>("importance").unwrap_or(0),
                "pinned": row.try_get::<bool, _>("pinned").unwrap_or(false),
                "created_at": row.try_get::<String, _>("created_at").unwrap_or_default(),
            })
        })
        .collect();
    Ok(json!({
        "total": counts.try_get::<i64, _>("total").unwrap_or(0),
        "pinned": counts.try_get::<i64, _>("pinned").unwrap_or(0),
        "recent": recent,
    }))
}

async fn deep_memory(pool: &PgPool) -> Result<Value, sqlx_core::Error> {
    let counts: PgRow = query(
        "SELECT (SELECT count(*) FROM surf_memory_facts)::bigint AS facts,
                (SELECT count(*) FROM surf_memory_facts WHERE mentions >= 2)::bigint AS reinforced,
                (SELECT count(*) FROM surf_style_cards)::bigint AS styles,
                (SELECT count(*) FROM surf_distill_checkpoints)::bigint AS scopes",
    )
    .fetch_one(pool)
    .await?;
    let rows = query(
        "SELECT text, kind, importance, mentions, last_seen_at::text AS last_seen_at
           FROM surf_memory_facts
          ORDER BY last_seen_at DESC
          LIMIT $1",
    )
    .bind(MEMORY_LIMIT)
    .fetch_all(pool)
    .await?;
    let recent: Vec<Value> = rows
        .iter()
        .map(|row| {
            let text = row.try_get::<String, _>("text").unwrap_or_default();
            json!({
                "text": truncate(&text, MEMORY_TEXT_CHARS),
                "kind": row.try_get::<String, _>("kind").unwrap_or_default(),
                "importance": row.try_get::<i16, _>("importance").unwrap_or(0),
                "mentions": row.try_get::<i32, _>("mentions").unwrap_or(0),
                "last_seen_at": row.try_get::<String, _>("last_seen_at").unwrap_or_default(),
            })
        })
        .collect();
    Ok(json!({
        "facts": counts.try_get::<i64, _>("facts").unwrap_or(0),
        "reinforced": counts.try_get::<i64, _>("reinforced").unwrap_or(0),
        "styles": counts.try_get::<i64, _>("styles").unwrap_or(0),
        "scopes": counts.try_get::<i64, _>("scopes").unwrap_or(0),
        "recent": recent,
    }))
}

async fn usage(pool: &PgPool) -> Result<Value, sqlx_core::Error> {
    // 与 metrics/token_guard 一致，用固定时区的"今天"，不跟随数据库/宿主时区。
    let today = Utc::now()
        .with_timezone(&chrono_tz::Asia::Shanghai)
        .date_naive();
    let from = today - ChronoDuration::days(6);
    let rows = query(
        "SELECT day::text AS day,
                COALESCE(SUM((payload->>'cost')::float8), 0)::float8 AS cost,
                COALESCE(SUM((payload->>'tokens')::float8), 0)::float8 AS tokens
           FROM surf_token_daily
          WHERE day >= $1
          GROUP BY day
          ORDER BY day DESC",
    )
    .bind(from)
    .fetch_all(pool)
    .await?;
    let today_key = today.to_string();
    let mut days = Vec::with_capacity(rows.len());
    let mut week_cost = 0.0_f64;
    let mut week_tokens = 0.0_f64;
    let mut today_cost = 0.0_f64;
    let mut today_tokens = 0.0_f64;
    for row in &rows {
        let day = row.try_get::<String, _>("day").unwrap_or_default();
        let cost = row.try_get::<f64, _>("cost").unwrap_or(0.0);
        let tokens = row.try_get::<f64, _>("tokens").unwrap_or(0.0);
        week_cost += cost;
        week_tokens += tokens;
        if day == today_key {
            today_cost = cost;
            today_tokens = tokens;
        }
        days.push(json!({"day": day, "cost": cost, "tokens": tokens}));
    }
    Ok(json!({
        "today": today_key,
        "days": days,
        "today_cost": today_cost,
        "today_tokens": today_tokens,
        "week_cost": week_cost,
        "week_tokens": week_tokens,
    }))
}

async fn failed_sends(pool: &PgPool) -> Result<Value, sqlx_core::Error> {
    let rows = query(
        "SELECT at::text AS at,
                COALESCE(payload->>'key', '') AS key,
                COALESCE(payload->>'detail', '') AS detail
           FROM surf_audit_events
          WHERE stream = 'sends' AND payload->>'status' = 'failed'
          ORDER BY id DESC
          LIMIT $1",
    )
    .bind(FAILED_SEND_LIMIT)
    .fetch_all(pool)
    .await?;
    let failed: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "at": row.try_get::<String, _>("at").unwrap_or_default(),
                "key": row.try_get::<String, _>("key").unwrap_or_default(),
                "detail": truncate(
                    &row.try_get::<String, _>("detail").unwrap_or_default(),
                    MEMORY_TEXT_CHARS,
                ),
            })
        })
        .collect();
    Ok(json!({"failed": failed}))
}

/// 按字符截断（JSON 里的 UTF-8 文本，不能按字节切）。
fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::truncate;

    #[test]
    fn truncate_counts_characters_not_bytes() {
        assert_eq!(truncate("小鲸鱼", 2), "小…");
        assert_eq!(truncate("abc", 5), "abc");
    }
}
