//! 验证器判定账本：每个门禁每一轮的判定（P0，计划 §7.2）。
//!
//! # 为什么这张表没有保留期
//!
//! 另外两张 P0 日志（请求审计、回合回放）都有 30 天保留期——它们是**训练与分析的
//! 中间产物**。这张不是：它记的是"**门禁本身还成不成立**"。计划里那条警告是
//! "误判通过率到 0.45 时退休机制会被静默关掉，且不出现在任何聚合指标里"，
//! 要防的正是这种**无声失效**，而无声失效只能靠**长期留存的对照**看出来。
//! 量也小：一轮维护每个验证器一行，一天几十行。
//!
//! # 三列约束就是"缺字段的记录被拒收"
//!
//! 建表语句里带两条 `CHECK`：
//!
//! - `verdict` 只能是 `pass` / `fail` / `inconclusive`；
//! - **非 `pass` 必须带 `reason`**。
//!
//! 第二条是这一层最有用的约束：一条没有理由的失败在排查时等于不存在。
//! 约束放在库上而不是只放在 Rust 里，是因为报表、手工 SQL、将来的别的写入方
//! 都会绕过 Rust。
//!
//! # 只追加
//!
//! 只有 INSERT，没有 UPDATE / DELETE。判定是既成事实，改判定等于改历史。

use chrono::DateTime;
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use yunxi_core::verifier::{Verdict, VerifierKind, VerifierSpec};

/// 表名。
pub(super) const TABLE: &str = "yunxi_verifier_verdicts";

/// 判定允许的拼写。与 [`Verdict::as_str`] 必须一致——注释里的 CHECK 与这里
/// 是同一条规则的两种写法，改一处就要改另一处。
const ALLOWED_VERDICTS: [&str; 3] = ["pass", "fail", "inconclusive"];

/// 建表语句。两条 CHECK 见模块文档。
pub(super) fn ddl() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS {TABLE} (
            id          BIGSERIAL PRIMARY KEY,
            occurred_at TIMESTAMPTZ NOT NULL,
            run_id      UUID NOT NULL,
            verifier    TEXT NOT NULL,
            kind        TEXT NOT NULL,
            verdict     TEXT NOT NULL,
            -- 判不了的原因分类（`no_data` / `unavailable`），只有
            -- `verdict = 'inconclusive'` 时非空。分开存是因为自监控门禁要按它
            -- 决定该不该报警：安静期的"没数据"不是故障。
            cause       TEXT,
            reason      TEXT,
            checks      TEXT NOT NULL,
            created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            CONSTRAINT {TABLE}_verdict_known
                CHECK (verdict IN ('pass', 'fail', 'inconclusive')),
            CONSTRAINT {TABLE}_non_pass_needs_reason
                CHECK (verdict = 'pass' OR reason IS NOT NULL),
            CONSTRAINT {TABLE}_cause_known
                CHECK (cause IS NULL OR cause IN ('no_data', 'unavailable'))
        )"#
    )
}

/// 附加式迁移：老库补 `cause` 一列，并补上取值约束。
///
/// 约束用 `DO` 块是因为 PostgreSQL **没有 `ADD CONSTRAINT IF NOT EXISTS`**——
/// 直接写会在第二次启动时报 `duplicate_object`，而这类迁移必须幂等
/// （每次启动都会跑一遍）。
pub(super) const COLUMN_MIGRATIONS: [&str; 2] = [
    "ALTER TABLE yunxi_verifier_verdicts ADD COLUMN IF NOT EXISTS cause TEXT",
    "DO $$ BEGIN
        ALTER TABLE yunxi_verifier_verdicts
            ADD CONSTRAINT yunxi_verifier_verdicts_cause_known
            CHECK (cause IS NULL OR cause IN ('no_data', 'unavailable'));
     EXCEPTION WHEN duplicate_object THEN NULL;
     END $$",
];

/// 按验证器看历史（"哪条判据在红"）与按轮次取回（"这一轮跑了什么"）的索引。
pub(super) const INDEXES: [&str; 2] = [
    "CREATE INDEX IF NOT EXISTS yunxi_verifier_verdicts_gate_idx
     ON yunxi_verifier_verdicts (verifier, occurred_at DESC)",
    "CREATE INDEX IF NOT EXISTS yunxi_verifier_verdicts_run_idx
     ON yunxi_verifier_verdicts (run_id)",
];

