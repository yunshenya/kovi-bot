//! 语料导出：把对话语料变成训练集（第 2 步：人格进权重的第一段流水线）。
//!
//! # 为什么要有这个端点
//!
//! 语料存在库里，而训练在库外（本机 LoRA）。中间必须有人把
//! **给人看的样子**转成**训练要的形状**——那件事在
//! [`crate::yunxi::corpus_export`] 里，这里只负责把它接出来。
//!
//! # 为什么返回统计而不只返回正文
//!
//! 导出**是有损的**（渲染出来的上下文可能解析不回去）。只给一段 JSONL，
//! 调用方没法知道"库里 300 条、导出来 240 条"这件事——而那 60 条的差额
//! 正是"语料格式够不够用"的唯一证据。所以统计与正文一起回。

use super::{AdminState, ApiError};
use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// 一次最多导出多少条。导出要给训练用，但也不能让一个请求把库读穿。
const MAX_EXPORT_ROWS: usize = 20_000;
const DEFAULT_EXPORT_ROWS: usize = 5_000;

#[derive(Debug, Deserialize)]
pub(crate) struct ExportQuery {
    limit: Option<usize>,
}

/// `GET /api/corpus/export`
///
/// 返回 `{ stats: {...}, jsonl: "..." }`。`jsonl` 每行一个
/// `{"messages":[…]}`，最后那个 assistant 轮就是她当时真正发出去的话。
pub(crate) async fn export(
    State(_state): State<Arc<AdminState>>,
    Query(params): Query<ExportQuery>,
) -> Result<Json<Value>, ApiError> {
    let pool = crate::yunxi::database::pool_ref()
        .ok_or_else(|| ApiError::unavailable("PostgreSQL 连接池尚未初始化，语料不可用"))?;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_EXPORT_ROWS)
        .clamp(1, MAX_EXPORT_ROWS);
    let samples = crate::yunxi::dialogue_store::recent_for_export(pool, limit)
        .await
        .map_err(|error| ApiError::unavailable(format!("读取语料失败：{error}")))?;
    let (jsonl, stats) = crate::yunxi::corpus_export::export_jsonl(&samples);
    Ok(Json(json!({
        "stats": {
            "considered": stats.considered,
            "exported": stats.exported,
            "unparsable_context": stats.unparsable_context,
            "empty_reply": stats.empty_reply,
        },
        "jsonl": jsonl,
    })))
}
