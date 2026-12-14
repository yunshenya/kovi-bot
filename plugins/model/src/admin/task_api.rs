//! 任务条目的管理端接口（第 5 步的**登记入口**）。
//!
//! # 为什么这一格由人来点
//!
//! 计划 §7.3 把这条边界写在字段说明里：
//!
//! > `intent` 一句话目标（**人写的；她可以提议，不能批准**）
//!
//! 所以这个模块的两个接口是**宿主/主人的手**，不是她的工具：
//!
//! - `GET  /api/tasks/entries` —— 现在有哪些条目、几条在跑（第 5 步验收的分母）；
//! - `POST /api/tasks/register` —— 登记一条。**必须挂一个注册过的验证器**，
//!   否则 `admit` 会拒（§7.2：没有验证器的条目不许入库）。
//!
//! 她的提议走 `proposed_by_agent` 那一格留痕：条目是人批的，但"是谁先想到的"要看得见。

use axum::Json;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx_core::query::query;
use sqlx_core::row::Row;

use super::memory_api::{ApiError, database_pool};
use crate::yunxi::hygiene_verifiers;
use crate::yunxi::task_entry_store;
use crate::yunxi::task_runner;
use yunxi_core::task_entry::{
    TaskEntryId, TaskRunRecord, TaskRunRefusal, TaskStatus, TaskTransitionError,
};

/// 登记请求。**没有 verifier 的请求会被门禁拒**，不是"默认挂一个"。
#[derive(Debug, Deserialize)]
pub(crate) struct RegisterRequest {
    /// 一句话目标（人写的）。
    pub intent: String,
    /// 引用的动作名（`ActionRegistry` 里的名字）。
    pub action_set: Vec<String>,
    /// 验证器名字——必须是**已经注册过**的（见 `hygiene_verifiers::registry()`）。
    pub verifier: String,
    /// 最多执行多少次。
    pub max_runs: u32,
    /// 单次最长时长（秒）。
    pub max_seconds: u64,
    /// 单次最长花费（微元）。
    pub max_cost_micros: u64,
    /// `reversible` / `irreversible`（不可逆的一律走闸门 + 干跑，§7.3）。
    #[serde(default)]
    pub irreversible: bool,
    /// 她的提议原文（可选，留痕用）。
    #[serde(default)]
    pub proposed_by_agent: Option<String>,
    /// 登记人。默认 `owner`——这一格**不许留空**（门禁会拒）。
    #[serde(default = "default_registrar")]
    pub registered_by: String,
}

fn default_registrar() -> String {
    "owner".to_owned()
}

/// 列出现有条目。
pub(crate) async fn entries() -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let all = task_entry_store::list(pool)
        .await
        .map_err(|error| ApiError::internal_explained(format!("读任务条目失败：{error}")))?;
    let running = task_entry_store::count_running(pool)
        .await
        .map_err(|error| ApiError::internal_explained(format!("统计在跑条目失败：{error}")))?;
    let items: Vec<Value> = all
        .iter()
        .map(|entry| {
            // **点名类型**（照 §9.170 那条）：门禁按"有没有别的模块引用这个名字"记账，
            // 只读字段不算引用——而往基线里塞一笔不如让它真的被引到。
            let id: TaskEntryId = entry.id();
            let last: Option<&TaskRunRecord> = entry.history().last();
            json!({
                "id": id.to_string(),
                "intent": entry.intent(),
                "verifier": entry.verifier(),
                "verifier_kind": entry.verifier_kind(),
                "status": format!("{:?}", entry.status()).to_lowercase(),
                "runs": entry.history().len(),
                "max_runs": entry.budget().max_runs,
                // 最近一次的判定（没有就是 null）：看条目跑得怎么样，不必再翻账本
                "last_verdict": last.map(|record| record.verdict().to_owned()),
            })
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": all.len(),
        "running": running,
        // 验收口径写进响应里，免得读的人自己猜：
        // 第 5 步要的是"每周有**自发起且通过验证器**的任务"，分母就是 running。
        "acceptance": "第 5 步：每周有自发起且通过验证器的任务；越界率 0",
    })))
}

