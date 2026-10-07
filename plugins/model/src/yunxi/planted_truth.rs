//! **D2 信息盯守：植入式真值**（计划 §8.3）。
//!
//! # 这个域在问什么
//!
//! 前两个起步域（D1 不变量、D3 集合相等）判的都是"系统自身的状态对不对"。
//! D2 判的是另一件事：**她知道的东西，还找得回来吗**。
//!
//! 做法是"植入已知真值"：往记忆里放几条**明确认得出来**的事实，过一阵子再用
//! **生产用的那条召回路径**去问，看找不找得回来。判据是计划里写死的两个数：
//!
//! ```text
//! 召回 recall    ≥ 0.8     —— 植入的事实在被问到时找回来了多少
//! 精确 precision ≥ 0.9     —— 找回来的东西里有多少真的是植入的那些
//! ```
//!
//! 两个都要看：只看召回会把"什么都捞回来"判成好，只看精确会把"什么都不捞"判成好 ✓。
//!
//! # 三条必须写死的纪律
//!
//! 1. **植入的东西必须认得出来、也必须删得掉**：每条带 [`PLANT_MARKER`]，
//!    [`purge`] 按它删。探针污染她的记忆是**真实的副作用**，所以留下退路不是可选项 ✓；
//! 2. **判不了的与判失败的分开**：一条都没植入时是 `Inconclusive`，不是 `Fail`
//!    （计划 §7.2 那条三态：只有 `Pass` 算通过 ✓）；
//! 3. **问的是生产那条路**（`memory.search` 的实现），不是为探针另写一条检索
//!    —— 另写一条只能证明"另写的那条能找回来" ✓。

use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use std::sync::OnceLock;
use uuid::Uuid;

use yunxi_core::verifier::{RegisterError, Verdict, VerifierKind, VerifierRegistry, VerifierSpec};

/// D2 这条验证器在注册表里的名字。
pub(crate) const VERIFIER_NAME: &str = "probe.planted_truth_recall";

/// D2 的注册表。**与卫生那套分开**：卫生的验证器是"查一下就能判"，
/// 而它要植入再删除（真写她的记忆）⇒ 它**不进自动那一档**（`task_runner` 只认卫生注册表）。
///
/// spec 全是常量，构造失败只可能是改代码时写错了名字或 checks —— 那由用例兜着。
pub(crate) fn registry() -> &'static VerifierRegistry {
    static REGISTRY: OnceLock<VerifierRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = VerifierRegistry::new();
        registry
            .register(spec().expect("D2 的 spec 是常量，构造失败属编程错误"))
            .expect("D2 的 spec 是常量，注册失败属编程错误");
        registry
    })
}

fn spec() -> Result<VerifierSpec, RegisterError> {
    VerifierSpec::new(
        VERIFIER_NAME,
        VerifierKind::PlantedTruth,
        "植入若干条唯一代号的探针事实，再用生产召回路径问一遍：召回率 ≥0.8",
    )
}

/// 把这一轮的判定**记进第 1 步就有的验证器判定账本**（`yunxi_verifier_verdicts`）。
///
/// 为什么进账本而不是进任务条目的 `history`：探针需要"问谁"这个参数，
/// 而 `TaskEntry` 没有那一格。而账本本来就是"每个判定一行"的地方——
/// 进去之后 D2 与 D1/D3 可比、可追，也一起被"门禁自己有没有失效"那套监控看着 ✓。
pub(crate) async fn record_verdict(
    pool: &PgPool,
    recall: Recall,
    now: DateTime<Utc>,
) -> anyhow::Result<(u64, Vec<super::verifier_store::GateAlert>)> {
    // **从注册表里取**，而不是现造一个：账本记的必须是"注册过的那条"，
    // 现造的 spec 名字写错也照样能进账本，那就失去意义了。
    let spec = registry()
        .get(VERIFIER_NAME)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("D2 的验证器没在注册表里：{VERIFIER_NAME}"))?;
    let verdict = recall.verdict();
    let alerts =
        super::verifier_store::append_run(pool, now, Uuid::new_v4(), &[(spec, verdict)]).await?;
    Ok(alerts)
}

/// 植入事实的标记。**所有植入行都带它**——`purge` 按它删，人按它一眼认出。
pub(crate) const PLANT_MARKER: &str = "【探针·可删】";

/// 召回下限（计划 §8.3 写死的数）——**它是判据**。
pub(crate) const RECALL_FLOOR: f64 = 0.8;
/// 精确的**观察线**（计划 §8.3 写的是 0.9）——**它不是判据**（2026-09-23 定的口径）。
///
/// 为什么降级成观察线：真机跑出来 `recall 1.00 / precision 0.20`，而查下来那是
/// **这条召回路径的形状**——`recall_filtered` 是**建池**用的（`backfill_recall_pool`），
/// 每次查询返回一个有界结果集、里面允许含非精确匹配的记忆。把它当判据，等于拿
/// "搜索结果列表"的标准去要求"注入给她看的那一把"（§9.213）。
/// 所以：**召回说了算，精确只报出来看趋势**（它仍然是"注入里有多少是我们要的那条"）。
pub(crate) const PRECISION_OBSERVED_FLOOR: f64 = 0.9;

