//! 验证器注册表（P0）：**动作与任务条目的准入判据**。
//!
//! # 为什么要有它
//!
//! 计划里"能力来自环境的成功信号，不来自智能体循环"这一条的落点就是这里：
//! 长时任务失败的主因不是模型笨，而是**验证太弱**——把弱验证器清掉之后同一个模型
//! 掉 8.5 个点。所以准入规则是反过来的：
//!
//! > **没有验证器的条目不许入库**（宁可先人工抽检）。
//!
//! 没有这条，技能库会攒下一批"看起来做过"的条目，而它们的成功与否无人判定；
//! 那正是自生成技能实测 +0.0pp 的形状。
//!
//! # 三条纪律
//!
//! 1. **判定是三态，不是布尔。** [`Verdict::Inconclusive`] 与 [`Verdict::Fail`]
//!    必须分开：验证器说不清时**绝不算通过**，但也不能算失败——它说的是
//!    "这条判据此刻不成立"，而假失败会让退休机制误伤好条目。
//! 2. **验证器不许是模型。** 四类判据（集合相等 / 不变量 / 植入式真值 / 人工抽检）
//!    全部是确定性的、可复算的。让模型当裁判等于把"成功信号"换成"另一个模型的看法"。
//! 3. **门禁要能变红，也要能看出它自己失效。** 见 [`pending_verdicts`]：注册表里
//!    每个验证器**每轮都必须有判定**，没跑的记 [`Verdict::Inconclusive`]。这样
//!    "某个门禁被静默摘掉"会在账本里表现为一串 Inconclusive，而不是消失得无声无息
//!    （计划 §7.2 那条警告：误判通过率到 0.45 时退休机制会被静默关掉，
//!    且不出现在任何聚合指标里）。
//!
//! # 边界
//!
//! 这里只有**判据本身**与**注册表**：动作、任务条目、执行轨迹都是别的模块的事。
//! 注册表不落库——存储归宿主（见 `plugins/model/src/yunxi/verifier_store.rs`）。
//!
//! # 今天实现了哪几个判据（如实记录）
//!
//! [`VerifierKind`] 的四个变体是**词汇表**（计划 §7.2 定死的四类），但 checker 只有
//! **两个有生产者**：
//!
//! | 判据 | checker | 谁在用 |
//! |---|---|---|
//! | 不变量 | [`invariant_count_is_zero`] | 记忆卫生域（D1）：保留期与级联完整性 |
//! | 集合相等 | [`set_equality`] | 记忆卫生域（D1）：P0 各表是否真的建出来了 |
//! | 集合相等（允许清单） | [`allowlist_covers`] | 零提示词闸门：线上只许出现清单内的指令承载点 |
//! | 植入式真值 | [`planted_truth`] + [`ProbeTally`] | 记忆检索的植入式探针（D2）：答案是我们自己埋的，检索质量第一次可以算 |
//! | 人工抽检 | **未实现** | 等第 5 步的 `TaskEntry` 入库闸门 |
//!
//! 后两个不是漏了，是**先不写没有生产者的代码**：一个没人调用的 checker
//! 既证明不了自己有用，也会让"这道门到底在不在跑"更难回答。
//! 它们落地时连同各自域的数据源一起进来。

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;

/// 验证器名的长度上限（字符）。名字要落库，给一个明确上限而不是靠库报错。
pub const MAX_VERIFIER_NAME_CHARS: usize = 64;

/// **判不了**的两种原因。
///
/// 分开是因为它们要采取的行动完全不同——而合成一个 `Inconclusive` 会让
/// 自监控门禁（`hygiene.gate_ledger_healthy`）在**安静期误报**：
/// 它只看"连着几轮判不了"，于是把"没数据可判"当成了"这个门禁坏了"。
/// 线上真的这么报过一次。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InconclusiveCause {
    /// **这一轮没有可判的东西**：窗口里没有回合、没有样本。
    ///
    /// 这是**正常**状态（安静期本来就这样），不是故障。它只说明"没人说话"，
    /// 不说明门禁坏了——所以自监控不该对它报警。
    ///
    /// 注意与"不变量"类的区别：`invariant_count_is_zero(0)` 是**空真**（该成立的
    /// 确实成立），可以直接 `Pass`；而"写入还活着吗"这类**活性**判据在没数据时
    /// 无法确认，只能判不了。
    NoData,
    /// **根本问不出去**：查询失败、表不在、依赖不可用。
    ///
    /// 这一种才是"门禁自己失效"的样子。
    Unavailable,
}

