// SPDX-License-Identifier: GPL-3.0-only
//! 深记忆的 PostgreSQL 读写：事实、表达卡、蒸馏进度。
//!
//! 读一次装进 `Host` 的进程内缓存；写入由蒸馏回写调用。查询永远带
//! `character_id`，作用域由 `scope_key` 精确匹配，不跨群/跨私聊。

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx_core::executor::Executor;
use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::types::Json;
use sqlx_postgres::{PgPool, Postgres};

use crate::deep_memory::{
    Evidence, FactKind, MemoryFact, StyleCard, SubjectKind, dedupe_key, timestamp,
};

type FactRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    i16,
    i16,
    Json<serde_json::Value>,
    DateTime<Utc>,
    DateTime<Utc>,
    i32,
);

type StyleRow = (
    String,
    String,
    String,
    String,
    Json<serde_json::Value>,
    i32,
    DateTime<Utc>,
);

/// 一次装入的深记忆。
#[derive(Clone, Debug, Default)]
pub struct DeepMemory {
    pub facts: HashMap<String, Vec<MemoryFact>>,
    pub styles: Vec<StyleCard>,
    pub checkpoints: HashMap<String, i64>,
}

/// 载入一个角色的全部深记忆（上限 4000 条事实 / 500 张表达卡）。
pub async fn load(pool: &PgPool, character: &str) -> Result<DeepMemory, sqlx_core::Error> {
    let fact_rows: Vec<FactRow> = query_as(
        "SELECT scope_key, id, subject_kind, subject_id, kind, text, importance, confidence, evidence, first_seen_at, last_seen_at, mentions
           FROM surf_memory_facts
          WHERE character_id = $1
          ORDER BY last_seen_at DESC
          LIMIT 4000",
    )
    .bind(character)
    .fetch_all(pool)
    .await?;

    let mut facts: HashMap<String, Vec<MemoryFact>> = HashMap::new();
    for (
        scope_key,
        id,
        subject_kind,
        subject_id,
        kind,
        text,
        importance,
        confidence,
        evidence,
        first_seen_at,
        last_seen_at,
        mentions,
    ) in fact_rows
    {
        let Some(subject_kind) = SubjectKind::parse(&subject_kind) else {
            continue;
        };
        let Some(kind) = FactKind::parse(&kind) else {
            continue;
        };
        let evidence: Vec<Evidence> = serde_json::from_value(evidence.0).unwrap_or_default();
        facts
            .entry(scope_key.clone())
            .or_default()
            .push(MemoryFact {
                id,
                scope_key,
                subject_kind,
                subject_id,
                kind,
                text,
                importance: u8::try_from(importance).unwrap_or(3).clamp(1, 5),
                confidence: u8::try_from(confidence).unwrap_or(3).clamp(1, 5),
                evidence,
                first_seen_at: first_seen_at.timestamp_millis() as f64,
                last_seen_at: last_seen_at.timestamp_millis() as f64,
                mentions: u32::try_from(mentions).unwrap_or(1).max(1),
            });
    }

    let styles = load_styles(pool, character, None).await?;

    let checkpoint_rows: Vec<(String, i64)> = query_as(
        "SELECT scope_key, through_seq FROM surf_distill_checkpoints WHERE character_id = $1",
    )
    .bind(character)
    .fetch_all(pool)
    .await?;

    Ok(DeepMemory {
        facts,
        styles,
        checkpoints: checkpoint_rows.into_iter().collect(),
    })
}

/// 老版本按「情境 + 短语」分行。读取时只合并同群同说法，保留原有行和 id。
pub(super) async fn load_styles(
    executor: impl Executor<'_, Database = Postgres>,
    character: &str,
    scope: Option<&str>,
) -> Result<Vec<StyleCard>, sqlx_core::Error> {
    let rows: Vec<StyleRow> = query_as(
        "SELECT id, scope_key, situation, style, evidence, mentions, last_seen_at
           FROM surf_style_cards
          WHERE character_id = $1 AND ($2::text IS NULL OR scope_key = $2)
          ORDER BY last_seen_at DESC, id
          LIMIT CASE WHEN $2::text IS NULL THEN 500 END",
    )
    .bind(character)
    .bind(scope)
    .fetch_all(executor)
    .await?;
    let mut cards = Vec::<StyleCard>::new();
    let mut indices = HashMap::<_, usize>::new();
    for (id, scope_key, situation, style, evidence, _, last_seen_at) in rows {
        let key = (scope_key.clone(), dedupe_key(&style, "style"));
        let index = *indices.entry(key).or_insert_with(|| {
            cards.push(StyleCard {
                id,
                scope_key,
                situation: situation.clone(),
                style: style.clone(),
                evidence: Vec::new(),
                mentions: 1,
                last_seen_at: last_seen_at.timestamp_millis() as f64,
            });
            cards.len() - 1
        });
        let source = crate::deep_memory::NewStyle {
            situation,
            style,
            evidence: serde_json::from_value(evidence.0).unwrap_or_default(),
        };
        cards[index].reinforce(&source, last_seen_at.timestamp_millis() as f64);
    }
    Ok(cards)
}

fn evidence_json(fact: &MemoryFact) -> serde_json::Value {
    serde_json::to_value(&fact.evidence).unwrap_or_else(|_| serde_json::json!([]))
}

