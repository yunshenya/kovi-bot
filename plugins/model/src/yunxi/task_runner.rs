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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yunxi::hygiene_verifiers::WIRE_AUDIT_RETENTION;
    use std::time::Duration;
    use yunxi_core::task_entry::{
        Reversibility, TaskBudget, TaskEntry, TaskEntryDraft, TaskProvenance, TaskStatus,
    };

    /// 生产部分的**代码**：顶层测试模块（`#[cfg(test)]` + 顶格的 `mod tests {`）之前的那一段，
    /// 并且去掉行注释。
    ///
    /// - 测试模块里当然会引用那些名字（它正是来判它们的）——把测试自己也扫进来，
    ///   这条判据就会在"它本该红的时候"被自己找的字符串喂绿；
    /// - 文档注释里会写 `RunTrigger::Automatic` 这样的名字来解释判据，那不是在写死触发来源
    ///   （`scripts/ci-check-wired.sh` 剥注释是同一个理由）。
    ///
    /// 锚点带上顶格的 `mod tests {`：`#[cfg(test)]` 在桥接那些大文件里还出现在**函数/结构体
    /// 内部**（缩进的），只按它切会把生产代码切掉一半（第一版就是这么错的）。
    fn production_code(source: &str) -> String {
        let at = source
            .find("\n#[cfg(test)]\nmod tests {")
            .unwrap_or(source.len());
        source[..at]
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 去掉全部空白，再把尾逗号抹掉后统一成 `,)` → `)`。
    ///
    /// rustfmt 会在多行调用里补一个尾逗号，而判据要的是"传进去的是什么"，
    /// 不是"它怎么折的行"。
    fn squeezed(source: &str) -> String {
        source
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>()
            .replace(",)", ")")
    }

    /// 取一个顶层函数的函数体：从签名那一行到下一个**行首的** `}`。
    ///
    /// 只认行首的花括号：顶层项的收尾一定是列 0 的 `}`，而函数体内部的括号都是缩进的
    /// （rustfmt 说了算，CI 有 `cargo fmt --all -- --check` 兜着）。
    fn top_level_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("源码里找不到 `{signature}`：这条判据的前提没了"));
        let rest = &source[start..];
        let end = rest
            .find("\n}\n")
            .unwrap_or_else(|| panic!("`{signature}` 的收尾（行首的 `}}`）没找到"));
        &rest[..end]
    }

    /// **每一个批量入口都点名自己的触发来源。**
    ///
    /// 三条判据，对应三个调用点：
    ///
    /// 1. 执行器**自己一次都不许点名**触发来源——它只把调用方给的那一个原样交下去；
    /// 2. 人点的那个入口（`admin::task_api::run_due`，即 `POST /api/tasks/run-due`）点名 `Manual`；
    /// 3. 维护轮那个入口（`bridge::observe_maintenance_tick`）点名 `Automatic`。
    ///
    /// # 为什么扫源码，而不是写行为用例
    ///
    /// `run_running_entries` 的第一件事就是读库，行为用例必须带 Postgres（`#[ignore]`），
    /// 而 `#[ignore]` 只在 CI 那一份**手写的**真库门禁名单里跑（`.github/workflows/ci.yml`
    /// 的 `--ignored --exact` 那一段）。"调用点传了什么"本来也是源码里的事实，
    /// 扫源码既更直接，又跑在默认的 `cargo test` 里——执行器一旦被改回写死，
    /// 这一步当场就红，不用等真库那一格。真库那一格由
    /// [`the_batch_records_the_trigger_its_caller_named`] 兜着（它验的是"库里长什么样"）。
    ///
    /// 变异验证（§1.2）：把 `run_due` 的 `Manual` 改回 `Automatic` ⇒ 第 2 条红；
    /// 把执行器里的 `trigger` 换回写死的 `RunTrigger::Automatic` ⇒ 第 1 条红。
    #[test]
    fn every_batch_call_site_names_its_own_trigger() {
        let runner = production_code(include_str!("task_runner.rs"));
        let admin = production_code(include_str!("../admin/task_api.rs"));
        let bridge = production_code(include_str!("bridge.rs"));

        // ① 执行器不许自己点名：写死 `Automatic` 就是原缺陷——人点一下按钮也会变成"自发起"。
        assert!(
            !runner.contains("RunTrigger::"),
            "执行器里出现了 `RunTrigger::`：触发来源必须由调用方点名、原样传下去；\
             在这里写死（尤其是 `Automatic`）会让 `run-due` 这个**人点的**入口也记成『自发起』"
        );
        assert!(
            squeezed(&runner).contains("run_once(pool,entry.id().as_uuid(),trigger)"),
            "执行器没有把参数 `trigger` 交给 `run_once`——它必须原样传下去，不许在这里挑一个"
        );

        // ② 人点的批量入口：`run-due` 是人按下去的，记 `Manual`。
        let run_due = top_level_body(&admin, "pub(crate) async fn run_due(");
        assert!(
            squeezed(run_due)
                .contains("run_running_entries(pool,yunxi_core::task_entry::RunTrigger::Manual)"),
            "管理端的 `run-due` 必须点名 `Manual`（那是人点的按钮），实际是：\n{run_due}"
        );

        // ③ 维护轮：没有人点按钮，记 `Automatic`——"自发起"指着它。
        let tick = top_level_body(&bridge, "pub(crate) fn observe_maintenance_tick(&self)");
        assert!(
            squeezed(tick).contains(
                "run_running_entries(&pool,yunxi_core::task_entry::RunTrigger::Automatic)"
            ),
            "维护轮必须点名 `Automatic`（没有人点按钮），实际是：\n{tick}"
        );

        // ④ 每个文件只有一处调用：新加的那个也得点名自己的来源，不许绕开这两条判据。
        for (name, source) in [("task_api.rs", admin), ("bridge.rs", bridge)] {
            assert_eq!(
                source.matches("run_running_entries(").count(),
                1,
                "{name} 里 `run_running_entries` 的调用点不止一处：新加的那个也要点名触发来源，\
                 并把它写进这条判据里"
            );
        }
    }

    /// 连上真库并把条目表建出来（行为用例的前提）。
    async fn postgres_pool() -> PgPool {
        use sqlx_postgres::PgPoolOptions;
        let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&database_url)
            .await
            .expect("should connect to PostgreSQL");
        task_entry_store::initialize_schema(&pool)
            .await
            .expect("任务条目表要能建出来");
        pool
    }

    /// 造一条**在跑**的条目：预算 1 次（跑过一遍就停在"用尽"上，不会在下一轮里被再跑一次）。
    async fn running_entry(pool: &PgPool, intent: &str) -> TaskEntry {
        let draft = TaskEntryDraft {
            intent: intent.to_owned(),
            action_set: vec!["memory.list".to_owned()],
            // 挂一个**注册表里真的有**的门禁：执行器只跑"可以自动跑"的那一档，
            // 挂个没注册的名字会被 `admit` 拒、也进不了那一档。
            verifier: WIRE_AUDIT_RETENTION.to_owned(),
            budget: TaskBudget {
                max_runs: 1,
                max_duration: Duration::from_secs(60),
                max_cost_micros: 1_000,
            },
            reversibility: Reversibility::Reversible,
            provenance: TaskProvenance {
                registered_by: "trigger-probe".to_owned(),
                registered_at: Utc::now(),
                based_on_run: None,
                proposed_by_agent: None,
            },
        };
        let mut entry = task_entry_store::insert(pool, draft, super::hygiene_verifiers::registry())
            .await
            .expect("条目该入库");
        entry.transition(TaskStatus::Running).expect("草案 → 在跑");
        task_entry_store::save(pool, &entry)
            .await
            .expect("状态该落库");
        entry
    }

    /// 把条目读回来，取**最后一次执行**记下的触发来源。
    async fn last_trigger(pool: &PgPool, entry: &TaskEntry) -> RunTrigger {
        let stored = task_entry_store::get(pool, entry.id().as_uuid())
            .await
            .expect("读得回来")
            .expect("条目还在库里");
        stored
            .history()
            .last()
            .unwrap_or_else(|| panic!("这一批必须真的跑了它，否则下面的断言是空的"))
            .trigger()
    }

    async fn delete_entry(pool: &PgPool, entry: &TaskEntry) {
        sqlx_core::query::query(&format!(
            "DELETE FROM {} WHERE id = $1",
            task_entry_store::TABLE
        ))
        .bind(entry.id().as_uuid())
        .execute(pool)
        .await
        .expect("删掉自己造的行：这条用例不该给别的用例留下『在跑』的条目");
    }

    /// **真库：这一批在库里到底被记成"谁触发的"。**
    ///
    /// 判据落在**落库之后的 `history`** 上，不是 `RunBatch` 的返回值上：第 5 步的两条读数
    /// （`scripts/verify-task-entries.sh` 的"自发起"、`eval_metrics` 的
    /// `self_initiated_verified_tasks`）读的都是库——"调用方以为自己传了什么"不算数，
    /// "库里长什么样"才算数。
    ///
    /// 顺序是有意的：人点的那个条目**先**跑（预算 1 次，跑完就用尽），维护轮那一批
    /// **后**跑——于是第二轮里它只会被拒，不会把自己的记录混进 `automatic` 里。
    ///
    /// 变异验证（§1.2）：把执行器里的 `trigger` 换回写死的 `RunTrigger::Automatic` ⇒
    /// 第一段（`Manual`）红。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_batch_records_the_trigger_its_caller_named() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let pool = postgres_pool().await;
                // 意图带 uuid：库里可能还有别的行，断言只认自己造的这两条。
                let manual_intent = format!("trigger-probe-manual-{}", Uuid::new_v4());
                let human = running_entry(&pool, &manual_intent).await;

                // ① 人点的批量入口：`run-due` 走的就是这一条（同一个函数、同一个参数）。
                let human_batch = run_running_entries(&pool, RunTrigger::Manual).await;
                assert!(
                    human_batch
                        .ran
                        .iter()
                        .any(|(intent, _)| intent == &manual_intent),
                    "人点的那一批必须真的跑了它（否则下面的断言是空的）：{human_batch:?}"
                );
                assert_eq!(
                    last_trigger(&pool, &human).await,
                    RunTrigger::Manual,
                    "人点的批量入口（`/api/tasks/run-due`）记出来的必须是 `manual`；\
                     记成 `automatic` 就是原缺陷：点一下按钮凭空多出『自发起』的读数"
                );

                // ② 维护轮那一批：同一个执行器，但没有人点按钮。
                let automatic_intent = format!("trigger-probe-automatic-{}", Uuid::new_v4());
                let machine = running_entry(&pool, &automatic_intent).await;
                let maintenance_batch = run_running_entries(&pool, RunTrigger::Automatic).await;
                assert!(
                    maintenance_batch
                        .ran
                        .iter()
                        .any(|(intent, _)| intent == &automatic_intent),
                    "维护轮那一批必须真的跑了它：{maintenance_batch:?}"
                );
                assert_eq!(
                    last_trigger(&pool, &machine).await,
                    RunTrigger::Automatic,
                    "维护轮自己转到的那一批记出来的必须是 `automatic`（没有人点按钮）"
                );

                // ③ 第二轮的 `Automatic` 不许把第一轮那条 `Manual` 的记录改写掉
                //    （它预算用尽，只该被拒）。
                assert!(
                    maintenance_batch
                        .refused
                        .iter()
                        .any(|(intent, _)| intent == &manual_intent),
                    "预算 1 次的人点条目在第二轮里只该被拒：{maintenance_batch:?}"
                );
                assert_eq!(
                    last_trigger(&pool, &human).await,
                    RunTrigger::Manual,
                    "第二轮的 `Automatic` 不许改写上一轮记下的 `manual`"
                );

                for entry in [&human, &machine] {
                    delete_entry(&pool, entry).await;
                }
            });
    }
}
