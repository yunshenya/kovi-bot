//! **执行器**：把一个 `running` 条目的验证器真跑一遍，并记进它的 `history`（计划 §7.3）。
//!
//! # 这一块为什么这么小
//!
//! 计划把"技能"定义得很紧：**通过过验证器的任务条目 + 执行轨迹**。所以这里不做别的，
//! 只做三件事，顺序固定：
//!
//! 1. **门**：条目得是在跑（`TaskStatus::Running`）、且没超预算（`can_run`）；
//! 2. **判定**：按条目挂的验证器名字，去 `hygiene_verifiers::verdicts` 那一批里取它的判定
//!    ——**判定不是这里算的**，这里只负责"取到那一条"（谁算判定是验证器的职责，
//!    两件事混在一起，日后就会出现"执行成功但没法验证"的条目）；
//! 3. **记账**：把这次执行（时间/动作/结果/判定/花费）追加进 `history` 并落库。
//!
//! # 一条刻意的保守
//!
//! 一次 `run_once` **只跑一个验证器、只记一条历史**。没有循环、没有重试、没有自己续跑。
//! 第 5 步的纪律是"**行动空间只能与验证器同步放宽**"（§8.3）——在只有一个验证器族的现在，
//! 一个条目一次跑一件事，正是这条纪律的形状。

use chrono::Utc;
use sqlx_postgres::PgPool;
use uuid::Uuid;

use super::hygiene_verifiers;
use super::task_entry_store;
use yunxi_core::task_entry::{RunTrigger, TaskRunRecord, TaskRunRefusal};

/// 跑一次的结果（给调用方看的三个数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOutcome {
    pub run_index: usize,
    pub max_runs: u32,
    /// 判定（规范拼写：`pass` / `fail` / `inconclusive`）。
    pub verdict: String,
    /// 这一条验证器说的判据（人写的 checks），失败时用它解释。
    pub checks: String,
    /// 还能不能再跑（预算与状态两道门一起看）。
    pub can_run_again: bool,
}

/// 跑一次被拒的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunRefused {
    NotFound,
    /// 状态不对或预算用尽——原样带出 `can_run` 的拒绝理由（不重新解释一遍）。
    NotRunnable(TaskRunRefusal),
    /// 条目挂的验证器这一轮**没在判定列表里**（注册过但这次没跑，或名字对不上）。
    VerdictMissing {
        verifier: String,
    },
    /// 读/写库失败。
    Storage(String),
}

/// 按条目挂的验证器跑一次，并把这次执行记进 `history`。
pub(crate) async fn run_once(
    pool: &PgPool,
    id: Uuid,
    trigger: RunTrigger,
) -> Result<RunOutcome, RunRefused> {
    let Some(mut entry) = task_entry_store::get(pool, id)
        .await
        .map_err(|error| RunRefused::Storage(error.to_string()))?
    else {
        return Err(RunRefused::NotFound);
    };
    // 门：状态与预算。`can_run` 是主管用的那一道，这里不再自己写一遍判断。
    entry.can_run(Utc::now()).map_err(RunRefused::NotRunnable)?;

    // 判定：去这一轮算出来的那批里取。取不到就是"没在跑"，不是"通过"。
    let verifier = entry.verifier().to_owned();
    let verdicts = hygiene_verifiers::verdicts(pool, Utc::now()).await;
    let Some((spec, verdict)) = verdicts
        .into_iter()
        .find(|(spec, _)| spec.name() == verifier)
    else {
        return Err(RunRefused::VerdictMissing { verifier });
    };

    let checks = spec.checks.to_owned();
    entry.record(TaskRunRecord::new(
        Utc::now(),
        entry.action_set().to_vec(),
        format!("按验证器 {verifier} 跑了一次"),
        &verdict,
        0,
        trigger,
    ));
    task_entry_store::save(pool, &entry)
        .await
        .map_err(|error| RunRefused::Storage(error.to_string()))?;

    // 跑完再问一次"还能不能再跑"：预算刚好用尽时，这一格要如实说不能。
    let can_run_again = entry.can_run(Utc::now()).is_ok();
    Ok(RunOutcome {
        run_index: entry.history().len(),
        max_runs: entry.budget().max_runs,
        verdict: verdict.as_str().to_owned(),
        checks,
        can_run_again,
    })
}

/// 一轮**批量执行**的结果（给日志与端点看）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunBatch {
    pub ran: Vec<(String, String)>,     // (意图, 判定)
    pub refused: Vec<(String, String)>, // (意图, 拒绝原因)
    /// 跳过的：验证器不在"可以自动跑"的那一档里（见下）。
    pub skipped: Vec<String>,
}

/// 跑一遍**所有在跑的条目**——第 5 步验收那句"每周有**自发起**且通过验证器的任务"要的就是它。
///
/// # 为什么只跑验证器注册表里认得的那一档
///
/// §8.3 的纪律：**行动空间只能与验证器同步放宽**。D1/D3 那类"查一下、判一下"的验证器
/// （不变量、集合相等）自动跑是安全的；而 D2 的探针会**植入再删除**（真写她的记忆），
/// 那种副作用不该在没有人的时候发生 ⇒ 它留在人工触发的那个端点上。
///
/// # `trigger` 为什么是参数、而且**刻意不给默认值**
///
/// 这一批有**两个**入口，走的是同一条代码路径，但记进 `history` 的那一格必须分得开：
///
/// - 维护轮自己转到的（`bridge::observe_maintenance_tick`）⇒ `RunTrigger::Automatic`，
///   **这才是"自发起"**；
/// - 管理端的 `POST /api/tasks/run-due`（`admin::task_api::run_due`）⇒ `RunTrigger::Manual`，
///   那是**人点的按钮**。
///
/// 第 5 步的两条读数只认 `automatic`（`scripts/verify-task-entries.sh` 的"自发起"那一格、
/// `eval_metrics` 的 `self_initiated_verified_tasks`）。所以这一格**由调用方点名**：
/// 此前这里写死 `Automatic`，人点一下 `run-due` 就凭空多出"自发起"——正是"绿在错误的原因上"。
/// 不给默认值是同一个理由的另一面：默认值等于"谁忘了传就按自发起记"，那是同一个错的形状；
/// 调用方必须自己说清"这一批是谁点起来的"。
pub(crate) async fn run_running_entries(pool: &PgPool, trigger: RunTrigger) -> RunBatch {
    let mut batch = RunBatch::default();
    let entries = match task_entry_store::list(pool).await {
        Ok(entries) => entries,
        Err(error) => {
            batch.skipped.push(format!("读条目不成功：{error}"));
            return batch;
        }
    };
    let allowed: Vec<&str> = super::hygiene_verifiers::registry().names();
    for entry in entries {
        if entry.status() != yunxi_core::task_entry::TaskStatus::Running {
            continue;
        }
        if !allowed.contains(&entry.verifier()) {
            batch.skipped.push(format!(
                "{}（验证器 {} 不在可自动跑的那一档）",
                entry.intent(),
                entry.verifier()
            ));
            continue;
        }
        // 触发来源**由调用方点名**，这里一个都不许写死（理由见函数文档）：
        // 维护轮传 `Automatic`（"自发起"），人点的批量入口传 `Manual`。
        match run_once(pool, entry.id().as_uuid(), trigger).await {
            Ok(outcome) => batch.ran.push((entry.intent().to_owned(), outcome.verdict)),
            Err(refused) => batch
                .refused
                .push((entry.intent().to_owned(), format!("{refused:?}"))),
        }
    }
    batch
}
