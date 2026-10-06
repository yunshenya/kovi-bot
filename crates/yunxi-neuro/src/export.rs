//! PostgreSQL 导出器：只读事务读取 `yunxi_turn_replays`，输出数值特征 JSONL。
//!
//! **只读、无文本、无用户标识**。与 PR #30 的 export-eval-dataset.rs 保持列名对齐，
//! 便于后续合并。

#[cfg(feature = "export")]
use chrono::{DateTime, Utc};
#[cfg(feature = "export")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "export")]
use sqlx_core::row::Row;
#[cfg(feature = "export")]
use sqlx_core::executor::Executor;
#[cfg(feature = "export")]
use sqlx_postgres::PgPool;
#[cfg(feature = "export")]
use std::io::Write;

/// 导出配置。
#[cfg(feature = "export")]
#[derive(Debug, Clone)]
pub struct ExportConfig {
    /// 时间范围起始 (训练集)
    pub train_start: Option<DateTime<Utc>>,
    pub train_end: Option<DateTime<Utc>>,
    /// 时间范围起始 (验证集)
    pub val_start: Option<DateTime<Utc>>,
    pub val_end: Option<DateTime<Utc>>,
    /// 只导出特定 policy_version 前缀
    pub policy_prefix: Option<String>,
    /// 最大行数限制
    pub limit: Option<usize>,
}

#[cfg(feature = "export")]
impl Default for ExportConfig {
    fn default() -> Self {
        Self {
            train_start: None,
            train_end: None,
            val_start: None,
            val_end: None,
            policy_prefix: None,
            limit: None,
        }
    }
}

/// JSONL 导出行 (对齐 PR #30 字段名)。
#[cfg(feature = "export")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRow {
    /// 数据库 id (用于审计，不参与训练)
    pub id: i64,
    /// 发生时间 (用于时间分割，不参与训练)
    pub occurred_at: DateTime<Utc>,
    
    // ===== 数值特征 (输入) =====
    pub propensity: f32,
    pub salience: i16,
    pub action_results: i32,
    pub state_delta_lines: i16,
    
    // ===== 类别特征 (one-hot) =====
    pub attention: String,
    pub priority: String,
    pub scope_kind: String,
    pub event_type: String,
    
    // ===== 标签 (输出) =====
    /// chosen_action 包含 "speak"
    pub label_speak: bool,
    /// delivered = true
    pub label_delivered: bool,
    
    // ===== 元数据 (不参与训练，用于分析) =====
    pub policy_version: String,
    pub model_consulted: bool,
    pub shadow_decision: Option<String>,
}

/// 只读导出：从 PostgreSQL 读取 `yunxi_turn_replays` → JSONL。
///
/// **保证**：
/// - 只读事务 (`SET TRANSACTION READ ONLY`)
/// - 无文本内容 (state_delta 只取条数)
/// - 无用户标识 (conversation_id / person_id 不读)
#[cfg(feature = "export")]
pub async fn export_to_jsonl<W: Write>(
    pool: &PgPool,
    config: &ExportConfig,
    split: DataSplit,
    mut writer: W,
) -> Result<usize, Box<dyn std::error::Error>> {
    // 设置只读事务
    let mut tx = pool.begin().await?;
    tx.execute("SET TRANSACTION READ ONLY").await?;
    
    // 构造查询 (时间范围 + policy 前缀 + 限制)
    let mut query = String::from(
        "SELECT id, occurred_at, policy_version, propensity, salience, \
         action_results, state_delta_lines, attention, priority, scope_kind, \
         event_type, chosen_action, delivered, model_consulted, shadow_decision \
         FROM yunxi_turn_replays WHERE 1=1"
    );
    
    let (start, end) = match split {
        DataSplit::Train => (config.train_start, config.train_end),
        DataSplit::Validation => (config.val_start, config.val_end),
    };
    
    if let Some(start) = start {
        query.push_str(&format!(" AND occurred_at >= '{}'", start.to_rfc3339()));
    }
    if let Some(end) = end {
        query.push_str(&format!(" AND occurred_at < '{}'", end.to_rfc3339()));
    }
    if let Some(prefix) = &config.policy_prefix {
        query.push_str(&format!(" AND policy_version LIKE '{}%'", prefix));
    }
    
    query.push_str(" ORDER BY occurred_at ASC");
    
    if let Some(limit) = config.limit {
        query.push_str(&format!(" LIMIT {}", limit));
    }
    
    let rows = tx.fetch_all(query.as_str()).await?;
    tx.commit().await?;
    
    let mut count = 0;
    for row in rows {
        let id: i64 = row.try_get("id")?;
        let occurred_at: DateTime<Utc> = row.try_get("occurred_at")?;
        let policy_version: String = row.try_get("policy_version")?;
        let propensity: f32 = row.try_get("propensity")?;
        let salience: i16 = row.try_get("salience")?;
        let action_results: i32 = row.try_get("action_results")?;
        let state_delta_lines: i16 = row.try_get("state_delta_lines")?;
        let attention: String = row.try_get("attention")?;
        let priority: String = row.try_get("priority")?;
        let scope_kind: String = row.try_get("scope_kind")?;
        let event_type: String = row.try_get("event_type")?;
        let chosen_action: String = row.try_get("chosen_action")?;
        let delivered: bool = row.try_get("delivered")?;
        let model_consulted: bool = row.try_get("model_consulted")?;
        let shadow_decision: Option<String> = row.try_get("shadow_decision")?;
        
        let export_row = ExportRow {
            id,
            occurred_at,
            propensity,
            salience,
            action_results,
            state_delta_lines,
            attention,
            priority,
            scope_kind,
            event_type,
            label_speak: chosen_action.contains("speak"),
            label_delivered: delivered,
            policy_version,
            model_consulted,
            shadow_decision,
        };
        
        serde_json::to_writer(&mut writer, &export_row)?;
        writer.write_all(b"\n")?;
        count += 1;
    }
    
    Ok(count)
}

#[cfg(feature = "export")]
#[derive(Debug, Clone, Copy)]
pub enum DataSplit {
    Train,
    Validation,
}

#[cfg(test)]
#[cfg(feature = "export")]
mod tests {
    use super::*;

    #[test]
    fn export_row_serializes_to_valid_json() {
        let row = ExportRow {
            id: 123,
            occurred_at: Utc::now(),
            propensity: 0.75,
            salience: 60,
            action_results: 1,
            state_delta_lines: 2,
            attention: "attend".to_string(),
            priority: "normal".to_string(),
            scope_kind: "conversation".to_string(),
            event_type: "message_received".to_string(),
            label_speak: true,
            label_delivered: true,
            policy_version: "v1.0".to_string(),
            model_consulted: false,
            shadow_decision: None,
        };
        
        let json = serde_json::to_string(&row).expect("should serialize");
        assert!(json.contains("\"propensity\":0.75"));
        assert!(json.contains("\"label_speak\":true"));
    }
}
