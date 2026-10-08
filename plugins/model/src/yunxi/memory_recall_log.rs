//! 召回事件账本：这一轮**召回了哪些记忆、名次与分量如何**。
//!
//! # 为什么必须有它（`metrics` 替代不了）
//!
//! 1. **学习型 reranker 没有训练数据。** 它的标签是"被召回且被引用 vs 被召回但没用"，
//!    而今天的 `record_recall` 只累加一个 token 计数（`memory_store.rs`），
//!    查询、名次、各分量、策略版本**一个都没留下**——等于没有训练集。
//! 2. **"回忆即强化"必须能被证伪。** 这条假设要有"假如没有这次召回会怎样"的对照记录，
//!    没有逐条记录，它只能永远停在假设上。
//! 3. **离线评估要 `policy_version`。** 没有它，一条记录出自哪套检索策略都说不清，
//!    IPS / 双稳健估计就无从谈起。
//!
//! # 三条纪律
//!
//! - **只追加、可删除**：外键 `ON DELETE CASCADE` 指向 `yunxi_memories`，
//!   用户删记忆时记录随之消失——删除屏障靠库，不靠人记得清。
//! - **best-effort**：写失败只 WARN，绝不因为记账让召回整条链路失败。
//! - **有保留期**：维护轮按 `recall_log_retention_days` 清理，避免无界增长。

use chrono::{DateTime, Duration, Utc};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use std::fmt::Write as _;
use uuid::Uuid;

/// 表名。审计与手工排查都会用到，集中一处。
pub(super) const TABLE: &str = "yunxi_memory_recalls";

/// 每条记录都带的分量列（头部参数之外的按行参数）。
const ROW_PARAMS: usize = 8;
/// 头部参数个数：时间 / 作用域两项 / 查询 / 策略版本 / 候选池 / 地板 / 查询信息量。
const HEAD_PARAMS: usize = 8;

/// 建表语句。**引用 `yunxi_memories` 并级联删除**，所以它必须在记忆表之后执行。
pub(super) fn ddl() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS {TABLE} (
            id              BIGSERIAL PRIMARY KEY,
            occurred_at     TIMESTAMPTZ NOT NULL,
            scope_kind      TEXT NOT NULL,
            scope_id        UUID,
            query_text      TEXT NOT NULL,
            policy_version  TEXT NOT NULL,
            pool_size       INTEGER NOT NULL CHECK (pool_size >= 0),
            rank            INTEGER NOT NULL CHECK (rank >= 0),
            lexical         INTEGER NOT NULL CHECK (lexical >= 0),
            semantic_millis INTEGER NOT NULL,
            importance      INTEGER NOT NULL,
            freshness       INTEGER NOT NULL,
            used            BOOLEAN,
            created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            memory_id       UUID NOT NULL REFERENCES yunxi_memories(id) ON DELETE CASCADE
        )"#
    )
}

/// 作用域与时间上的检索索引，以及保留期清理用的时间索引。
pub(super) const INDEXES: [&str; 2] = [
    "CREATE INDEX IF NOT EXISTS yunxi_memory_recalls_scope_idx
     ON yunxi_memory_recalls (scope_kind, scope_id, occurred_at DESC)",
    "CREATE INDEX IF NOT EXISTS yunxi_memory_recalls_retention_idx
     ON yunxi_memory_recalls (occurred_at)",
];

/// Additive columns for semantic ranking (phase 4). Existing rows stay NULL.
pub(super) const COLUMN_MIGRATIONS: [&str; 4] = [
    "ALTER TABLE yunxi_memory_recalls ADD COLUMN IF NOT EXISTS combined_millis INTEGER",
    "ALTER TABLE yunxi_memory_recalls ADD COLUMN IF NOT EXISTS cutoff_millis INTEGER",
    "ALTER TABLE yunxi_memory_recalls ADD COLUMN IF NOT EXISTS query_info_millis INTEGER",
    "ALTER TABLE yunxi_memory_recalls ADD COLUMN IF NOT EXISTS injected BOOLEAN",
];

/// 一条被召回的记忆在本次结果里的位置与分量。
///
/// 分量列与 [`crate::yunxi::memory_store`] 里排序用的那一组**同源**：
/// 记录的就是真正决定名次的那几个数，不是事后重算的另一份。
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RecallRecord {
    pub memory_id: Uuid,
    /// 0 起的名次。
    pub rank: u16,
    pub lexical: u16,
    pub semantic_millis: i32,
    pub importance: u8,
    pub freshness: u16,
    pub combined_millis: i32,
    pub injected: bool,
}