impl InconclusiveCause {
    /// 稳定拼写，落库用。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoData => "no_data",
            Self::Unavailable => "unavailable",
        }
    }
}

/// 一个判定。
///
/// 三态见模块文档第 1 条：**只有 [`Verdict::Pass`] 算通过**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 判据成立。
    Pass,
    /// 判据不成立，且原因确定。
    Fail { reason: String },
    /// 这条判据此刻**判不了**（缺输入、依赖不可用、门禁没跑）。
    ///
    /// 与 `Fail` 分开：它既不能算通过，也不该让条目退休。
    /// `cause` 再把"没数据"与"问不出去"分开——见 [`InconclusiveCause`]。
    Inconclusive {
        reason: String,
        cause: InconclusiveCause,
    },
}

impl Verdict {
    /// 只有 `Pass` 是 `true`。**不要用 `!matches!(v, Fail)` 之类的写法代替它。**
    #[must_use]
    pub const fn passed(&self) -> bool {
        matches!(self, Self::Pass)
    }

    /// 稳定拼写，落库与聚合都按它对齐。
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail { .. } => "fail",
            Self::Inconclusive { .. } => "inconclusive",
        }
    }

    /// 判定理由（`Pass` 没有理由）。
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Pass => None,
            Self::Fail { reason } | Self::Inconclusive { reason, .. } => Some(reason),
        }
    }

    /// 门禁自己没跑：与"跑了但判不了"必须能区分开，否则摘掉一个门禁看不出来。
    ///
    /// 归到 [`InconclusiveCause::Unavailable`]：门禁没跑是**要查的故障**，
    /// 不是"这一轮没数据"。
    #[must_use]
    pub fn not_run() -> Self {
        Self::Inconclusive {
            reason: NOT_RUN_REASON.to_owned(),
            cause: InconclusiveCause::Unavailable,
        }
    }

    /// **这一轮没有可判的东西**（安静期）。正常状态，不是故障。
    #[must_use]
    pub fn no_data(reason: impl Into<String>) -> Self {
        Self::Inconclusive {
            reason: reason.into(),
            cause: InconclusiveCause::NoData,
        }
    }

    /// **问不出去**（查询失败、表不在、依赖不可用）。这一种要去修。
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Inconclusive {
            reason: reason.into(),
            cause: InconclusiveCause::Unavailable,
        }
    }

    /// 判不了的原因分类（`Pass` / `Fail` 没有）。
    #[must_use]
    pub const fn cause(&self) -> Option<InconclusiveCause> {
        match self {
            Self::Inconclusive { cause, .. } => Some(*cause),
            _ => None,
        }
    }
}

/// 门禁没跑时写的理由。**常量**：它是查询"哪个门禁被摘了"的锚点。
pub const NOT_RUN_REASON: &str = "verifier did not run this round";

/// 验证器种类（计划 §7.2 的四类）。全部非模型、确定性。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerifierKind {
    /// 集合相等：期望集合与实际集合逐一相等。
    SetEquality,
    /// 不变量：一条必须始终成立的断言（阈值、计数、边界）。
    Invariant,
    /// 植入式真值：先埋一个已知答案，再看它有没有被找回来。
    PlantedTruth,
    /// 人工抽检：只能由人判定。**没有人的结论时一律 Inconclusive。**
    HumanSpotCheck,
}

impl VerifierKind {
    /// 稳定拼写，落库按它对齐。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SetEquality => "set_equality",
            Self::Invariant => "invariant",
            Self::PlantedTruth => "planted_truth",
            Self::HumanSpotCheck => "human_spot_check",
        }
    }
}

impl fmt::Display for VerifierKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 验证器名：稳定标识，改名不改它。
///
/// **不出现在公开面上**：外面只需要拿到字符串（[`VerifierSpec::name`]），
/// 不需要认识这个类型。少一个公开类型就少一份要维护的契约。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct VerifierName(String);