/// 建表（幂等）。
pub(super) async fn initialize_schema(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
    query(&ddl()).execute(pool).await?;
    // 老库补列与约束：`CREATE TABLE IF NOT EXISTS` 不会改动已存在的表。
    for statement in COLUMN_MIGRATIONS {
        query(statement).execute(pool).await?;
    }
    for statement in INDEXES {
        query(statement).execute(pool).await?;
    }
    Ok(())
}

/// 落**一轮**的全部判定。调用方负责 best-effort。
///
/// 一轮的所有行共用一个 `run_id`，且**在一个事务里写完**：写一半的轮次会留下
/// "有些门禁没跑"的假象，而"门禁没跑"正是这张表要盯的信号——不能自己制造它。
///
/// 本轮有非 `pass` 的判定时一并返回 `Ok((inserted, alerts))`。
///
/// `alerts` 里**带判定与理由**，而不是光给一串名字：调用方要把它写进日志，
/// 否则红门禁只躺在库里没人会去看。而且 `Fail` 与 `Inconclusive` 必须分开——
/// 把它们合成一个"未通过"列表，会让"判不了"在日志里长得像"出事了"，
/// **而这两件事要采取的行动完全不同**（一个是去查数据，一个是去修门禁）。
/// 这个混淆我在本会话里犯过两次，线上日志里也真的出现过一次。
pub(super) async fn append_run(
    pool: &PgPool,
    occurred_at: DateTime<chrono::Utc>,
    run_id: uuid::Uuid,
    verdicts: &[(VerifierSpec, Verdict)],
) -> Result<(u64, Vec<GateAlert>), sqlx_core::error::Error> {
    if verdicts.is_empty() {
        // 注册表为空是**配置问题**，不是"这轮全绿"。落 0 行，让上层看得见。
        return Ok((0, Vec::new()));
    }
    let mut transaction = pool.begin().await?;
    let mut inserted = 0u64;
    let mut alerts: Vec<GateAlert> = Vec::new();
    for (spec, verdict) in verdicts {
        debug_assert!(
            ALLOWED_VERDICTS.contains(&verdict.as_str()),
            "判定拼写必须在 CHECK 允许的集合里"
        );
        if !verdict.passed() {
            alerts.push(GateAlert {
                name: spec.name().to_owned(),
                verdict: verdict.as_str(),
                reason: verdict.reason().map(str::to_owned),
            });
        }
        let outcome = query(&format!(
            "INSERT INTO {TABLE} (
                occurred_at, run_id, verifier, kind, verdict, cause, reason, checks
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)"
        ))
        .bind(occurred_at)
        .bind(run_id)
        .bind(spec.name().to_owned())
        .bind(kind_label(spec.kind).to_owned())
        .bind(verdict.as_str().to_owned())
        .bind(verdict.cause().map(|cause| cause.as_str().to_owned()))
        .bind(verdict.reason().map(str::to_owned))
        .bind(spec.checks.to_owned())
        .execute(&mut *transaction)
        .await?;
        inserted += outcome.rows_affected();
    }
    transaction.commit().await?;
    Ok((inserted, alerts))
}

/// 一条**没有通过**的判定：名字 + 判定 + 理由。
///
/// 三样都要：名字用来找门禁，判定用来决定"该去查数据还是该去修门禁"，
/// 理由是人真正要看的那一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateAlert {
    pub(crate) name: String,
    /// `"fail"` 或 `"inconclusive"`——**永远不是 `"pass"`**。
    pub(crate) verdict: &'static str,
    pub(crate) reason: Option<String>,
}

impl GateAlert {
    /// 是不是"真的出事了"（而不是"这一轮判不了"）。
    #[must_use]
    pub(crate) fn is_failure(&self) -> bool {
        self.verdict == "fail"
    }
}

/// 验证器种类的稳定拼写。与 [`VerifierKind::as_str`] 同源，这里只为集中一处调用。
fn kind_label(kind: VerifierKind) -> &'static str {
    kind.as_str()
}
