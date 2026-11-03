//! D2 信息盯守的探针端点（计划 §8.3：**植入式真值**）。
//!
//! 三个动作，必须一起用：
//!
//! | 端点 | 做什么 |
//! |---|---|
//! | `POST /api/tasks/truth/plant` | 往某个人的记忆作用域里植入 N 条**带标记**的探针事实 |
//! | `POST /api/tasks/truth/check` | 用**生产那条召回路径**问一遍，算召回/精确并给判定 |
//! | `POST /api/tasks/truth/purge` | 按标记删干净（**回退路径**） |
//!
//! # 两个刻意的选择
//!
//! 1. **问的是 `PeerContext::recall_filtered`**——`memory.search` 走的也是它。
//!    另写一条检索只能证明"另写的那条能找回来"（§9.212 记过这条）；
//! 2. **探针由 `seed` 决定**：植入与检查两端各自按同一个 seed 推出同一批事实，
//!    所以不需要在库里存一份"这批探针是什么"——少一份会漂的状态。

use axum::Json;
use serde::Deserialize;
use serde_json::{Value, json};
use yunxi_core::memory::{MemoryKind, MemoryScope, MemoryScopeKind};

use super::memory_api::{ApiError, database_pool};
use crate::yunxi::peer_context::{PeerContext, PeerTarget};
use crate::yunxi::planted_truth;

/// 探针的目标与规模。`kind` 只认 `user` / `group`（与 `PeerTarget` 一一对应）。
#[derive(Debug, Deserialize)]
pub(crate) struct ProbeRequest {
    pub kind: String,
    pub id: i64,
    /// 这批探针的种子：植入与检查用同一个值（默认 0）。
    #[serde(default)]
    pub seed: u64,
    /// 植入几条（默认 5）。
    #[serde(default)]
    pub count: Option<usize>,
}

const DEFAULT_COUNT: usize = 5;
/// 每条探针查一次，最多要几条候选。
const PER_FACT_LIMIT: usize = 10;

fn target_of(request: &ProbeRequest) -> Result<PeerTarget, ApiError> {
    match request.kind.as_str() {
        "user" => Ok(PeerTarget::User(request.id)),
        "group" => Ok(PeerTarget::Group(request.id)),
        other => Err(ApiError::bad_request(format!(
            "kind 只认 user / group，收到 {other}"
        ))),
    }
}

fn scope_parts(scope: MemoryScope) -> (MemoryScopeKind, Option<uuid::Uuid>) {
    match scope {
        MemoryScope::Person(id) => (MemoryScopeKind::Person, Some(id.into_uuid())),
        MemoryScope::Conversation(id) => (MemoryScopeKind::Conversation, Some(id.into_uuid())),
        MemoryScope::Global => (MemoryScopeKind::Global, None),
    }
}

/// 一条探针的"问法"：去掉标记与编号，只留内容——**用标记去问等于自问自答**。
fn query_of(fact: &str) -> String {
    fact.replace(planted_truth::PLANT_MARKER, "")
        .split('（')
        .next()
        .unwrap_or(fact)
        .trim()
        .to_owned()
}

/// 植入探针。
pub(crate) async fn plant(Json(request): Json<ProbeRequest>) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let peer = PeerContext::from_runtime()
        .ok_or_else(|| ApiError::bad_request("运行时还没起来，解析不出作用域"))?;
    let target = target_of(&request)?;
    let scope = peer
        .scope_for(target)
        .await
        .map_err(|error| ApiError::internal_explained(format!("解析作用域失败：{error}")))?
        .ok_or_else(|| ApiError::bad_request("这个目标还没有对应的记忆作用域"))?;
    let (scope_kind, scope_id) = scope_parts(scope);
    let count = request.count.unwrap_or(DEFAULT_COUNT);
    let facts = planted_truth::plant_facts(request.seed, count);
    let planted = planted_truth::plant(
        pool,
        scope_kind.as_str(),
        scope_id,
        &facts,
        chrono::Utc::now(),
    )
    .await
    .map_err(|error| ApiError::internal_explained(format!("植入失败：{error}")))?;
    Ok(Json(json!({
        "planted": planted,
        "scope_kind": scope_kind.as_str(),
        "facts": facts,
        "reminder": "跑完检查记得调 /api/tasks/truth/purge 删干净",
    })))
}

/// 检查：逐条探针问一次生产召回路径，算召回/精确并给判定。
pub(crate) async fn check(Json(request): Json<ProbeRequest>) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let peer = PeerContext::from_runtime()
        .ok_or_else(|| ApiError::bad_request("运行时还没起来，问不了召回"))?;
    let target = target_of(&request)?;
    let count = request.count.unwrap_or(DEFAULT_COUNT);
    let facts = planted_truth::plant_facts(request.seed, count);

    // 库里实际还剩几条探针（先核对"确实植入了"，免得把"没植入"报成"召回 0"）。
    let planted_now = planted_truth::planted_count(pool)
        .await
        .map_err(|error| ApiError::internal_explained(format!("数探针失败：{error}")))?;

    let mut found = 0usize;
    let mut retrieved = 0usize;
    let mut detail: Vec<Value> = Vec::new();
    for fact in &facts {
        let needle: &str = fact;
        let query = query_of(fact);
        let memories = peer
            .recall_filtered(target, &query, PER_FACT_LIMIT, &[MemoryKind::Fact], None)
            .await
            .map_err(|error| ApiError::internal_explained(format!("召回失败：{error}")))?;
        retrieved += memories.len();
        // 找回的判据：这一条**自己**在结果里（不是"结果非空"——那是另一件事）。
        let hit = memories
            .iter()
            .any(|memory| memory.content().contains(needle));
        if hit {
            found += 1;
        }
        detail.push(json!({
            "query": query,
            "hit": hit,
            "returned": memories.len(),
        }));
    }

    let recall = planted_truth::Recall {
        planted: planted_now as usize,
        found,
        retrieved,
    };
    let verdict = recall.verdict();
    // **记进验证器判定账本**（第 1 步那一件）：D2 与 D1/D3 因此可比、可追，
    // 也一起被"门禁自己有没有失效"那套监控看着（§9.217）。
    let now = chrono::Utc::now();
    let (recorded, alerts) = planted_truth::record_verdict(pool, recall, now)
        .await
        .map_err(|error| ApiError::internal_explained(format!("记账失败：{error}")))?;
    Ok(Json(json!({
        "planted_in_db": planted_now,
        "asked": facts.len(),
        "found": found,
        "retrieved": retrieved,
        "recall": recall.recall(),
        "precision": recall.precision(),
        "verdict": verdict.as_str(),
        "checks": verdict.reason(),
        "detail": detail,
        "recorded_rows": recorded,
        "alerts": alerts.len(),
    })))
}

/// 删干净（这个域唯一的破坏性副作用就是植入，所以回退路径是它的一半）。
pub(crate) async fn purge() -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let removed = planted_truth::purge(pool)
        .await
        .map_err(|error| ApiError::internal_explained(format!("清理失败：{error}")))?;
    Ok(Json(json!({ "removed": removed })))
}