impl VerifierName {
    /// 校验并构造。空名、超长、含控制字符一律拒绝——
    /// 这个名字要进账本，脏名字会让"哪条判据在红"查不出来。
    pub fn new(raw: impl Into<String>) -> Result<Self, RegisterError> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(RegisterError::EmptyName);
        }
        if trimmed.chars().count() > MAX_VERIFIER_NAME_CHARS {
            return Err(RegisterError::NameTooLong {
                limit: MAX_VERIFIER_NAME_CHARS,
            });
        }
        if trimmed.chars().any(char::is_control) {
            return Err(RegisterError::NameHasControlChars);
        }
        if trimmed != raw {
            // 首尾空白会让"同一个验证器"在库里变成两行。
            return Err(RegisterError::NameHasSurroundingWhitespace);
        }
        Ok(Self(trimmed.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VerifierName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// 一条验证器声明：注册表里的条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifierSpec {
    /// 稳定标识（落进账本的就是它）。
    name: VerifierName,
    pub kind: VerifierKind,
    /// 它判定什么。**人读的一句话**：出红的时候第一个看的就是它。
    pub checks: &'static str,
}

impl VerifierSpec {
    /// 稳定标识。落库与查询都用它。
    #[must_use]
    pub fn name(&self) -> &str {
        self.name.as_str()
    }
}

impl VerifierSpec {
    /// 构造。`checks` 不许为空——一个说不出自己判什么的门禁等于没有门禁。
    pub fn new(
        name: impl Into<String>,
        kind: VerifierKind,
        checks: &'static str,
    ) -> Result<Self, RegisterError> {
        if checks.trim().is_empty() {
            return Err(RegisterError::EmptyChecks);
        }
        Ok(Self {
            name: VerifierName::new(name)?,
            kind,
            checks,
        })
    }
}

/// 注册失败的原因。**一律拒收，不静默降级**。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    #[error("验证器名不能为空")]
    EmptyName,
    #[error("验证器名最多 {limit} 个字符")]
    NameTooLong { limit: usize },
    #[error("验证器名不能含控制字符")]
    NameHasControlChars,
    #[error("验证器名首尾不能有空白（会让同一个验证器在库里变成两行）")]
    NameHasSurroundingWhitespace,
    #[error("验证器必须说明它判定什么")]
    EmptyChecks,
    #[error("验证器 {name} 已经注册过")]
    Duplicate { name: String },
}

/// 验证器注册表。
///
/// `BTreeMap` 而不是 `HashMap`：遍历顺序稳定，账本里的行序不会每次都不一样。
#[derive(Debug, Clone, Default)]
pub struct VerifierRegistry {
    specs: BTreeMap<VerifierName, VerifierSpec>,
}

impl VerifierRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册。重名与脏名一律拒绝（见 [`RegisterError`]）。
    pub fn register(&mut self, spec: VerifierSpec) -> Result<(), RegisterError> {
        if self.specs.contains_key(&spec.name) {
            return Err(RegisterError::Duplicate {
                name: spec.name.as_str().to_owned(),
            });
        }
        self.specs.insert(spec.name.clone(), spec);
        Ok(())
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&VerifierSpec> {
        self.specs.get(&VerifierName::new(name).ok()?)
    }

    /// 已注册的验证器名，按字典序。
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.specs.keys().map(VerifierName::as_str).collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.specs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }
}

/// **一轮里每个已注册验证器都要有判定；没跑的记 [`Verdict::not_run`]。**
///
/// 这是"门禁自己失效"唯一的可见信号：某个验证器被摘掉之后，它在账本里不会消失，
/// 而是变成一串 Inconclusive。少了这一步，一个门禁停止生效与它从未存在过
/// 在数据上长得一模一样——计划 §7.2 点名的就是这个盲区。
///
/// `outcomes` 里出现了注册表之外的键会被**忽略**（那是调用方的 bug，
/// 但不该污染这一轮的账本）。返回顺序与 [`VerifierRegistry::names`] 一致。
#[must_use]
pub fn pending_verdicts<'a>(
    registry: &'a VerifierRegistry,
    outcomes: &BTreeMap<String, Verdict>,
) -> Vec<(&'a VerifierSpec, Verdict)> {
    registry
        .specs
        .values()
        .map(|spec| {
            let verdict = outcomes
                .get(spec.name.as_str())
                .cloned()
                .unwrap_or_else(Verdict::not_run);
            (spec, verdict)
        })
        .collect()
}