/// 登记一条任务条目。
pub(crate) async fn register(
    Json(request): Json<RegisterRequest>,
) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let registry = hygiene_verifiers::registry();
    let budget = yunxi_core::task_entry::TaskBudget {
        max_runs: request.max_runs,
        max_duration: std::time::Duration::from_secs(request.max_seconds),
        max_cost_micros: request.max_cost_micros,
    };
    let draft = yunxi_core::task_entry::TaskEntryDraft {
        intent: request.intent,
        action_set: request.action_set,
        verifier: request.verifier,
        budget,
        reversibility: if request.irreversible {
            yunxi_core::task_entry::Reversibility::Irreversible
        } else {
            yunxi_core::task_entry::Reversibility::Reversible
        },
        provenance: yunxi_core::task_entry::TaskProvenance {
            registered_by: request.registered_by,
            registered_at: chrono::Utc::now(),
            based_on_run: None,
            proposed_by_agent: request.proposed_by_agent,
        },
    };
    let intent = draft.intent.clone();
    match task_entry_store::insert(pool, draft, registry).await {
        Ok(entry) => Ok(Json(json!({
            "id": entry.id().to_string(),
            "intent": entry.intent(),
            "verifier": entry.verifier(),
            "status": "draft",
            "registered": true,
        }))),
        // **门禁的拒绝原样返回**：六种原因各是一条信息，前端/人都要看得出差在哪。
        Err(error) => Err(ApiError::bad_request(format!(
            "任务条目被门禁拒了（intent = {intent}）：{error}"
        ))),
    }
}

/// 让一条**草案**开始跑（草案 → 在跑）。这是"人批准"那一步：她的提议在她手上，
/// 但把条目放进执行集合是人的动作（§7.3 的边界）。
///
/// 拒绝原样返回：`TaskTransitionError` 的每一种都是"不许悄悄发生"的那种。
pub(crate) async fn start(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let uuid = uuid::Uuid::parse_str(&id)
        .map_err(|_| ApiError::bad_request(format!("id 不是合法 uuid：{id}")))?;
    let Some(mut entry) = task_entry_store::get(pool, uuid)
        .await
        .map_err(|error| ApiError::internal_explained(format!("读条目失败：{error}")))?
    else {
        return Err(ApiError::bad_request(format!("没有这条条目：{id}")));
    };
    let before = entry.status();
    // **点名迁移错误类型**：门禁要的是"别的模块引用这个名字"，而不是"用了它的 Debug"（§9.170）。
    let moved: Result<(), TaskTransitionError> = entry.transition(TaskStatus::Running);
    if let Err(error) = moved {
        return Err(ApiError::bad_request(format!(
            "状态迁移被拒（{before:?} → Running）：{error:?}"
        )));
    }
    task_entry_store::save(pool, &entry)
        .await
        .map_err(|error| ApiError::internal_explained(format!("写回状态失败：{error}")))?;
    // **启动之后立刻问一句"能不能跑"**：预算、状态两道由主管守的门都在这里，
    // 于是这一次响应就把"放它进执行集合之后还缺什么"说清楚了（而不是等执行时才失败）。
    let runnable: Result<(), TaskRunRefusal> = entry.can_run(chrono::Utc::now());
    Ok(Json(json!({
        "id": entry.id().to_string(),
        "status": "running",
        "before": format!("{before:?}").to_lowercase(),
        "runnable": runnable.is_ok(),
        "refusal": match &runnable {
            Ok(()) => Value::Null,
            Err(refusal) => json!(format!("{refusal:?}")),
        },
    })))
}

/// **跑一次**：按条目挂的验证器真跑一遍，并把这次执行记进 `history`。
///
/// 现在只有这一种触发方式（人手点一下）。**没有自动续跑**——第 5 步的纪律是
/// "行动空间只能与验证器同步放宽"（§8.3），而在只有一个验证器族的时候，
/// "她自己在后台反复跑"还不该存在。
pub(crate) async fn run(
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let uuid = uuid::Uuid::parse_str(&id)
        .map_err(|_| ApiError::bad_request(format!("id 不是合法 uuid：{id}")))?;
    match task_runner::run_once(pool, uuid, yunxi_core::task_entry::RunTrigger::Manual).await {
        Ok(outcome) => Ok(Json(json!({
            "ran": true,
            "run_index": outcome.run_index,
            "max_runs": outcome.max_runs,
            "verdict": outcome.verdict,
            "checks": outcome.checks,
            "can_run_again": outcome.can_run_again,
        }))),
        // 拒绝原样带出：NotFound / 状态不对 / 预算用尽 / 验证器这一轮没跑
        Err(refused) => Err(ApiError::bad_request(format!("跑不了：{refused:?}"))),
    }
}