/// 新事实插入。返回数据库里真正的 id：遇到同作用域同正文的旧行时沿用旧 id。
pub async fn insert_fact(
    executor: impl Executor<'_, Database = Postgres>,
    character: &str,
    fact: &MemoryFact,
) -> Result<String, sqlx_core::Error> {
    query_scalar(
        "INSERT INTO surf_memory_facts
            (character_id, id, scope_key, subject_kind, subject_id, kind, text, importance,
             confidence, evidence, first_seen_at, last_seen_at, mentions, dedupe_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (character_id, scope_key, dedupe_key) DO UPDATE SET
             importance = GREATEST(surf_memory_facts.importance, EXCLUDED.importance),
             confidence = GREATEST(surf_memory_facts.confidence, EXCLUDED.confidence),
             evidence = EXCLUDED.evidence,
             last_seen_at = EXCLUDED.last_seen_at,
             mentions = surf_memory_facts.mentions + 1
         RETURNING id",
    )
    .bind(character)
    .bind(&fact.id)
    .bind(&fact.scope_key)
    .bind(fact.subject_kind.as_str())
    .bind(&fact.subject_id)
    .bind(fact.kind.as_str())
    .bind(&fact.text)
    .bind(i16::from(fact.importance))
    .bind(i16::from(fact.confidence))
    .bind(Json(evidence_json(fact)))
    .bind(timestamp(fact.first_seen_at))
    .bind(timestamp(fact.last_seen_at))
    .bind(i32::try_from(fact.mentions).unwrap_or(1))
    .bind(dedupe_key(
        &fact.text,
        &format!("{}:{}", fact.subject_kind.as_str(), fact.subject_id),
    ))
    .fetch_one(executor)
    .await
}

/// 已有事实强化。
pub async fn update_fact(
    executor: impl Executor<'_, Database = Postgres>,
    character: &str,
    fact: &MemoryFact,
) -> Result<bool, sqlx_core::Error> {
    let result = query(
        "UPDATE surf_memory_facts
            SET text = $3, kind = $4, importance = $5, confidence = $6, evidence = $7,
                last_seen_at = $8, mentions = $9
          WHERE character_id = $1 AND id = $2",
    )
    .bind(character)
    .bind(&fact.id)
    .bind(&fact.text)
    .bind(fact.kind.as_str())
    .bind(i16::from(fact.importance))
    .bind(i16::from(fact.confidence))
    .bind(Json(evidence_json(fact)))
    .bind(timestamp(fact.last_seen_at))
    .bind(i32::try_from(fact.mentions).unwrap_or(1))
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// 表达卡插入或强化。返回数据库里真正的 id。
pub async fn upsert_style(
    executor: impl Executor<'_, Database = Postgres>,
    character: &str,
    card: &StyleCard,
) -> Result<String, sqlx_core::Error> {
    query_scalar(
        "INSERT INTO surf_style_cards
            (character_id, id, scope_key, situation, style, evidence, mentions, last_seen_at, dedupe_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8,
             COALESCE((SELECT dedupe_key FROM surf_style_cards
                       WHERE character_id = $1 AND id = $2 AND scope_key = $3), $9))
         ON CONFLICT (character_id, scope_key, dedupe_key) DO UPDATE SET
             situation = EXCLUDED.situation,
             evidence = EXCLUDED.evidence,
             mentions = EXCLUDED.mentions,
             last_seen_at = EXCLUDED.last_seen_at
         RETURNING id",
    )
    .bind(character)
    .bind(&card.id)
    .bind(&card.scope_key)
    .bind(&card.situation)
    .bind(&card.style)
    .bind(Json(
        serde_json::to_value(&card.evidence).unwrap_or_else(|_| serde_json::json!([])),
    ))
    .bind(i32::try_from(card.mentions).unwrap_or(1))
    .bind(timestamp(card.last_seen_at))
    .bind(dedupe_key(&card.style, "style"))
    .fetch_one(executor)
    .await
}

/// 序号下界只增不减。重置后旧消息的序号不再复用。
pub async fn save_checkpoint(
    executor: impl Executor<'_, Database = Postgres>,
    character: &str,
    scope_key: &str,
    through_seq: i64,
) -> Result<(), sqlx_core::Error> {
    advance_checkpoint(executor, character, scope_key, through_seq, through_seq).await?;
    Ok(())
}

/// 与事实和表达卡放在同一事务中。用窗口起点检查重叠，避免并发或重放时
/// 同一批证据被强化两次。返回 false 时不能继续处理这个窗口。
pub(super) async fn advance_checkpoint(
    executor: impl Executor<'_, Database = Postgres>,
    character: &str,
    scope_key: &str,
    first_seq: i64,
    through_seq: i64,
) -> Result<bool, sqlx_core::Error> {
    let change = query(
        "INSERT INTO surf_distill_checkpoints (character_id, scope_key, through_seq, updated_at)
         VALUES ($1, $2, $3, NOW())
         ON CONFLICT (character_id, scope_key) DO UPDATE SET
             through_seq = EXCLUDED.through_seq,
             updated_at = NOW()
         WHERE surf_distill_checkpoints.through_seq < $4",
    )
    .bind(character)
    .bind(scope_key)
    .bind(through_seq)
    .bind(first_seq)
    .execute(executor)
    .await?;
    Ok(change.rows_affected() == 1)
}

/// 后台每分钟跑一次：某会话最近一小时是否已经蒸馏过。
#[must_use]
pub fn due(last_at: f64, now: f64) -> bool {
    last_at <= 0.0 || now - last_at >= 5.0 * 60.0 * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_waits_five_minutes() {
        assert!(due(0.0, 1.0));
        assert!(!due(1_000.0, 1_000.0 + 60_000.0));
        assert!(due(1_000.0, 1_000.0 + 5.0 * 60.0 * 1000.0));
    }
}