/// **集合相等**：期望集合与实际集合逐一相等。
///
/// 差集写进理由里——只报"不相等"等于让人再去查一遍。
#[must_use]
pub fn set_equality(expected: &BTreeSet<String>, observed: &BTreeSet<String>) -> Verdict {
    if expected == observed {
        return Verdict::Pass;
    }
    let missing: Vec<&str> = expected.difference(observed).map(String::as_str).collect();
    let unexpected: Vec<&str> = observed.difference(expected).map(String::as_str).collect();
    Verdict::Fail {
        reason: format!(
            "集合不相等：少了 [{}]；多了 [{}]",
            missing.join(", "),
            unexpected.join(", ")
        ),
    }
}

/// **允许清单**：观测到的东西必须**全在清单里**；清单外的东西逐个点名。
///
/// 与 [`set_equality`] 的分工是刻意的：
///
/// | 判据 | 要求 | 适用 |
/// |---|---|---|
/// | [`set_equality`] | 两边**完全一致** | "应该就是这些"（表清单、目标集合） |
/// | [`allowlist_covers`] | **不许有清单外的**，少的不管 | "只许出现这些，退役可以慢慢来" |
///
/// 提示词退役要的正是后者：清单随着退役**只减不增**，每减一项就是一次收紧；
/// 而"清单里某项暂时还没出现"是进度，不是失败。
///
/// [`retired_from`] 给出这次少掉的那些，用来记进度。
#[must_use]
pub fn allowlist_covers(allowlist: &BTreeSet<String>, observed: &BTreeSet<String>) -> Verdict {
    let unexpected: Vec<&str> = observed.difference(allowlist).map(String::as_str).collect();
    if unexpected.is_empty() {
        return Verdict::Pass;
    }
    Verdict::Fail {
        reason: format!(
            "出现了允许清单外的 {} 项：[{}]。清单外的东西要么撤下来，要么先登记进清单",
            unexpected.len(),
            unexpected.join(", ")
        ),
    }
}

/// 这一次**已经不在场**的清单项——退役进度就是它。
///
/// 单独一个函数而不是塞进判定：它是**进度**不是判据。把进度也做成门禁，
/// 就会得到一道长期红着的门，而那正是没人再看门禁的开始。
#[must_use]
pub fn retired_from<'a>(
    allowlist: &'a BTreeSet<String>,
    observed: &'a BTreeSet<String>,
) -> Vec<&'a str> {
    allowlist.difference(observed).map(String::as_str).collect()
}

/// **植入式真值**：先埋一个已知答案，再看它有没有被找回来。
///
/// 为什么这一类判据不可替代：检索质量平时**没有标注**——没人知道"这一轮本该
/// 想起哪几条"。植入式真值绕开了这件事：答案是我们自己埋的，于是召回率与精确率
/// 第一次变成可以算的数。没有它，任何"换个排序会不会更好"的改动都**无法证伪**。
///
/// 阈值是硬判据：两个数里有一个低于对应下界即不成立。
/// 任一为 `None`（这次没埋 / 没测）就是 [`Verdict::Inconclusive`]——
/// **不许把"没测"当"通过"**，那正是这类判据最容易被糊弄过去的地方。
#[must_use]
pub fn planted_truth(
    recall: Option<f64>,
    precision: Option<f64>,
    min_recall: f64,
    min_precision: f64,
) -> Verdict {
    let (Some(recall), Some(precision)) = (recall, precision) else {
        return Verdict::no_data("这一轮没有植入样本，召回率与精确率无从计算");
    };
    if recall < min_recall || precision < min_precision {
        return Verdict::Fail {
            reason: format!(
                "召回 {recall:.3} / 精确 {precision:.3}，低于判据 {min_recall:.3} / {min_precision:.3}"
            ),
        };
    }
    Verdict::Pass
}

