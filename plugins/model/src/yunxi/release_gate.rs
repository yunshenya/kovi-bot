//! **停止条件**：什么情况下**不许**再发布（计划第 6 步 / §7.2）。
//!
//! # 为什么它长在账本上
//!
//! 第 1 步就把"每个判定一行"的账本建好了（`yunxi_verifier_verdicts`）。停止条件不需要
//! 新数据——它只是**换一个读者**：不看"历史上红过几次"，而看"**最近这个窗口里红过没有**"。
//!
//! 这个区别是这一格的全部：
//!
//! - 按"历史红过几次"判 ⇒ 一条三天前的旧账会让它永远红着 ⇒ 人会习惯性忽略它
//!   （§7.2 担心的"退休机制被静默关掉"就是这么开始的）；
//! - 按"**窗口内**红过没有"判 ⇒ 它只在**最近真的有事**的时候拦人，
//!   而那正是"停一停、看一眼"该发生的时刻。
//!
//! # 它拦的是什么、不拦什么
//!
//! 拦：**发布动作**（切资产）。判定在这一刻是可信的：刚刚跑过的门禁说了话。
//! 不拦：聊天、记忆、任务条目的日常执行——那些不该被一个判定卡住（它们各有各的门）。
//!
//! # 三值判定里只有一种该拦人
//!
//! 账本里每一行是三值的（`pass` / `fail` / `inconclusive`），第三值不是装饰：
//! **安静期**里门禁诚实地说"窗口里没有可判的东西"（`cause = 'no_data'`），
//! 那是它工作正常的样子，不是故障（`hygiene_verifiers` 上线时为此误报过一次）。
//!
//! 所以这一格只按 **`fail`** 拦发布，`inconclusive` 单独报一行"判不了"：
//!
//! - 把两者混成"非 `pass`" ⇒ 她只是最近没说话，闸门就长期红着，UI 还告诉她
//!   "有 1 条**失败**判定"——而那条其实什么都没失败。**长期红 + 措辞不实**的闸门
//!   会把人训练成顺手带 `force=true`，那正是本模块要防的事；
//! - 但也不能把它丢掉：连着几轮 `inconclusive` 是"门禁自己失效"的第一个信号，
//!   而那个信号只在这一格露头（聚合指标里看不见）。
//!
//! 这条分野在账本那一层已经划过一次（`verifier_store::GateAlert::is_failure`），
//! 这里跟着它走，不再自己发明第二套口径。
//!
//! # 人可以强行过
//!
//! 停止条件不是"把系统锁死"：知情的人可以带着理由强行切（`force`），
//! 而**那一次会被记进资产审计**（`actor` 里带上说明）——治理的要点是"留下痕迹"，
//! 不是"谁都动不了"。

use chrono::{DateTime, Duration, Utc};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_postgres::{PgPool, PgRow};

/// 默认窗口：最近 24 小时。
pub(crate) const DEFAULT_WINDOW_HOURS: i64 = 24;

/// 明细最多列这么多条。
///
/// 报告要说清"窗口里有多少条"，但不必为此把窗口里的行全拉进内存：它的量随维护轮次
/// 线性增长（一轮一行），而人真正会去看的只有最近几条。**计数不受这个上限约束**，
/// 见 [`ReleaseGate::failure_count`]。
const DETAIL_LIMIT: i64 = 20;

/// 账本里的一行**失败**（`verdict = 'fail'`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateFailure {
    pub verifier: String,
    /// 恒为 `"fail"`。留着它是为了让人（与响应体）看得见这一栏的口径。
    pub verdict: String,
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
}

/// 窗口里**判不了**的一条门禁，以及它判了几次。
///
/// 按门禁归并、不逐行：逐行的话它会随轮次线性增长，而人有用的信息只有
/// "哪条门禁判不了、判了几次"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateUndecided {
    pub verifier: String,
    pub count: i64,
}