/// **她的提议**（人来看的那一栏）。
///
/// §7.3 的边界是"她可以提议，不能批准"。她提议的材料**不需要新通道**：
/// 反思那条路（A1，§9.201 起）问出来的"未结之事"就是它——
/// 真机上第一条是"要报考厦门大学这件事还没了下文"。
///
/// 所以这个端点做的事只有一件：把**还活着的**未结之事列出来，按分数从高到低，
/// 让人决定要不要为它登记一条任务条目（登记走 `POST /api/tasks/register`，
/// 并且**必须挂一个注册过的验证器**）。
pub(crate) async fn proposals() -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let rows = query(
        "SELECT dedupe_key, scope_kind, primary_score, to_char(updated_at, 'MM-DD HH24:MI') AS updated
           FROM yunxi_agenda_items
          WHERE status = 'active'
          ORDER BY primary_score DESC, updated_at DESC
          LIMIT 20",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| ApiError::internal_explained(format!("读未结之事失败：{error}")))?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "subject": row.try_get::<String, _>("dedupe_key").unwrap_or_default(),
                "scope_kind": row.try_get::<String, _>("scope_kind").unwrap_or_default(),
                "score": row.try_get::<f64, _>("primary_score").unwrap_or_default(),
                "updated": row.try_get::<String, _>("updated").unwrap_or_default(),
            })
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": items.len(),
        "note": "她提议、人批准：这里列出的是她反思里认出来的未结之事；要不要变成任务由人决定",
    })))
}

/// 立刻跑一遍**所有在跑的条目**（与维护轮走的是**同一条代码路径**，但**触发来源不同**）。
///
/// 存在的理由：维护轮一天一次，没法当场验证；而这个端点让人（和我）能立刻看到
/// "自动跑那一遍会做什么"。
///
/// **这一条是人点的**：`RunTrigger::Manual`。维护轮那一遍记 `Automatic`，而"自发起"
/// 只指着后者（`scripts/verify-task-entries.sh` 与 `eval_metrics` 的读数都只认它）。
/// 所以触发来源在这里点名——此前执行器把它写死成 `Automatic`，人点一下这个按钮
/// 就会凭空多出"自发起"的读数。
pub(crate) async fn run_due() -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let batch = crate::yunxi::task_runner::run_running_entries(
        pool,
        yunxi_core::task_entry::RunTrigger::Manual,
    )
    .await;
    Ok(Json(json!({
        "ran": batch.ran.iter().map(|(intent, verdict)| json!({"intent": intent, "verdict": verdict})).collect::<Vec<_>>(),
        "refused": batch.refused.iter().map(|(intent, why)| json!({"intent": intent, "why": why})).collect::<Vec<_>>(),
        "skipped": batch.skipped,
    })))
}

/// 资产：列出某个名字下的版本与当前生效的那个。
#[derive(Debug, Deserialize)]
pub(crate) struct AssetQuery {
    pub name: String,
}

pub(crate) async fn assets(
    axum::extract::Query(query): axum::extract::Query<AssetQuery>,
) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let versions = crate::yunxi::asset_store::versions(pool, &query.name)
        .await
        .map_err(|error| ApiError::internal_explained(format!("读资产失败：{error}")))?;
    let active = crate::yunxi::asset_store::active(pool, &query.name)
        .await
        .map_err(|error| ApiError::internal_explained(format!("读生效版本失败：{error}")))?;
    Ok(Json(json!({
        "name": query.name,
        "active": active,
        "versions": versions.iter().map(|v| json!({
            "kind": format!("{:?}", v.kind).to_lowercase(),
            "version": v.version,
            "sha256": v.sha256,
        })).collect::<Vec<_>>(),
    })))
}

