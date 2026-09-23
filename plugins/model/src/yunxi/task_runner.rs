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
use yunxi_core::task_entry::{TaskRunRecord, TaskRunRefusal};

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
pub(crate) async fn run_once(pool: &PgPool, id: Uuid) -> Result<RunOutcome, RunRefused> {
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