/// 发布闸门的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseGate {
    pub window_hours: i64,
    /// 窗口内**真的判成 `fail`** 的那批，最多 [`DETAIL_LIMIT`] 条明细。
    pub failures: Vec<GateFailure>,
    /// 窗口内 `fail` 的**全量**条数：明细有上限，这个数没有。
    pub failure_count: i64,
    /// 窗口内"判不了"的判定。**不拦发布**，但报告里要看得见。
    ///
    /// 口径是"非 `pass` 且非 `fail`"：库里那条 CHECK 现在只允许 `inconclusive`
    /// 走到这里，将来若多出一种判定，它会出现在这一栏，而不是被静默丢掉
    /// （静默丢掉正是这一格从前的毛病）。
    pub undecided: Vec<GateUndecided>,
}

impl ReleaseGate {
    /// **能不能发布**：窗口内一条**真失败**都没有才放行。
    ///
    /// "判不了"不算失败：那是"这一轮没有可判的东西"，把它算成失败会让闸门在她只是
    /// 没说话的时候长期红着——而长期红的闸门等于没有闸门（见模块文档）。
    ///
    /// 判据落在**计数**上而不是明细上：明细有条数上限，计数没有。两者出自同一句 SQL，
    /// 不会互相矛盾。
    #[must_use]
    pub(crate) fn blocked(&self) -> bool {
        self.failure_count > 0
    }

    /// 一句话说明（给日志与响应体用）。
    ///
    /// **"失败"与"判不了"分开说**：把后者写成"失败判定"会让操作者在没事的时候去按
    /// `force=true`，那正是本模块存在的理由被反过来用。两栏都有时两句都出，
    /// 谁也不会被对方吃掉。
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        let note = self.undecided_note();
        let base = if self.failure_count == 0 {
            format!("最近 {} 小时没有失败判定，可以发布", self.window_hours)
        } else {
            format!(
                "最近 {} 小时有 {} 条失败判定，**停止发布**：{}",
                self.window_hours,
                self.failure_count,
                self.listed_failures()
            )
        };
        match note {
            Some(note) => format!("{base}；{note}"),
            None => base,
        }
    }

    /// 点名最近几条失败。明细被 [`DETAIL_LIMIT`] 截断时如实说出来——
    /// 别让"列了 20 个名字"看起来像"一共就 20 条"。
    fn listed_failures(&self) -> String {
        let names: Vec<&str> = self
            .failures
            .iter()
            .map(|failure| failure.verifier.as_str())
            .collect();
        if (names.len() as i64) < self.failure_count {
            return format!("{}（明细只列最近 {} 条）", names.join("、"), names.len());
        }
        names.join("、")
    }

    /// "另有 N 条判不了"那一句；窗口里没有就返回 `None`。
    fn undecided_note(&self) -> Option<String> {
        if self.undecided.is_empty() {
            return None;
        }
        let total: i64 = self.undecided.iter().map(|row| row.count).sum();
        let names: Vec<String> = self
            .undecided
            .iter()
            .map(|row| format!("{}×{}", row.verifier, row.count))
            .collect();
        Some(format!(
            "另有 {total} 条判不了（{}），不算失败、不影响发布",
            names.join("、")
        ))
    }
}