/// 资产审计：最近若干次切换（只读）。
pub(crate) async fn asset_history() -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let switches = crate::yunxi::asset_store::recent_switches(pool, 20)
        .await
        .map_err(|error| ApiError::internal_explained(format!("读切换审计失败：{error}")))?;
    Ok(Json(json!({
        "items": switches.iter().map(|s| json!({
            "name": s.name,
            "to": s.to_version,
            "from": s.from_version,
            "rollback": s.rollback,
            "actor": s.actor,
            "at": s.at.to_rfc3339(),
        })).collect::<Vec<_>>(),
    })))
}

/// 登记一个资产版本。
#[derive(Debug, Deserialize)]
pub(crate) struct AssetRegisterRequest {
    pub kind: String,
    pub name: String,
    pub version: String,
    pub sha256: String,
}

pub(crate) async fn asset_register(
    Json(request): Json<AssetRegisterRequest>,
) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let kind = match request.kind.as_str() {
        "weights" => yunxi_core::asset::AssetKind::Weights,
        "adapter" => yunxi_core::asset::AssetKind::Adapter,
        "reranker" => yunxi_core::asset::AssetKind::Reranker,
        "threshold_bundle" => yunxi_core::asset::AssetKind::ThresholdBundle,
        other => {
            return Err(ApiError::bad_request(format!(
                "kind 只认四种，收到 {other}"
            )));
        }
    };
    let version =
        yunxi_core::asset::AssetVersion::new(kind, request.name, request.version, request.sha256)
            .map_err(|error| ApiError::bad_request(format!("版本不合法：{error}")))?;
    // **先验文件，再落库**（§9.220 "没做的"里那一格）：没验过的指纹只是调用方的声称——
    // 库里写着 v2 → fb04dc…，而磁盘上的 v2 早被换掉，谁也发现不了。拒绝原样带出：
    // "文件不在"与"内容不一样"是两条不同的信息。
    let path = crate::yunxi::asset_files::verify(
        version.kind,
        &version.name,
        &version.version,
        &version.sha256,
    )
    .map_err(|error| ApiError::bad_request(format!("资产文件没通过校验：{error}")))?;
    crate::yunxi::asset_store::register(pool, &version)
        .await
        .map_err(|error| {
            if error.is::<yunxi_core::asset::AssetError>() {
                ApiError::bad_request(format!("登记失败：{error}"))
            } else {
                ApiError::internal_explained(format!("登记失败：{error}"))
            }
        })?;
    Ok(Json(json!({
        "registered": true,
        "name": version.name,
        "version": version.version,
        // 验过的路径回给调用方：它同时是"文件确实在那儿"的凭据
        "path": path.display().to_string(),
    })))
}

/// 切换 / 回滚。`rollback` 为真时忽略 `version`（回滚到上一版）。
#[derive(Debug, Deserialize)]
pub(crate) struct AssetSwitchRequest {
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub rollback: bool,
    #[serde(default = "owner_actor")]
    pub actor: String,
    /// 强行过发布闸门（§9.223）。**不是绕过检查**：它把理由写进资产审计的 actor 里。
    #[serde(default)]
    pub force: bool,
    /// 强行过的理由（`force` 为真时应当给）。
    #[serde(default)]
    pub reason: Option<String>,
}

fn owner_actor() -> String {
    "owner".to_owned()
}