/// 一次召回的完整记录（头部 + 逐条）。
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RecallEvent {
    pub occurred_at: DateTime<Utc>,
    pub scope_kind: String,
    pub scope_id: Option<Uuid>,
    pub query_text: String,
    pub policy_version: String,
    /// 本次进入排序的候选池大小——用来诊断"候选饥饿"（线上实测三个真实查询只剩 9/15/2 条）。
    pub pool_size: u16,
    pub cutoff_millis: i32,
    pub query_info_millis: i32,
    pub records: Vec<RecallRecord>,
}

/// 拼一条多行 INSERT。
///
/// 抽成纯函数是为了能单测：**占位符编号错一位不会报错，只会把值写错列**——
/// 这类错误在集成层面很难看出来，所以让它在没有数据库的地方就能被测到。
fn insert_statement(rows: usize) -> String {
    let mut sql = format!(
        "INSERT INTO {TABLE} (occurred_at, scope_kind, scope_id, query_text, policy_version, \
         pool_size, cutoff_millis, query_info_millis, rank, lexical, semantic_millis, \
         importance, freshness, combined_millis, injected, memory_id) VALUES "
    );
    for row in 0..rows {
        if row > 0 {
            sql.push(',');
        }
        let base = HEAD_PARAMS + row * ROW_PARAMS;
        let _ = write!(sql, "($1,$2,$3,$4,$5,$6,$7,$8,");
        for column in 0..ROW_PARAMS {
            if column > 0 {
                sql.push(',');
            }
            let _ = write!(sql, "${}", base + column + 1);
        }
        sql.push(')');
    }
    sql
}

/// 落一次召回。调用方负责 best-effort（失败只记日志，不影响召回结果）。
pub(super) async fn append(
    pool: &PgPool,
    event: &RecallEvent,
) -> Result<u64, sqlx_core::error::Error> {
    if event.records.is_empty() {
        return Ok(0);
    }
    // 语句要先落成一个变量：`query(&String)` 借的是这个 `String` 的命。
    let sql = insert_statement(event.records.len());
    let mut statement = query(&sql)
        .bind(event.occurred_at)
        .bind(event.scope_kind.clone())
        .bind(event.scope_id)
        .bind(event.query_text.clone())
        .bind(event.policy_version.clone())
        .bind(i32::from(event.pool_size))
        .bind(event.cutoff_millis)
        .bind(event.query_info_millis);
    for record in &event.records {
        statement = statement
            .bind(i32::from(record.rank))
            .bind(i32::from(record.lexical))
            .bind(record.semantic_millis)
            .bind(i32::from(record.importance))
            .bind(i32::from(record.freshness))
            .bind(record.combined_millis)
            .bind(record.injected)
            .bind(record.memory_id);
    }
    let outcome = statement.execute(pool).await?;
    Ok(outcome.rows_affected())
}

/// 按保留期清理。`retention_days <= 0` 表示"不清理"（与记忆表同一口径）。
pub(super) async fn prune(
    pool: &PgPool,
    now: DateTime<Utc>,
    retention_days: i64,
) -> Result<u64, sqlx_core::error::Error> {
    if retention_days <= 0 {
        return Ok(0);
    }
    let cutoff = now - Duration::days(retention_days);
    let outcome = query(&format!("DELETE FROM {TABLE} WHERE occurred_at < $1"))
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(outcome.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::{HEAD_PARAMS, ROW_PARAMS, insert_statement};

    #[test]
    fn insert_statement_numbers_every_row_and_column() {
        let rows = 3;
        let sql = insert_statement(rows);
        // 头部六个参数**每行都要出现一次**（它们是同一批值，SQL 里重复占位符合法，
        // sqlx 也只绑一次）——这正是第一版断言写错的地方：写实现是对的，断言是错的。
        for head in 1..=HEAD_PARAMS {
            assert_eq!(
                sql.matches(&format!("${head},")).count()
                    + sql.matches(&format!("${head})")).count(),
                rows,
                "头部参数 ${head} 应在每一行里各出现一次：{sql}"
            );
        }
        // 按行参数：连续编号，每个恰好一次。
        for param in (HEAD_PARAMS + 1)..=(HEAD_PARAMS + rows * ROW_PARAMS) {
            assert_eq!(
                sql.matches(&format!("${param}")).count(),
                1,
                "按行参数 ${param} 应恰好出现一次：{sql}"
            );
        }
        assert!(
            !sql.contains(&format!("${}", HEAD_PARAMS + rows * ROW_PARAMS + 1)),
            "不该多出占位符：{sql}"
        );
        // 元组个数 = 行数。
        assert_eq!(
            sql.matches("),(").count() + 1,
            rows,
            "元组个数应等于行数：{sql}"
        );
    }

    #[test]
    fn insert_statement_handles_a_single_row() {
        let sql = insert_statement(1);
        assert!(
            sql.contains(&format!("${})", HEAD_PARAMS + ROW_PARAMS)),
            "{sql}"
        );
        assert!(!sql.contains("),("), "{sql}");
    }
}