/// 一次植入式探针的账：埋了几条、找回了几条、总共取回几条、其中相关几条。
///
/// 把定义收在这里而不是让每个调用方各算一遍：召回率与精确率的分母不同
/// （埋的条数 / 取回的条数），各写一份迟早会出现"这一处算的是召回、
/// 那一处算的是命中率"。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeTally {
    /// 埋下的、**应当被找回**的条数。
    pub planted: usize,
    /// 其中真的出现在结果里的条数。
    pub recalled: usize,
    /// 结果里取回的总条数（含不相关的）。
    pub retrieved: usize,
    /// 取回的条数里属于"该找回"的条数。
    pub relevant: usize,
}

impl ProbeTally {
    /// 召回率：找回来的 / 埋下的。**一条都没埋时是 `None`**（判不了，不是 0，也不是 1）。
    #[must_use]
    pub fn recall(&self) -> Option<f64> {
        (self.planted > 0).then(|| self.recalled as f64 / self.planted as f64)
    }

    /// 精确率：取回的里有多少是相关的。**一条都没取回时是 `None`**
    /// ——空结果不是"完美精确"，是没验到。
    #[must_use]
    pub fn precision(&self) -> Option<f64> {
        (self.retrieved > 0).then(|| self.relevant as f64 / self.retrieved as f64)
    }
}