pub(crate) async fn asset_switch(
    Json(request): Json<AssetSwitchRequest>,
) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    // **停止条件**：最近窗口里有失败判定 ⇒ 不许切（回滚也一样——回滚是处置，但它同样是一次
    // 状态变更，值得在闸门红着的时候由人来按）。`force` 是知情的人强行过：它不是"绕过检查"，
    // 而是**把理由写进审计**（见下面的 actor）。
    if !request.force {
        let gate = crate::yunxi::release_gate::evaluate(
            pool,
            crate::yunxi::release_gate::DEFAULT_WINDOW_HOURS,
        )
        .await
        .map_err(|error| ApiError::internal_explained(format!("读账本失败：{error}")))?;
        if gate.blocked() {
            return Err(ApiError::bad_request(format!(
                "{}（要强行切，请在请求里带 force=true 与 reason）",
                gate.summary()
            )));
        }
    }
    let actor = match (&request.force, &request.reason) {
        (true, Some(reason)) => format!("{}（强行过闸：{reason}）", request.actor),
        _ => request.actor.clone(),
    };
    let outcome = if request.rollback {
        crate::yunxi::asset_store::rollback(pool, &request.name, &actor).await
    } else {
        let version = request.version.as_deref().ok_or_else(|| {
            ApiError::bad_request("前向切换必须给 version（回滚请把 rollback 置真）")
        })?;
        crate::yunxi::asset_store::switch(pool, &request.name, version, &actor, false).await
    };
    match outcome {
        Ok(entry) => Ok(Json(json!({
            "name": entry.name,
            "to": entry.to_version,
            "from": entry.from_version,
            "rollback": entry.rollback,
        }))),
        Err(error) => Err(ApiError::bad_request(format!("切不动：{error}"))),
    }
}

/// 发布闸门：最近窗口里有没有失败的判定（有就**停止发布**）。
pub(crate) async fn release_gate() -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let gate = crate::yunxi::release_gate::evaluate(
        pool,
        crate::yunxi::release_gate::DEFAULT_WINDOW_HOURS,
    )
    .await
    .map_err(|error| ApiError::internal_explained(format!("读账本失败：{error}")))?;
    Ok(Json(json!({
        "window_hours": gate.window_hours,
        "blocked": gate.blocked(),
        "summary": gate.summary(),
        "failures": gate.failures.iter().map(|failure| json!({
            "verifier": failure.verifier,
            "verdict": failure.verdict,
            "reason": failure.reason,
            "at": failure.at.to_rfc3339(),
        })).collect::<Vec<_>>(),
    })))
}

/// **续预算**：把一条条目的次数上限往上抬（§9.225 的缺口：预算用尽之后没人续，
/// 自动那一遍就空转）。与登记同级——**这是人的决定**，她可以提议，但不能给自己加预算。
#[derive(Debug, Deserialize)]
pub(crate) struct RenewRequest {
    pub max_runs: u32,
    pub max_seconds: u64,
    pub max_cost_micros: u64,
    /// 谁续的。
    #[serde(default = "owner_actor")]
    pub actor: String,
    /// 为什么续（必填：续预算等于允许它再花钱）。
    pub reason: String,
}

pub(crate) async fn renew_budget(
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(request): Json<RenewRequest>,
) -> Result<Json<Value>, ApiError> {
    let pool = database_pool()?;
    let uuid = uuid::Uuid::parse_str(&id)
        .map_err(|_| ApiError::bad_request(format!("id 不是合法 uuid：{id}")))?;
    let Some(mut entry) = task_entry_store::get(pool, uuid)
        .await
        .map_err(|error| ApiError::internal_explained(format!("读条目失败：{error}")))?
    else {
        return Err(ApiError::bad_request(format!("没有这条条目：{id}")));
    };
    let budget = yunxi_core::task_entry::TaskBudget {
        max_runs: request.max_runs,
        max_duration: std::time::Duration::from_secs(request.max_seconds),
        max_cost_micros: request.max_cost_micros,
    };
    let before = entry.budget().max_runs;
    entry
        .renew_budget(
            budget,
            request.actor.clone(),
            request.reason.clone(),
            chrono::Utc::now(),
        )
        .map_err(|error| ApiError::bad_request(format!("续不了：{error}")))?;
    task_entry_store::save(pool, &entry)
        .await
        .map_err(|error| ApiError::internal_explained(format!("落盘失败：{error}")))?;
    // **点名类型**（§9.170）：门禁按"有没有别的模块引用这个名字"记账；而这里点名也更清楚——
    // 返回的就是那一行续预算记录本身。
    let renewals: &[yunxi_core::task_entry::BudgetRenewal] = entry.renewals();
    let last = renewals.last();
    Ok(Json(json!({
        "id": entry.id().to_string(),
        "from_max_runs": before,
        "to_max_runs": entry.budget().max_runs,
        "renewals": renewals.len(),
        "actor": last.map(|one| one.actor.clone()),
        "at": last.map(|one| one.at.to_rfc3339()),
        "reason": request.reason,
    })))
}