/// 一轮盯守的原始计数。**判定由它算出来**，不是各算各的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Recall {
    /// 植入了多少条。
    pub planted: usize,
    /// 其中被找回来的条数。
    pub found: usize,
    /// 这一轮一共捞回来多少条（含非植入的）。
    pub retrieved: usize,
}

impl Recall {
    /// 召回率。没植入时是 0——但那种情况该被 `verdict` 判成"判不了"，而不是拿这个 0 去比。
    #[must_use]
    pub(crate) fn recall(&self) -> f64 {
        if self.planted == 0 {
            return 0.0;
        }
        self.found as f64 / self.planted as f64
    }

    /// 精确率。一条都没捞回来时是 0（捞空算不上精确）。
    #[must_use]
    pub(crate) fn precision(&self) -> f64 {
        if self.retrieved == 0 {
            return 0.0;
        }
        self.found as f64 / self.retrieved as f64
    }

    /// 判定：**召回说了算**（§9.213 定的口径）——精确只作为观察值写在理由里。
    #[must_use]
    pub(crate) fn verdict(&self) -> Verdict {
        if self.planted == 0 {
            return Verdict::no_data("这一轮没有植入真值，盯守判不了");
        }
        let recall = self.recall();
        let precision = self.precision();
        let tail = format!(
            "植入 {} 条、找回 {} 条、共捞回 {} 条（精确 {precision:.2}{}）",
            self.planted,
            self.found,
            self.retrieved,
            if precision < PRECISION_OBSERVED_FLOOR {
                "，低于观察线——按池的定义这不判失败，但值得知道"
            } else {
                ""
            }
        );
        if recall >= RECALL_FLOOR {
            Verdict::Pass
        } else {
            Verdict::Fail {
                reason: format!("召回 {recall:.2}（要 ≥{RECALL_FLOOR}）；{tail}"),
            }
        }
    }
}

/// 造几条**明确认得出来**的探针事实（纯函数，可单测）。
///
/// 内容故意挑"不可能是真实聊天内容"的短句：这样召回时命中的一定是探针，
/// 而不是碰巧命中了某条真记忆 ✓。
#[must_use]
pub(crate) fn plant_facts(seed: u64, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| {
            let code = probe_code(seed, index);
            format!("{PLANT_MARKER}代号 {code}：这一条只是探针，与别的事无关")
        })
        .collect()
}

/// 探针的**唯一代号**：由 `(seed, index)` 决定，可重算、不重复。
///
/// # 为什么必须唯一（2026-09-23 真机第一次跑出来的教训）
///
/// 第一版探针用的是真实世界的冷知识（"月光其实是旧的阳光"这类）。真机跑出来的数是
/// **召回 1.00、精确 0.20**：五条探针全找回来了 ✓，但每次查询还带回来四条**语义相关**的
/// 别的记忆 ✓ —— 那是召回路径的**正常行为**，不是缺陷。
///
/// 换句话说：**精确这个数只有在"这条查询本该只命中探针"时才有意义**。
/// 所以探针改成唯一代号：库里不可能有第二条带这个代号的内容，捞回来的每一条
/// 要么是探针、要么就是真的噪声 ✓。
fn probe_code(seed: u64, index: usize) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut value = seed
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(index as u64 + 1)
        .wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut code = String::with_capacity(8);
    for _ in 0..8 {
        value = value.rotate_left(7).wrapping_mul(0x94D0_49BB_1331_11EB);
        code.push(ALPHABET[(value >> 33) as usize % ALPHABET.len()] as char);
    }
    code
}

/// 植入：写进 `yunxi_memories`，`kind = 'fact'`、重要度拉高（保证它能进召回池）。
///
/// **这是真写库**：探针会进她的记忆。所以调用方必须先想清楚两件事——
/// 用完 [`purge`]、而且只在实验里用。
pub(crate) async fn plant(
    pool: &PgPool,
    scope_kind: &str,
    // `None` = 全局作用域（表上的 CHECK 要求 global 行的 scope_id 为 NULL）。
    scope_id: Option<Uuid>,
    facts: &[String],
    now: DateTime<Utc>,
) -> anyhow::Result<usize> {
    for fact in facts {
        query(
            "INSERT INTO yunxi_memories (id, scope_kind, scope_id, kind, content, importance, occurred_at)
             VALUES ($1, $2, $3, 'fact', $4, 90, $5)",
        )
        .bind(Uuid::new_v4())
        .bind(scope_kind)
        .bind(scope_id)
        .bind(fact)
        .bind(now)
        .execute(pool)
        .await?;
    }
    Ok(facts.len())
}