/// **不变量**：某个"不该留下的东西"的计数必须为 0。
///
/// `subject` 是这件事的人读说法（例如"超出保留期的审计行"），
/// 出红时理由要能直接读懂，不用回去翻代码。
#[must_use]
pub fn invariant_count_is_zero(subject: &str, observed: u64) -> Verdict {
    if observed == 0 {
        return Verdict::Pass;
    }
    Verdict::Fail {
        reason: format!("{subject}应为 0，实际 {observed}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, kind: VerifierKind) -> VerifierSpec {
        VerifierSpec::new(name, kind, "判定某件事").expect("夹具应该是合法 spec")
    }

    #[test]
    fn only_pass_counts_as_passed() {
        assert!(Verdict::Pass.passed());
        assert!(
            !Verdict::Fail {
                reason: "x".to_owned()
            }
            .passed()
        );
        assert!(!Verdict::unavailable("x").passed(), "说不清绝不算通过");
        assert!(!Verdict::not_run().passed(), "没跑更不算通过");
    }

    #[test]
    fn dirty_names_are_rejected_rather_than_stored() {
        assert_eq!(VerifierName::new(""), Err(RegisterError::EmptyName));
        assert_eq!(VerifierName::new("   "), Err(RegisterError::EmptyName));
        assert_eq!(
            VerifierName::new(" hygiene"),
            Err(RegisterError::NameHasSurroundingWhitespace)
        );
        assert_eq!(
            VerifierName::new("a\u{7}b"),
            Err(RegisterError::NameHasControlChars)
        );
        let long = "x".repeat(MAX_VERIFIER_NAME_CHARS + 1);
        assert_eq!(
            VerifierName::new(long),
            Err(RegisterError::NameTooLong {
                limit: MAX_VERIFIER_NAME_CHARS
            })
        );
    }

    #[test]
    fn a_spec_must_say_what_it_checks() {
        assert_eq!(
            VerifierSpec::new("x", VerifierKind::Invariant, "   "),
            Err(RegisterError::EmptyChecks)
        );
    }

    #[test]
    fn duplicate_registration_is_rejected() {
        let mut registry = VerifierRegistry::new();
        registry
            .register(spec("hygiene.audit_retention", VerifierKind::Invariant))
            .expect("first");
        assert_eq!(
            registry.register(spec("hygiene.audit_retention", VerifierKind::SetEquality)),
            Err(RegisterError::Duplicate {
                name: "hygiene.audit_retention".to_owned()
            })
        );
        assert_eq!(registry.len(), 1, "被拒的那次不能改到注册表");
    }

    /// **没跑的验证器必须留下一串 Inconclusive，而不是从账本里消失。**
    #[test]
    fn a_verifier_that_did_not_run_is_recorded_as_inconclusive() {
        let mut registry = VerifierRegistry::new();
        registry
            .register(spec("ran", VerifierKind::Invariant))
            .expect("a");
        registry
            .register(spec("silently_removed", VerifierKind::Invariant))
            .expect("b");
        let outcomes = BTreeMap::from([("ran".to_owned(), Verdict::Pass)]);
        let recorded = pending_verdicts(&registry, &outcomes);
        assert_eq!(recorded.len(), 2, "注册表里每个都要有一行");
        // 顺序稳定（BTreeMap），行序不会每次都不一样。
        assert_eq!(recorded[0].0.name.as_str(), "ran");
        assert_eq!(recorded[0].1, Verdict::Pass);
        assert_eq!(recorded[1].0.name.as_str(), "silently_removed");
        assert_eq!(recorded[1].1, Verdict::not_run());
    }

    /// **允许清单只管"多没多"，不管"少没少"**——少是退役进度。
    #[test]
    fn allowlist_only_fails_on_items_outside_it() {
        let allow: BTreeSet<String> = ["a".to_owned(), "b".to_owned(), "c".to_owned()]
            .into_iter()
            .collect();

        // 全在清单里：通过，哪怕只出现了一个（退役进行中）。
        assert_eq!(
            allowlist_covers(&allow, &["a".to_owned()].into_iter().collect()),
            Verdict::Pass
        );
        assert_eq!(allowlist_covers(&allow, &allow), Verdict::Pass);
        // 空观测也通过：这一窗口没有请求，不是"清单外的东西出现了"。
        assert_eq!(allowlist_covers(&allow, &BTreeSet::new()), Verdict::Pass);

        // 清单外出现一项：红，并点名。
        let observed: BTreeSet<String> = ["a".to_owned(), "z".to_owned()].into_iter().collect();
        match allowlist_covers(&allow, &observed) {
            Verdict::Fail { reason } => {
                assert!(reason.contains('z'), "要点名清单外的那一项：{reason}");
                assert!(!reason.contains("少了"), "少的不该算失败：{reason}");
            }
            other => panic!("清单外的东西必须红，实际 {other:?}"),
        }
    }

    #[test]
    fn retired_from_reports_what_left_the_wire() {
        let allow: BTreeSet<String> = ["a".to_owned(), "b".to_owned(), "c".to_owned()]
            .into_iter()
            .collect();
        let observed: BTreeSet<String> = ["b".to_owned()].into_iter().collect();
        assert_eq!(retired_from(&allow, &observed), vec!["a", "c"]);
        assert!(retired_from(&allow, &allow).is_empty());
    }

    /// **"没数据"与"问不出去"必须分得开。**
    ///
    /// 合成一个 `Inconclusive` 会让自监控门禁在安静期误报——线上真的报过一次：
    /// `dialogue_corpus_fresh` 连着三轮判不了，原因是那几天她根本没回过话。
    #[test]
    fn the_two_kinds_of_inconclusive_are_distinguishable() {
        let quiet = Verdict::no_data("窗口里没有回合");
        let broken = Verdict::unavailable("连不上库");
        assert_eq!(quiet.cause(), Some(InconclusiveCause::NoData));
        assert_eq!(broken.cause(), Some(InconclusiveCause::Unavailable));
        assert_eq!(quiet.as_str(), "inconclusive");
        assert_eq!(broken.as_str(), "inconclusive");
        // 两个都不算通过——分类不是"放行"。
        assert!(!quiet.passed() && !broken.passed());
        // 门禁没跑属于"要查的故障"，不是"没数据"。
        assert_eq!(
            Verdict::not_run().cause(),
            Some(InconclusiveCause::Unavailable)
        );
        // Pass / Fail 没有分类。
        assert_eq!(Verdict::Pass.cause(), None);
        assert_eq!(
            Verdict::Fail {
                reason: "x".to_owned()
            }
            .cause(),
            None
        );
        // 落库拼写稳定。
        assert_eq!(InconclusiveCause::NoData.as_str(), "no_data");
        assert_eq!(InconclusiveCause::Unavailable.as_str(), "unavailable");
    }

    /// **植入式真值**：没测不许当通过，低于任一下界即不成立。
    #[test]
    fn planted_truth_fails_below_either_threshold_and_is_inconclusive_when_unmeasured() {
        assert_eq!(
            planted_truth(Some(0.9), Some(0.95), 0.8, 0.9),
            Verdict::Pass
        );
        assert!(
            !planted_truth(Some(0.79), Some(0.95), 0.8, 0.9).passed(),
            "召回不够"
        );
        assert!(
            !planted_truth(Some(0.9), Some(0.89), 0.8, 0.9).passed(),
            "精确不够"
        );
        assert!(
            !planted_truth(None, Some(0.95), 0.8, 0.9).passed(),
            "没测不算通过"
        );
        assert!(
            !planted_truth(Some(0.9), None, 0.8, 0.9).passed(),
            "没测不算通过"
        );
        // 恰好等于下界算通过（与盲评那条阈值同一条口径）。
        assert!(planted_truth(Some(0.8), Some(0.9), 0.8, 0.9).passed());
    }

    /// **空结果不是"完美精确"，没埋不是"召回为零"。** 两个分母各自守住。
    #[test]
    fn probe_tally_keeps_the_two_denominators_apart() {
        let tally = ProbeTally {
            planted: 5,
            recalled: 4,
            retrieved: 10,
            relevant: 4,
        };
        assert_eq!(tally.recall(), Some(0.8));
        assert_eq!(tally.precision(), Some(0.4));

        // 一条都没取回：精确率**判不了**（不是 1.0）。
        let empty = ProbeTally {
            planted: 5,
            recalled: 0,
            retrieved: 0,
            relevant: 0,
        };
        assert_eq!(empty.recall(), Some(0.0), "埋了却没找回，召回就是 0");
        assert_eq!(empty.precision(), None, "空结果不算完美精确");

        // 一条都没埋：两个都判不了。
        let nothing = ProbeTally::default();
        assert_eq!(nothing.recall(), None);
        assert_eq!(nothing.precision(), None);
    }

    /// **"集合相等"是两个方向都要查**，不是"期望是实际子集"。
    ///
    /// 只查"少的"会让**多出来的**静默通过。这两个方向各自都要有用例：
    /// 只写其中一条时，把判据换成 `expected.is_subset(observed)` 这种错误实现
    /// 照样能绿。
    #[test]
    fn set_equality_reports_both_directions() {
        let expected: BTreeSet<String> = ["a".to_owned(), "b".to_owned()].into_iter().collect();
        assert_eq!(set_equality(&expected, &expected), Verdict::Pass);

        // 少了 a、多了 c：两个方向都不等。
        let observed: BTreeSet<String> = ["b".to_owned(), "c".to_owned()].into_iter().collect();
        match set_equality(&expected, &observed) {
            Verdict::Fail { reason } => {
                assert!(reason.contains('a'), "少了谁要说：{reason}");
                assert!(reason.contains('c'), "多了谁也要说：{reason}");
            }
            other => panic!("该判不通过，实际 {other:?}"),
        }

        // **只少不多**：实际是期望的真子集，仍然不算相等。
        let subset: BTreeSet<String> = ["a".to_owned()].into_iter().collect();
        match set_equality(&expected, &subset) {
            Verdict::Fail { reason } => {
                assert!(reason.contains('b'), "少了谁要点名：{reason}");
            }
            other => panic!("少一个也必须判不通过，实际 {other:?}"),
        }

        // **只多不少**：期望是实际的真子集，仍然不算相等。
        let superset: BTreeSet<String> = ["a".to_owned(), "b".to_owned(), "c".to_owned()]
            .into_iter()
            .collect();
        match set_equality(&expected, &superset) {
            Verdict::Fail { reason } => {
                assert!(reason.contains('c'), "多出来的要点名：{reason}");
            }
            other => panic!("多出来也必须判不通过，实际 {other:?}"),
        }
    }

    #[test]
    fn invariant_names_the_subject_and_the_count() {
        assert_eq!(invariant_count_is_zero("残留", 0), Verdict::Pass);
        match invariant_count_is_zero("超出保留期的审计行", 3) {
            Verdict::Fail { reason } => {
                assert!(reason.contains("超出保留期的审计行") && reason.contains('3'));
            }
            other => panic!("该判不通过，实际 {other:?}"),
        }
    }
}
