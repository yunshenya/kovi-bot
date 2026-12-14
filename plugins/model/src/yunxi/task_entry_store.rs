//! `TaskEntry` 的持久化（计划 §7.3）。
//!
//! # 为什么这样设计
//!
//! 条目是"技能"的载体：技能 = **通过过验证器的任务条目 + 执行轨迹**。这张表要能回答：
//!
//! 1. **有哪些条目**、各自什么状态（草案/在跑/暂停/退休）；
//! 2. **每条挂的是哪个验证器**（没验证器的条目进不来——`admit` 那道门已经拦了）；
//! 3. **它跑过几次、每次判定是什么**（`history`，预算也按它算）。
//!
//! 实现上**整份存 `JSONB`**（`TaskEntry` 本来就带 serde），只把要查询的三列提出来
//! （`status` / `verifier` / `registered_at`）。好处是**不需要任何"从行重建对象"的代码**——
//! 那类代码要么绕过 `admit` 的门禁（把没有验证器的条目读回来），要么就得再写一遍校验。

use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_postgres::{PgPool, PgRow};
use yunxi_core::task_entry::{TaskEntry, TaskEntryDraft, TaskEntryError, TaskStatus};
use yunxi_core::verifier::VerifierRegistry;

pub(crate) const TABLE: &str = "yunxi_task_entries";

/// 建表语句里 CHECK 允许的四个值。**与那句话成对存在**：改了这里就要改建表语句，
/// 而用例会把它们与 `TaskStatus` 的 serde 拼写对一遍。
const STATUS_SPELLINGS: [&str; 4] = ["draft", "running", "paused", "retired"];

fn status_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Draft => "draft",
        TaskStatus::Running => "running",
        TaskStatus::Paused => "paused",
        TaskStatus::Retired => "retired",
    }
}

/// **入库**：先过门禁（`TaskEntryDraft::admit`），再落库。
///
/// 顺序不能反：先落库再校验，表里就会出现"没有验证器"的条目，
/// 而第 5 步的验收（"每周有自发起且通过验证器的任务"）会因此失去分母。
pub(crate) async fn insert(
    pool: &PgPool,
    draft: TaskEntryDraft,
    registry: &VerifierRegistry,
) -> Result<TaskEntry, TaskEntryError> {
    let entry = draft.admit(registry)?;
    let payload = serde_json::to_value(&entry).map_err(|_| TaskEntryError::EmptyIntent)?;
    query(AssertSqlSafe(format!(
        "INSERT INTO {TABLE} (id, entry, status, verifier, registered_at)
         VALUES ($1, $2, $3, $4, $5)"
    )))
    .bind(entry.id().as_uuid())
    .bind(payload)
    .bind(status_str(entry.status()))
    .bind(entry.verifier())
    .bind(entry.provenance().registered_at)
    .execute(pool)
    .await
    .map_err(|_| TaskEntryError::MissingRegistrar)?;
    Ok(entry)
}

pub(crate) async fn initialize_schema(pool: &PgPool) -> anyhow::Result<()> {
    // CHECK 的允许值由 `STATUS_SPELLINGS` 生成——单一来源：改了常量，建表语句跟着改，
    // 而用例会把常量与 `TaskStatus` 的 serde 拼写对一遍（§7.3 的 status 那一格）。
    let allowed = STATUS_SPELLINGS
        .iter()
        .map(|value| format!("'{value}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let statement = format!(
        "CREATE TABLE IF NOT EXISTS {TABLE} (
            id            UUID PRIMARY KEY,
            -- 整份条目（含 history）。读的时候一次反序列化，不写「按行重建」的代码。
            entry         JSONB NOT NULL,
            -- 下面三列是**要查询**的部分，与服务端无关的字段留在 JSONB 里。
            status        TEXT NOT NULL,
            verifier      TEXT NOT NULL,
            registered_at TIMESTAMPTZ NOT NULL,
            -- 拼写与 `TaskStatus` 的 serde 名称一致，写错就是拒收（不在读的时候猜）
            CONSTRAINT {TABLE}_status_known
                CHECK (status IN ({allowed}))
        )"
    );
    query(AssertSqlSafe(statement)).execute(pool).await?;
    Ok(())
}

/// 按 id 取一条（`start` 端点要先把条目读出来，再改状态）。
pub(crate) async fn get(pool: &PgPool, id: uuid::Uuid) -> anyhow::Result<Option<TaskEntry>> {
    let row = query(AssertSqlSafe(format!(
        "SELECT entry FROM {TABLE} WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => {
            let payload: serde_json::Value = row.try_get("entry")?;
            Ok(Some(serde_json::from_value(payload)?))
        }
        None => Ok(None),
    }
}

/// 落盘**整份条目**（状态迁移之后、以及每跑一次之后都调它）。
///
/// 名字是 `save` 而不是 `update_status`：它写的是整个 `entry`（含 `history`），
/// 叫成"只改状态"会让调用方以为历史不会跟着走。
pub(crate) async fn save(pool: &PgPool, entry: &TaskEntry) -> anyhow::Result<()> {
    query(AssertSqlSafe(format!(
        "UPDATE {TABLE} SET status = $2, entry = $3 WHERE id = $1"
    )))
    .bind(entry.id().as_uuid())
    .bind(status_str(entry.status()))
    .bind(serde_json::to_value(entry)?)
    .execute(pool)
    .await?;
    Ok(())
}

/// 全部条目，按登记时间从早到晚（顺序稳定，便于对拍）。
pub(crate) async fn list(pool: &PgPool) -> anyhow::Result<Vec<TaskEntry>> {
    let rows: Vec<PgRow> = query(AssertSqlSafe(format!(
        "SELECT entry FROM {TABLE} ORDER BY registered_at ASC, id ASC"
    )))
    .fetch_all(pool)
    .await?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let payload: serde_json::Value = row.try_get("entry")?;
        entries.push(serde_json::from_value(payload)?);
    }
    Ok(entries)
}

/// 有几条**在跑**的条目——第 5 步验收的分母就是它。
pub(crate) async fn count_running(pool: &PgPool) -> anyhow::Result<i64> {
    let count: i64 = query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM {TABLE} WHERE status = 'running'"
    )))
    .fetch_one(pool)
    .await?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 表的 CHECK 约束与 `TaskStatus` 的 serde 名称必须说同一句话。
    ///
    /// 这一条不需要数据库：它比的是**两个常量清单**——表那边写死的四个值，
    /// 与枚举序列化出来的拼写。任何一边改了而另一边没改，这条就红。
    ///
    /// 变异：给 `TaskStatus` 的某个变体加 `#[serde(rename = "done")]` ⇒ 这条红
    /// （而生产上表会拒收那条写不进去的条目，两边一起挡住）。
    #[test]
    fn status_spellings_match_the_table_constraint() {
        for status in [
            TaskStatus::Draft,
            TaskStatus::Running,
            TaskStatus::Paused,
            TaskStatus::Retired,
        ] {
            let raw = serde_json::to_string(&status).expect("枚举该能序列化");
            let raw = raw.trim_matches('"');
            assert!(
                STATUS_SPELLINGS.contains(&raw),
                "状态拼写 {raw} 不在表的 CHECK 允许的四个值 {STATUS_SPELLINGS:?} 里"
            );
        }
    }
}