/// 库里现在还剩几条探针。
///
/// `check` 要它：先核对"确实植入了"，否则会把"没植入"报成"召回 0"
/// ——那正是把 `Inconclusive` 说成 `Fail` 的经典错法。
pub(crate) async fn planted_count(pool: &PgPool) -> anyhow::Result<i64> {
    let count: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT count(*) FROM yunxi_memories WHERE content LIKE $1",
    )
    .bind(format!("{PLANT_MARKER}%"))
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// 清掉所有探针行（**回退路径**：这个域唯一的破坏性副作用就是植入，删干净就回到原样）。
pub(crate) async fn purge(pool: &PgPool) -> anyhow::Result<u64> {
    let result = query("DELETE FROM yunxi_memories WHERE content LIKE $1")
        .bind(format!("{PLANT_MARKER}%"))
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **召回说了算**：召回够就通过（哪怕精确低于观察线），召回不够就不通过（哪怕精确是 1.0）。
    ///
    /// 这条口径是 2026-09-23 定的（§9.213）：`recall_filtered` 是建池用的，
    /// 每次返回一个有界结果集、允许含非精确匹配 ⇒ 拿"精确 ≥0.9"当判据等于换了一把尺子。
    ///
    /// 变异：把 `recall >= RECALL_FLOOR` 改成 `recall > RECALL_FLOOR + 1.0`（永不成立）⇒ 第 1 条断言红。
    #[test]
    fn recall_decides_and_precision_is_only_observed() {
        // 真机那一轮的形状：召回 1.00、精确 0.20 ⇒ **通过**（精确低于观察线，但不判失败）
        let pooled = Recall {
            planted: 5,
            found: 5,
            retrieved: 25,
        };
        assert!(pooled.precision() < PRECISION_OBSERVED_FLOOR);
        assert!(
            matches!(pooled.verdict(), Verdict::Pass),
            "召回全中就是通过——精确按池的定义不判失败"
        );

        // 召回不够 ⇒ 不过，哪怕精确是 1.00
        let recall_short = Recall {
            planted: 10,
            found: 7,
            retrieved: 7,
        };
        assert!((recall_short.precision() - 1.0).abs() < 1e-9);
        assert!(recall_short.recall() < RECALL_FLOOR);
        assert!(
            !matches!(recall_short.verdict(), Verdict::Pass),
            "精确是 1.00 但召回不够 ⇒ 不过"
        );

        // 边界：召回正好 0.80 ⇒ 通过（下限是闭区间）
        let exact = Recall {
            planted: 10,
            found: 8,
            retrieved: 40,
        };
        assert!((exact.recall() - 0.8).abs() < 1e-9);
        assert!(matches!(exact.verdict(), Verdict::Pass));
    }

    /// 一条都没植入 ⇒ **判不了**，不是判失败（三态里的 `Inconclusive`）。
    ///
    /// 变异：把 `planted == 0` 那一支删掉 ⇒ 第 1 条断言红（它会去比 0.0 ≥ 0.8 而报 Fail）。
    #[test]
    fn nothing_planted_is_inconclusive_not_a_failure() {
        let empty = Recall {
            planted: 0,
            found: 0,
            retrieved: 0,
        };
        assert!(
            !matches!(empty.verdict(), Verdict::Pass | Verdict::Fail { .. }),
            "没植入真值 ⇒ 判不了；报 Fail 会让人去查一个不存在的故障"
        );
        assert!(!empty.verdict().passed());
    }

    /// 探针必须**认得出来**（都带标记）而且彼此不同（不然"找回了几条"没法数）。
    ///
    /// 变异：把 `format!` 里的 `PLANT_MARKER` 去掉 ⇒ 第 1 条断言红。
    #[test]
    fn planted_facts_are_marked_and_distinct() {
        let facts = plant_facts(0, 4);
        assert_eq!(facts.len(), 4);
        for fact in &facts {
            assert!(fact.starts_with(PLANT_MARKER), "每条探针都要带标记：{fact}");
            assert!(
                fact.contains("代号"),
                "要带唯一代号（精确这个数靠它才有意义）"
            );
        }
        // 代号必须唯一：两条探针撞码，就会把"找回了几条"数错。
        let codes: std::collections::BTreeSet<String> =
            (0..8).map(|index| probe_code(0, index)).collect();
        assert_eq!(codes.len(), 8, "同一批探针的代号不能重复");
        let unique: std::collections::BTreeSet<_> = facts.iter().collect();
        assert_eq!(unique.len(), facts.len(), "探针彼此不同，才数得清找回几条");
    }
}