/// 读窗口内的判定，分成**会拦发布的失败**与**要人看见、但不拦发布的判不了**两栏。
///
/// **按"窗口内红过没有"判，而不是"历史上红过几次"**——后者会让一条旧账把闸门
/// 永久锁死，而人很快就会习惯性绕过它。
///
/// 两句查询各守一件事：
///
/// - 拦人那一栏只收 `verdict = 'fail'`（理由见模块文档）。它的**计数与明细同出一句**：
///   `COUNT(*) OVER ()` 在 `LIMIT` **之前**算，所以 [`ReleaseGate::failure_count`]
///   是窗口里的全量，而明细只是最近 [`DETAIL_LIMIT`] 条。以前 `LIMIT 20` 同时管着
///   两件事，于是"窗口里有 40 条"会显示成"有 20 条"。
/// - "判不了"那一栏只计数、不拉明细，见 [`GateUndecided`]。
pub(crate) async fn evaluate(pool: &PgPool, window_hours: i64) -> anyhow::Result<ReleaseGate> {
    let since = Utc::now() - Duration::hours(window_hours.max(1));
    let rows: Vec<PgRow> = query(
        "SELECT verifier, verdict, reason, occurred_at,
                COUNT(*) OVER () AS failures_in_window
           FROM yunxi_verifier_verdicts
          WHERE verdict = 'fail' AND occurred_at >= $1
          ORDER BY occurred_at DESC
          LIMIT $2",
    )
    .bind(since)
    .bind(DETAIL_LIMIT)
    .fetch_all(pool)
    .await?;
    // 一行都没读回来 ⇒ 窗口里就是 0 条；有这个数就不必为计数再跑一句 SQL。
    let failure_count = match rows.first() {
        Some(row) => row.try_get::<i64, _>("failures_in_window")?,
        None => 0,
    };
    let mut failures = Vec::with_capacity(rows.len());
    for row in rows {
        failures.push(GateFailure {
            verifier: row.try_get("verifier")?,
            verdict: row.try_get("verdict")?,
            reason: row.try_get("reason")?,
            at: row.try_get::<DateTime<Utc>, _>("occurred_at")?,
        });
    }
    let undecided_rows: Vec<PgRow> = query(
        "SELECT verifier, COUNT(*) AS undecided
           FROM yunxi_verifier_verdicts
          WHERE verdict <> 'pass' AND verdict <> 'fail' AND occurred_at >= $1
          GROUP BY verifier
          ORDER BY undecided DESC, verifier",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;
    let mut undecided = Vec::with_capacity(undecided_rows.len());
    for row in undecided_rows {
        undecided.push(GateUndecided {
            verifier: row.try_get("verifier")?,
            count: row.try_get("undecided")?,
        });
    }
    Ok(ReleaseGate {
        window_hours,
        failures,
        failure_count,
        undecided,
    })
}

#[cfg(test)]
mod tests {
    use super::super::verifier_store;
    use super::*;
    use sqlx_core::sql_str::AssertSqlSafe;
    use sqlx_postgres::PgPoolOptions;

    /// 夹具：一条 `fail`。名字用来在 summary 里点名。
    fn failure(name: &str) -> GateFailure {
        GateFailure {
            verifier: name.to_owned(),
            verdict: "fail".to_owned(),
            reason: Some("窗口内…".to_owned()),
            at: Utc::now(),
        }
    }

    /// 夹具：手搭一个结论（明细按 [`DETAIL_LIMIT`] 截断，与 `evaluate` 同一条规矩）。
    fn gate(named: &[&str], failure_count: i64, undecided: &[(&str, i64)]) -> ReleaseGate {
        ReleaseGate {
            window_hours: 24,
            failures: named.iter().map(|name| failure(name)).collect(),
            failure_count,
            undecided: undecided
                .iter()
                .map(|(verifier, count)| GateUndecided {
                    verifier: (*verifier).to_owned(),
                    count: *count,
                })
                .collect(),
        }
    }

    /// **窗口内一条都没有才放行**；有一条就拦，而且 summary 里点得出是哪条。
    ///
    /// 变异：把 `self.failure_count > 0` 改成 `self.failure_count > 1` ⇒ 第 2 条断言红。
    #[test]
    fn one_failure_in_the_window_is_enough_to_stop() {
        let clean = gate(&[], 0, &[]);
        assert!(!clean.blocked(), "窗口内没红过 ⇒ 放行");
        assert!(clean.summary().contains("可以发布"));

        let dirty = gate(&["prompt.no_unregistered_system_text"], 1, &[]);
        assert!(dirty.blocked(), "窗口内红过一条 ⇒ 停");
        let summary = dirty.summary();
        assert!(
            summary.contains("prompt.no_unregistered_system_text"),
            "要说清是哪条拦下的，人才知道去看什么：{summary}"
        );
        assert!(summary.contains("停止发布"));
    }

    /// **安静期不是失败。** 缺陷的原形：窗口里全是 `inconclusive`（`no_data`），
    /// 闸门却报"有 1 条**失败**判定"并把发布锁死。
    ///
    /// 变异：把 `blocked()` 改成 `self.failure_count > 0 || !self.undecided.is_empty()`
    /// ⇒ 第 1 条断言红；把"判不了"那一句并进失败那一句 ⇒ 第 4 条断言红。
    #[test]
    fn a_quiet_window_is_reported_as_undecided_not_as_failure() {
        let quiet = gate(&[], 0, &[("hygiene.dialogue_corpus_fresh", 3)]);
        assert!(!quiet.blocked(), "判不了不是失败，不该拦发布");
        let summary = quiet.summary();
        assert!(summary.contains("可以发布"), "{summary}");
        assert!(
            summary.contains("没有失败判定"),
            "一条失败都没有时就得这么说，不许把判不了写成失败：{summary}"
        );
        assert!(summary.contains("3 条判不了"), "判不了要看得见：{summary}");
        assert!(
            summary.contains("hygiene.dialogue_corpus_fresh×3"),
            "要点名是哪条判不了、判了几次：{summary}"
        );
        assert!(!summary.contains("停止发布"), "没事就是没事：{summary}");
    }

    /// 两栏同时在时谁也不吃谁：失败照拦，判不了照报。
    #[test]
    fn a_failure_and_an_undecided_row_are_reported_side_by_side() {
        let gate = gate(
            &["prompt.no_unregistered_system_text"],
            1,
            &[("hygiene.dialogue_corpus_fresh", 2)],
        );
        assert!(gate.blocked());
        let summary = gate.summary();
        assert!(summary.contains("有 1 条失败判定"), "{summary}");
        assert!(summary.contains("停止发布"), "{summary}");
        assert!(
            summary.contains("另有 2 条判不了"),
            "判不了不许被失败吃掉：{summary}"
        );
        assert!(summary.contains("不算失败"), "要写清它不拦发布：{summary}");
    }

    /// **报出来的条数不受明细上限影响。** 以前 `LIMIT 20` 同时管着计数与明细，
    /// 于是"窗口里有 25 条"会显示成"有 20 条"。
    ///
    /// 变异：把 `summary()` 里的 `self.failure_count` 换成 `self.failures.len()`
    /// ⇒ 第 1 条断言红。
    #[test]
    fn the_reported_count_is_not_capped_by_the_detail_limit() {
        let listed: Vec<String> = (1..=DETAIL_LIMIT)
            .map(|index| format!("probe.failure.{index:02}"))
            .collect();
        let names: Vec<&str> = listed.iter().map(String::as_str).collect();
        let gate = gate(&names, DETAIL_LIMIT + 5, &[]);
        assert_eq!(
            gate.failures.len(),
            DETAIL_LIMIT as usize,
            "明细守着自己的上限"
        );
        let summary = gate.summary();
        assert!(
            summary.contains(&format!("有 {} 条失败判定", DETAIL_LIMIT + 5)),
            "计数是全量，不是明细那 20 条：{summary}"
        );
        assert!(
            summary.contains(&format!("明细只列最近 {DETAIL_LIMIT} 条")),
            "截断了就要说出来，否则 20 个名字看起来像一共 20 条：{summary}"
        );
    }

    /// **真库：闸门只按 `fail` 拦人，`inconclusive` 单独报一行。**
    ///
    /// 盯的是整条读账本的链路——"SQL 里写了什么"不算数，"库里长什么样、结论是什么"
    /// 才算数：
    ///
    /// 1. 安静期（只有 `inconclusive` / `no_data`）⇒ **放行**，且报告不许说成"失败判定"；
    /// 2. 真失败进来 ⇒ 拦人，点得出名字，判不了那一栏还在；
    /// 3. 明细有上限、计数没有：25 条失败要报 26（含第 2 步那条），不是 20；
    /// 4. 窗口外的旧账不算（"最近红过没有"，不是"历史上红过几次"）。
    ///
    /// 变异：把 `WHERE verdict = 'fail'` 改回 `verdict <> 'pass'` ⇒ 第 1 段红
    /// （安静期会被判成"窗口里有 3 条失败"，而那三条什么都没失败）。
    ///
    /// 它长在一个**本用例独占的 schema** 里（单连接池 + `SET search_path`，与
    /// `hygiene_verifiers` 那条真库用例同一手法）：开发库那张账本本来就有行落在
    /// 24 小时窗口内，不隔离的话每一条断言都在跟别人对拍。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_release_gate_only_blocks_on_real_failures() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                // `max_connections(1)`：`SET search_path` 是 session 变量，得保证后面
                // 每一句都走同一条连接，schema 才算真的切过去了。
                let pool = PgPoolOptions::new()
                    .max_connections(1)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                // 上一轮跑到一半崩掉会留下残留行，而窗口是"最近 24 小时"——
                // 不清掉的话，这一次跑出来的结论是上一次的行给的。
                query("DROP SCHEMA IF EXISTS release_gate_probe CASCADE")
                    .execute(&pool)
                    .await
                    .expect("should clear the probe schema left behind");
                query("CREATE SCHEMA release_gate_probe")
                    .execute(&pool)
                    .await
                    .expect("should create the probe schema");
                query("SET search_path TO release_gate_probe")
                    .execute(&pool)
                    .await
                    .expect("should switch to the probe schema");
                verifier_store::initialize_schema(&pool)
                    .await
                    .expect("should create the verdict ledger");

                /// 夹具：记一行判定。非 `pass` 必须带理由，库上那条 CHECK 会拒收空理由。
                async fn record(
                    pool: &PgPool,
                    run_id: uuid::Uuid,
                    verifier: &str,
                    verdict: &str,
                    cause: Option<&str>,
                    occurred_at: DateTime<Utc>,
                ) {
                    query(AssertSqlSafe(format!(
                        "INSERT INTO {} (
                            occurred_at, run_id, verifier, kind, verdict, cause, reason, checks
                         ) VALUES ($1,$2,$3,'invariant',$4,$5,$6,'c')",
                        verifier_store::TABLE
                    )))
                    .bind(occurred_at)
                    .bind(run_id)
                    .bind(verifier)
                    .bind(verdict)
                    .bind(cause)
                    .bind(format!("真库夹具：{verifier} 这一轮是 {verdict}"))
                    .execute(pool)
                    .await
                    .expect("should record a verdict");
                }

                let corpus_gate = "hygiene.dialogue_corpus_fresh";
                let prompt_gate = "prompt.no_unregistered_system_text";
                let now = Utc::now();
                let run_id = uuid::Uuid::new_v4();

                // 1. 安静期：连着三轮"窗口里没有可判的东西"。这正是那条缺陷的形状。
                for round in 0..3i64 {
                    record(
                        &pool,
                        run_id,
                        corpus_gate,
                        "inconclusive",
                        Some("no_data"),
                        now - Duration::minutes(round),
                    )
                    .await;
                }
                let quiet = evaluate(&pool, DEFAULT_WINDOW_HOURS)
                    .await
                    .expect("闸门应读得出结论");
                assert!(!quiet.blocked(), "安静期判不了不是失败，闸门不许红");
                assert!(quiet.failures.is_empty(), "失败那一栏不许收 inconclusive");
                assert_eq!(quiet.failure_count, 0, "计数也不许把判不了算进去");
                assert_eq!(quiet.undecided.len(), 1, "判不了按门禁归并成一条");
                assert_eq!(quiet.undecided[0].verifier, corpus_gate);
                assert_eq!(quiet.undecided[0].count, 3, "三轮判不了就要报 3");
                let summary = quiet.summary();
                assert!(summary.contains("可以发布"), "{summary}");
                assert!(
                    summary.contains("没有失败判定"),
                    "没事的时候不许把判不了说成失败：{summary}"
                );
                assert!(summary.contains("3 条判不了"), "判不了要看得见：{summary}");
                assert!(!summary.contains("停止发布"), "没事就是没事：{summary}");

                // 2. 一条真失败 ⇒ 拦人、点名，且判不了那一栏还在。
                record(&pool, run_id, prompt_gate, "fail", None, now).await;
                let dirty = evaluate(&pool, DEFAULT_WINDOW_HOURS)
                    .await
                    .expect("闸门应读得出结论");
                assert!(dirty.blocked(), "窗口里有真失败 ⇒ 停");
                assert_eq!(dirty.failure_count, 1);
                assert_eq!(dirty.failures.len(), 1);
                assert_eq!(dirty.failures[0].verifier, prompt_gate);
                assert_eq!(dirty.failures[0].verdict, "fail", "这一栏的口径就是 fail");
                assert_eq!(dirty.undecided.len(), 1, "失败进来不该把判不了挤掉");
                let summary = dirty.summary();
                assert!(summary.contains("有 1 条失败判定"), "{summary}");
                assert!(summary.contains("停止发布"), "{summary}");
                assert!(summary.contains(prompt_gate), "要点名是哪条拦下的：{summary}");
                assert!(summary.contains("另有 3 条判不了"), "两栏要分开说：{summary}");

                // 3. 计数不被明细上限截断：一次塞 25 条失败（上面那条之外）。
                query(AssertSqlSafe(format!(
                    "INSERT INTO {table} (
                        occurred_at, run_id, verifier, kind, verdict, reason, checks
                     )
                     SELECT $1 - (n * INTERVAL '1 second'), $2, $3, 'invariant', 'fail', '批量夹具', 'c'
                       FROM generate_series(1, 25) AS n",
                    table = verifier_store::TABLE
                )))
                .bind(now)
                .bind(run_id)
                .bind("probe.burst_of_failures")
                .execute(&pool)
                .await
                .expect("should record a burst of failures");
                let burst = evaluate(&pool, DEFAULT_WINDOW_HOURS)
                    .await
                    .expect("闸门应读得出结论");
                assert_eq!(burst.failure_count, 26, "计数是窗口里的全量（25 + 第 2 步那条）");
                assert_eq!(burst.failures.len(), DETAIL_LIMIT as usize, "明细守着自己的上限");
                let summary = burst.summary();
                assert!(
                    summary.contains("有 26 条失败判定"),
                    "以前这里会显示成 20：{summary}"
                );
                assert!(
                    summary.contains(&format!("只列最近 {DETAIL_LIMIT} 条")),
                    "截断了就要说出来：{summary}"
                );

                // 4. 窗口外的旧账不算：闸门判的是"最近红过没有"，不是"历史上红过几次"。
                let stale = now - Duration::hours(DEFAULT_WINDOW_HOURS + 1);
                record(&pool, run_id, prompt_gate, "fail", None, stale).await;
                let after_stale = evaluate(&pool, DEFAULT_WINDOW_HOURS)
                    .await
                    .expect("闸门应读得出结论");
                assert_eq!(
                    after_stale.failure_count, 26,
                    "窗口外的旧账不许把闸门一直焊死"
                );

                query("DROP SCHEMA release_gate_probe CASCADE")
                    .execute(&pool)
                    .await
                    .expect("should drop the probe schema");
            });
    }
}
