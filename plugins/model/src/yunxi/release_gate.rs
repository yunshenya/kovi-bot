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

/// 账本里的一行失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateFailure {
    pub verifier: String,
    pub verdict: String,
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
}

/// 发布闸门的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseGate {
    pub window_hours: i64,
    pub failures: Vec<GateFailure>,
}

impl ReleaseGate {
    /// **能不能发布**：窗口内一条失败都没有才放行。
    #[must_use]
    pub(crate) fn blocked(&self) -> bool {
        !self.failures.is_empty()
    }

    /// 一句话说明（给日志与响应体用）。
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        if self.failures.is_empty() {
            return format!("最近 {} 小时没有失败判定，可以发布", self.window_hours);
        }
        let names: Vec<&str> = self
            .failures
            .iter()
            .map(|failure| failure.verifier.as_str())
            .collect();
        format!(
            "最近 {} 小时有 {} 条失败判定，**停止发布**：{}",
            self.window_hours,
            self.failures.len(),
            names.join("、")
        )
    }
}

/// 读窗口内的失败判定。**按"窗口内红过没有"判，而不是"历史上红过几次"**——
/// 后者会让一条旧账把闸门永久锁死，而人很快就会习惯性绕过它。
pub(crate) async fn evaluate(pool: &PgPool, window_hours: i64) -> anyhow::Result<ReleaseGate> {
    let since = Utc::now() - Duration::hours(window_hours.max(1));
    let rows: Vec<PgRow> = query(
        "SELECT verifier, verdict, reason, occurred_at
           FROM yunxi_verifier_verdicts
          WHERE verdict <> 'pass' AND occurred_at >= $1
          ORDER BY occurred_at DESC
          LIMIT 20",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;
    let mut failures = Vec::with_capacity(rows.len());
    for row in rows {
        failures.push(GateFailure {
            verifier: row.try_get("verifier")?,
            verdict: row.try_get("verdict")?,
            reason: row.try_get("reason")?,
            at: row.try_get::<DateTime<Utc>, _>("occurred_at")?,
        });
    }
    Ok(ReleaseGate {
        window_hours,
        failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(name: &str) -> GateFailure {
        GateFailure {
            verifier: name.to_owned(),
            verdict: "fail".to_owned(),
            reason: Some("窗口内…".to_owned()),
            at: Utc::now(),
        }
    }

    /// **窗口内一条都没有才放行**；有一条就拦，而且 summary 里点得出是哪条。
    ///
    /// 变异：把 `!self.failures.is_empty()` 改成 `self.failures.len() > 1` ⇒ 第 2 条断言红。
    #[test]
    fn one_failure_in_the_window_is_enough_to_stop() {
        let clean = ReleaseGate {
            window_hours: 24,
            failures: Vec::new(),
        };
        assert!(!clean.blocked(), "窗口内没红过 ⇒ 放行");
        assert!(clean.summary().contains("可以发布"));

        let dirty = ReleaseGate {
            window_hours: 24,
            failures: vec![failure("prompt.no_unregistered_system_text")],
        };
        assert!(dirty.blocked(), "窗口内红过一条 ⇒ 停");
        let summary = dirty.summary();
        assert!(
            summary.contains("prompt.no_unregistered_system_text"),
            "要说清是哪条拦下的，人才知道去看什么：{summary}"
        );
        assert!(summary.contains("停止发布"));
    }
}
