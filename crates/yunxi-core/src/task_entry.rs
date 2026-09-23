//! **技能与自主任务**：`TaskEntry` 与它的入库门禁（计划 §7.2 / §7.3）。
//!
//! # 这一块为什么必须先有门禁
//!
//! 计划里那条纪律写得很直白：**没有验证器的条目不许入库**（宁可先人工抽检）。
//! 理由是"技能的"这个字在这里有严格定义——
//!
//! > 技能 = **通过过验证器的任务条目 + 执行轨迹**，不是提示词，也不是"她自己攒的经验"
//! > （自生成技能实测 +0.0pp，人工策展 +16.2pp）。
//!
//! 所以这个模块的**中心**不是数据结构，而是 [`TaskEntryDraft::admit`]：
//! 它拿一份草案和一张 [`VerifierRegistry`]，只有**验证器真的在注册表里**才发出一条
//! `TaskEntry`。少了这一步，后面"每周有自发起且通过验证器的任务"这条验收就无从谈起——
//! 因为分母里会混进一堆**根本没法验证**的条目。
//!
//! # 字段与计划一一对应（§7.3）
//!
//! ```text
//! id            稳定标识（改名不改 id）
//! intent        一句话目标（人写的；她可以提议，不能批准）
//! action_set    引用的 ActionRegistry 名字集合
//! verifier      集合相等 / 不变量 / 植入式真值 / 人工抽检（必填）
//! budget        次数 · 时长 · 花费上限（由主管守门，不由提示词守）
//! reversibility 可逆 / 不可逆（不可逆一律走闸门 + 干跑）
//! status        草案 → 在跑 → 暂停 → 退休
//! provenance    谁登记、何时、依据哪次成功
//! history       每次执行：时间 / 动作 / 结果 / 验证器判定 / 花费
//! ```
//!
//! **"人写的"那一条体现在这里**：`TaskEntry` 没有"她给自己批一个任务"的构造入口——
//! 她的提议要变成条目，必须经过 `admit`（也就是有人/有流程把验证器挂上）。
//! 这条边界写进类型里，比写进提示词可靠（§6 那条"不写就会越界"的判据）。

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::verifier::{Verdict, VerifierRegistry};

/// 任务条目的稳定标识：改名不改它。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskEntryId(uuid::Uuid);

impl TaskEntryId {
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    /// 底层 uuid——**给存储层用**（主键是 `UUID` 列）。
    #[must_use]
    pub const fn as_uuid(&self) -> uuid::Uuid {
        self.0
    }
}

impl Default for TaskEntryId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for TaskEntryId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// 可逆性。**不可逆的一律走闸门 + 干跑**（§7.3）——所以它不是"备注"，是类型上的一格。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reversibility {
    Reversible,
    /// 不可逆：执行前必须过闸门并干跑一次。这里只记录事实，闸门本身在别处。
    Irreversible,
}

/// 条目状态：草案 → 在跑 → 暂停 → 退休（§7.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// 登记了但没在跑（默认起点）。
    Draft,
    Running,
    Paused,
    /// 退休：终态，不再执行（"可停用 / 退休"，§7.1 资产处置那一栏）。
    Retired,
}

impl TaskStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Retired)
    }
}

/// 预算：**次数 · 时长 · 花费**（§7.3）。由主管守门，不由提示词守。
///
/// 三个都是硬上限：执行前由主管核对，超了就不许执行——这一格存在的意义正是
/// "不要让模型自己记得别花太多"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskBudget {
    /// 最多执行多少次。
    pub max_runs: u32,
    /// 单次最长时长。
    pub max_duration: Duration,
    /// 单次最长花费（微元，避免浮点）。
    pub max_cost_micros: u64,
}

impl TaskBudget {
    /// 三个上限**都必须为正**：0 次 = 这条目一次也不许跑，那是"登记错了"，不是"预算紧"。
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        self.max_runs > 0 && !self.max_duration.is_zero() && self.max_cost_micros > 0
    }
}

/// 出处：谁登记、何时、依据哪次成功（§7.3）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProvenance {
    /// 登记人（"人写的"那一格：她可以提议，不能批准）。
    pub registered_by: String,
    pub registered_at: DateTime<Utc>,
    /// 依据哪一次成功——第一次登记时可以没有（那是"先建条目再跑"）。
    pub based_on_run: Option<String>,
    /// 她的提议原文（若有）。**保留它是为了审计**：条目是人批的，但"是谁先想到的"要留痕。
    pub proposed_by_agent: Option<String>,
}

/// **这次执行是谁触发的**（2026-09-24 加）。
///
/// 为什么要单独一格：第 5 步的验收是"每周有**自发起**且通过验证器的任务"——
/// 而"自发起"指着"没有人点按钮"。此前 `history` 只记了时间/动作/结果/判定/花费，
/// **看不出是人点的还是维护轮跑的** ⇒ 那条验收其实**不可测**（脚本一度把两种混在一起数，
/// 于是"14 次自发起"里混着几次手工触发 ✗）。
///
/// `Unknown` 是给**加这一格之前**入库的行留的：它们无法回溯分类，
/// 读作"未知"比读作"自动"诚实 ✓。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    /// 维护轮自己跑起来的——**这才是"自发起"**。
    Automatic,
    /// 人点的（管理端 `/api/tasks/{id}/run` 或 `run-due`）。
    Manual,
    /// 加这一格之前的历史：无法回溯分类。
    #[default]
    Unknown,
}

/// 一次执行的历史（§7.3 的 `history`）：时间 / 动作 / 结果 / 验证器判定 / 花费。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRunRecord {
    pub ran_at: DateTime<Utc>,
    pub actions: Vec<String>,
    pub outcome: String,
    /// 验证器判定，存**规范拼写**（`Verdict::as_str`）。
    ///
    /// 为什么不直接存枚举：`yunxi_verifier_verdicts` 那一列就是 `TEXT` + CHECK
    /// （`pass` / `fail` / `inconclusive`），两处必须说同一句话。
    /// 所以构造入口收枚举、内部存字符串——**外面看不出差别，库里不会漂**。
    pub(crate) verdict: String,
    pub cost_micros: u64,
    /// 谁触发的。`#[serde(default)]` ⇒ 加这一格之前的历史读作 `Unknown` ✓。
    #[serde(default)]
    pub trigger: RunTrigger,
}

impl TaskRunRecord {
    /// 造一条历史。`verdict` 走枚举，落到字段上是规范拼写。
    #[must_use]
    pub fn new(
        ran_at: DateTime<Utc>,
        actions: Vec<String>,
        outcome: String,
        verdict: &Verdict,
        cost_micros: u64,
        trigger: RunTrigger,
    ) -> Self {
        Self {
            ran_at,
            actions,
            outcome,
            verdict: verdict.as_str().to_owned(),
            cost_micros,
            trigger,
        }
    }

    #[must_use]
    pub const fn trigger(&self) -> RunTrigger {
        self.trigger
    }

    /// 判定（规范拼写）。
    #[must_use]
    pub fn verdict(&self) -> &str {
        &self.verdict
    }
}

/// 一次**续预算**（§9.225 的缺口：条目预算用尽之后，没有人续，自动那一遍就空转）。
///
/// 它与"登记"同级：**都是人的决定**（她可以提议，但不能给自己加预算）。
/// 记在条目里而不是只改一个数：改数不留痕，"这条为什么跑到第 40 次"就查不到了。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetRenewal {
    pub from_max_runs: u32,
    pub to_max_runs: u32,
    pub to_max_duration: Duration,
    pub to_max_cost_micros: u64,
    /// 谁续的、为什么（为什么是必填：续预算等于"允许它再花钱"，理由要留痕）。
    pub actor: String,
    pub reason: String,
    pub at: DateTime<Utc>,
}

/// 入库时可能被拒的原因。**每一种都对应计划里的一句话**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEntryError {
    /// 目标一句话是空的。
    EmptyIntent,
    /// **没有验证器**——计划：没有验证器的条目不许入库。
    MissingVerifier,
    /// 验证器名字不在注册表里（写了但没注册，等于没有）。
    UnknownVerifier { name: String },
    /// 一条动作都没有：没有动作空间的任务不构成"活"。
    EmptyActionSet,
    /// 预算不可用（三项里有 0）。
    UnusableBudget,
    /// 登记人是空的（"谁登记的"这一格必须有值）。
    MissingRegistrar,
    /// 退休的条目不许续预算（退休是终态）。
    RetiredCannotRenew,
    /// "续"只能放宽：新上限必须比现在大。
    RenewalMustWiden { current: u32, proposed: u32 },
}

impl std::fmt::Display for TaskEntryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyIntent => write!(formatter, "任务条目没有目标（intent 是空的）"),
            Self::MissingVerifier => write!(
                formatter,
                "任务条目没有验证器——没有验证器的条目不许入库（§7.2）"
            ),
            Self::UnknownVerifier { name } => {
                write!(
                    formatter,
                    "验证器 `{name}` 不在注册表里（写了但没注册，等于没有）"
                )
            }
            Self::EmptyActionSet => write!(formatter, "任务条目没有动作（action_set 是空的）"),
            Self::UnusableBudget => write!(formatter, "预算不可用：次数/时长/花费上限必须都为正"),
            Self::MissingRegistrar => write!(formatter, "任务条目没有登记人（provenance 是空的）"),
            Self::RetiredCannotRenew => write!(formatter, "已退休的条目不续预算（退休是终态）"),
            Self::RenewalMustWiden { current, proposed } => write!(
                formatter,
                "续预算只能放宽：现在是 {current} 次，提的是 {proposed} 次"
            ),
        }
    }
}

impl std::error::Error for TaskEntryError {}

/// 一条任务条目（§7.3 的十个字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEntry {
    id: TaskEntryId,
    intent: String,
    action_set: Vec<String>,
    verifier: String,
    /// 验证器种类，存**规范拼写**（`VerifierKind::as_str`）——与
    /// `yunxi_verifier_verdicts` 那一列的拼写保持同一句话（理由同 `TaskRunRecord::verdict`）。
    verifier_kind: String,
    budget: TaskBudget,
    reversibility: Reversibility,
    status: TaskStatus,
    provenance: TaskProvenance,
    history: Vec<TaskRunRecord>,
    /// 续过几次预算。`#[serde(default)]`：加这个字段之前入库的行照样读得出来 ✓。
    #[serde(default)]
    renewals: Vec<BudgetRenewal>,
}

impl TaskEntry {
    #[must_use]
    pub const fn id(&self) -> TaskEntryId {
        self.id
    }
    #[must_use]
    pub fn intent(&self) -> &str {
        &self.intent
    }
    #[must_use]
    pub fn action_set(&self) -> &[String] {
        &self.action_set
    }
    #[must_use]
    pub fn verifier(&self) -> &str {
        &self.verifier
    }
    /// 验证器种类（规范拼写，如 `invariant`）。
    #[must_use]
    pub fn verifier_kind(&self) -> &str {
        &self.verifier_kind
    }
    #[must_use]
    pub const fn budget(&self) -> TaskBudget {
        self.budget
    }
    #[must_use]
    pub const fn reversibility(&self) -> Reversibility {
        self.reversibility
    }
    #[must_use]
    pub const fn status(&self) -> TaskStatus {
        self.status
    }
    #[must_use]
    pub const fn provenance(&self) -> &TaskProvenance {
        &self.provenance
    }
    #[must_use]
    pub fn history(&self) -> &[TaskRunRecord] {
        &self.history
    }

    #[must_use]
    pub fn renewals(&self) -> &[BudgetRenewal] {
        &self.renewals
    }

    /// **续预算**：把次数上限往上抬，并记一行（谁、为什么、何时）。
    ///
    /// 三条规则，每条都有理由：
    ///
    /// 1. **退休的条目不许续**——退休是终态（§7.3），续它等于让一个已经结束的东西复活；
    /// 2. **新上限必须比现在大**——"续"是放宽；收紧或原地不动是另一件事（该走别的入口）；
    /// 3. **理由必填**——续预算等于"允许它再花钱"，留痕是这个动作的一半。
    pub fn renew_budget(
        &mut self,
        budget: TaskBudget,
        actor: impl Into<String>,
        reason: impl Into<String>,
        at: DateTime<Utc>,
    ) -> Result<&BudgetRenewal, TaskEntryError> {
        let actor = actor.into();
        let reason = reason.into();
        if self.status.is_terminal() {
            return Err(TaskEntryError::RetiredCannotRenew);
        }
        if !budget.is_usable() {
            return Err(TaskEntryError::UnusableBudget);
        }
        if budget.max_runs <= self.budget.max_runs {
            return Err(TaskEntryError::RenewalMustWiden {
                current: self.budget.max_runs,
                proposed: budget.max_runs,
            });
        }
        if actor.trim().is_empty() || reason.trim().is_empty() {
            return Err(TaskEntryError::MissingRegistrar);
        }
        self.renewals.push(BudgetRenewal {
            from_max_runs: self.budget.max_runs,
            to_max_runs: budget.max_runs,
            to_max_duration: budget.max_duration,
            to_max_cost_micros: budget.max_cost_micros,
            actor,
            reason,
            at,
        });
        self.budget = budget;
        Ok(self.renewals.last().expect("刚 push 过"))
    }

    /// **能不能执行**：状态得是在跑，而且这条目**从没被执行过时**不该超预算。
    ///
    /// 预算的核对放在这里（而不是"记得别超"）：主管在执行前问一句就够了。
    pub fn can_run(&self, now: DateTime<Utc>) -> Result<(), TaskRunRefusal> {
        if self.status != TaskStatus::Running {
            return Err(TaskRunRefusal::NotRunning {
                status: self.status,
            });
        }
        if self.history.len() as u32 >= self.budget.max_runs {
            return Err(TaskRunRefusal::BudgetExhausted {
                runs: self.history.len() as u32,
                max_runs: self.budget.max_runs,
            });
        }
        let _ = now;
        Ok(())
    }

    /// 状态迁移。规则很少，但每一条都是"不许悄悄发生"的那种。
    pub fn transition(&mut self, next: TaskStatus) -> Result<(), TaskTransitionError> {
        let current = self.status;
        if current.is_terminal() {
            return Err(TaskTransitionError::RetiredIsFinal { from: current });
        }
        if current == next {
            return Err(TaskTransitionError::NoChange { status: current });
        }
        // 草案不能直接跳到退休：退休的是"跑过的条目"，草案该被删掉而不是退休
        // （留着会让"每周有多少条任务"这个分母被没跑过的条目污染）。
        if current == TaskStatus::Draft && next == TaskStatus::Retired {
            return Err(TaskTransitionError::DraftCannotRetire);
        }
        self.status = next;
        Ok(())
    }

    /// 记一次执行。**只有真跑过才记**——历史是审计面，不许由调用方随手编。
    pub fn record(&mut self, record: TaskRunRecord) {
        self.history.push(record);
    }
}

/// 执行被拒的原因（主管在执行前读它，而不是让模型自己判断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRunRefusal {
    NotRunning { status: TaskStatus },
    BudgetExhausted { runs: u32, max_runs: u32 },
}

/// 状态迁移被拒的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskTransitionError {
    RetiredIsFinal { from: TaskStatus },
    NoChange { status: TaskStatus },
    DraftCannotRetire,
}

/// 草案：**还没有 id、没有历史、状态必是 `Draft`**。
///
/// 把"能入库的东西"与"已经入库的东西"分成两个类型，是为了让
/// "她提议 → 人批准 → 挂验证器 → 入库"这条路径上的每一步都在类型上留痕。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEntryDraft {
    pub intent: String,
    pub action_set: Vec<String>,
    /// 验证器名字。**空字符串 = 没有验证器**，`admit` 会拒。
    pub verifier: String,
    pub budget: TaskBudget,
    pub reversibility: Reversibility,
    pub provenance: TaskProvenance,
}

impl TaskEntryDraft {
    /// **入库门禁**：拿一个注册表，只有验证器真的在里面才发出一条 `TaskEntry`。
    ///
    /// 顺序是有讲究的：先查"有没有写"，再查"注册过没有"——这两种拒绝在日志里要分得开
    /// （前者是"她提议时没带验证器"，后者是"带了个名字但没人注册"）。
    pub fn admit(self, registry: &VerifierRegistry) -> Result<TaskEntry, TaskEntryError> {
        if self.intent.trim().is_empty() {
            return Err(TaskEntryError::EmptyIntent);
        }
        if self.action_set.is_empty() {
            return Err(TaskEntryError::EmptyActionSet);
        }
        if self.provenance.registered_by.trim().is_empty() {
            return Err(TaskEntryError::MissingRegistrar);
        }
        if !self.budget.is_usable() {
            return Err(TaskEntryError::UnusableBudget);
        }
        let name = self.verifier.trim();
        if name.is_empty() {
            return Err(TaskEntryError::MissingVerifier);
        }
        let Some(spec) = registry.get(name) else {
            return Err(TaskEntryError::UnknownVerifier {
                name: name.to_owned(),
            });
        };
        Ok(TaskEntry {
            id: TaskEntryId::new(),
            intent: self.intent.trim().to_owned(),
            action_set: self.action_set,
            verifier: name.to_owned(),
            verifier_kind: spec.kind.as_str().to_owned(),
            budget: self.budget,
            reversibility: self.reversibility,
            status: TaskStatus::Draft,
            provenance: self.provenance,
            history: Vec::new(),
            renewals: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verifier::{VerifierKind, VerifierSpec};

    fn spec(name: &str, kind: VerifierKind) -> VerifierSpec {
        VerifierSpec::new(name, kind, "集合相等：期望集合与实到集合逐项相同").expect("注册用例夹具")
    }

    fn registry_with(name: &str, kind: VerifierKind) -> VerifierRegistry {
        let mut registry = VerifierRegistry::new();
        registry.register(spec(name, kind)).expect("注册用例夹具");
        registry
    }

    fn draft(verifier: &str) -> TaskEntryDraft {
        TaskEntryDraft {
            intent: "把当天新增的记忆条目按来源核对一遍".to_owned(),
            action_set: vec!["memory.list".to_owned()],
            verifier: verifier.to_owned(),
            budget: TaskBudget {
                max_runs: 4,
                max_duration: Duration::from_secs(120),
                max_cost_micros: 50_000,
            },
            reversibility: Reversibility::Reversible,
            provenance: TaskProvenance {
                registered_by: "owner".to_owned(),
                registered_at: Utc::now(),
                based_on_run: None,
                proposed_by_agent: Some("她提议：今天的记忆看着有点乱".to_owned()),
            },
        }
    }

    /// **中心用例**：没有验证器 ⇒ 不许入库；写了没注册的名字 ⇒ 也不许，而且两种拒绝要分得开。
    ///
    /// 变异：把 `registry.get(name)` 那段拿掉（直接放行）⇒ 第 2、3 条断言红。
    #[test]
    fn the_admission_gate_refuses_entries_without_a_registered_verifier() {
        let registry = registry_with("memory_hygiene", VerifierKind::Invariant);

        assert_eq!(
            draft("").admit(&registry),
            Err(TaskEntryError::MissingVerifier),
            "没写验证器 ⇒ 拒（§7.2：没有验证器的条目不许入库）"
        );
        assert_eq!(
            draft("   ").admit(&registry),
            Err(TaskEntryError::MissingVerifier),
            "只写空白也算没写"
        );
        assert_eq!(
            draft("nobody_registered_this").admit(&registry),
            Err(TaskEntryError::UnknownVerifier {
                name: "nobody_registered_this".to_owned()
            }),
            "写了但没注册 ⇒ 拒，而且与『没写』是不同的原因"
        );

        let admitted = draft("memory_hygiene").admit(&registry).expect("该入库");
        assert_eq!(admitted.verifier(), "memory_hygiene");
        assert_eq!(
            admitted.verifier_kind(),
            "invariant",
            "种类从注册表里抄下来（规范拼写），不是草案自己说的"
        );
        assert_eq!(admitted.status(), TaskStatus::Draft);
        assert_eq!(admitted.intent(), "把当天新增的记忆条目按来源核对一遍");
        assert!(admitted.history().is_empty(), "入库时不该有任何历史");
    }

    /// 其余四道门各拒各的（它们对应计划里另外几句话）。
    ///
    /// 变异：把 `EmptyActionSet` 那条去掉 ⇒ 第 2 条断言红。
    #[test]
    fn the_gate_refuses_the_other_four_shapes() {
        let registry = registry_with("readonly_patrol", VerifierKind::SetEquality);

        let mut empty_intent = draft("readonly_patrol");
        empty_intent.intent = "   ".to_owned();
        assert_eq!(
            empty_intent.admit(&registry),
            Err(TaskEntryError::EmptyIntent)
        );

        let mut no_actions = draft("readonly_patrol");
        no_actions.action_set.clear();
        assert_eq!(
            no_actions.admit(&registry),
            Err(TaskEntryError::EmptyActionSet)
        );

        let mut no_registrar = draft("readonly_patrol");
        no_registrar.provenance.registered_by = String::new();
        assert_eq!(
            no_registrar.admit(&registry),
            Err(TaskEntryError::MissingRegistrar),
            "『谁登记的』那一格必须有值——她是提议者，不是批准者"
        );

        let mut zero_budget = draft("readonly_patrol");
        zero_budget.budget.max_runs = 0;
        assert_eq!(
            zero_budget.admit(&registry),
            Err(TaskEntryError::UnusableBudget)
        );
    }

    /// **续预算的三条规则**：退休不许续、只能放宽、理由必填。
    ///
    /// 变异：把 `budget.max_runs <= self.budget.max_runs` 改成 `<`（允许原地不动）⇒ 第 2 条断言红。
    #[test]
    fn renewal_only_widens_and_never_touches_a_retired_entry() {
        let registry = registry_with("readonly_patrol", VerifierKind::SetEquality);
        let mut entry = draft("readonly_patrol").admit(&registry).expect("该入库");
        entry.transition(TaskStatus::Running).expect("在跑");
        let at = Utc::now();
        let wider = |runs: u32| TaskBudget {
            max_runs: runs,
            max_duration: Duration::from_secs(300),
            max_cost_micros: 90_000,
        };

        // ① 只能放宽
        assert_eq!(
            entry.renew_budget(wider(4), "owner", "再跑一周", at),
            Err(TaskEntryError::RenewalMustWiden {
                current: 4,
                proposed: 4
            }),
            "原地不动不算续"
        );
        assert_eq!(
            entry.renew_budget(wider(2), "owner", "少跑点", at),
            Err(TaskEntryError::RenewalMustWiden {
                current: 4,
                proposed: 2
            }),
            "收紧是另一件事，不走这个入口"
        );

        // ② 理由必填（等于允许它再花钱，留痕是动作的一半）
        assert_eq!(
            entry.renew_budget(wider(12), "owner", "   ", at),
            Err(TaskEntryError::MissingRegistrar)
        );

        // ③ 正常续：记一行，并真的放宽
        let record = entry
            .renew_budget(wider(12), "owner", "再跑一周", at)
            .expect("该能续")
            .clone();
        assert_eq!(record.from_max_runs, 4);
        assert_eq!(record.to_max_runs, 12);
        assert_eq!(entry.budget().max_runs, 12);
        assert_eq!(entry.renewals().len(), 1);
        assert!(entry.can_run(at).is_ok(), "续完就能再跑了");

        // ④ 退休之后不许续
        entry.transition(TaskStatus::Paused).expect("暂停");
        entry.transition(TaskStatus::Retired).expect("退休");
        assert_eq!(
            entry.renew_budget(wider(99), "owner", "复活一下", at),
            Err(TaskEntryError::RetiredCannotRenew),
            "退休是终态：续它等于让结束的东西复活"
        );
    }

    /// 状态机：草案不能直接退休、退休是终态、没在跑的条目不许执行、预算用完不许再跑。
    ///
    /// 变异：把 `DraftCannotRetire` 那条去掉 ⇒ 第 1 条断言红。
    #[test]
    fn the_state_machine_refuses_the_three_quiet_mistakes() {
        let registry = registry_with("readonly_patrol", VerifierKind::SetEquality);
        let mut entry = draft("readonly_patrol").admit(&registry).expect("该入库");

        assert_eq!(
            entry.transition(TaskStatus::Retired),
            Err(TaskTransitionError::DraftCannotRetire),
            "草案该被删掉，而不是退休——留着会污染『每周多少条任务』这个分母"
        );
        assert_eq!(
            entry.can_run(Utc::now()),
            Err(TaskRunRefusal::NotRunning {
                status: TaskStatus::Draft
            }),
            "草案不许执行"
        );

        entry.transition(TaskStatus::Running).expect("草案 → 在跑");
        assert!(entry.can_run(Utc::now()).is_ok());

        // 把预算跑满：四条历史。
        for index in 0..4 {
            entry.record(TaskRunRecord::new(
                Utc::now(),
                vec!["memory.list".to_owned()],
                format!("第 {index} 次"),
                &Verdict::Pass,
                1_000,
                // 用例里的这几次当成"自动"跑的：它验的是预算计数，与触发来源无关
                RunTrigger::Automatic,
            ));
        }
        assert_eq!(
            entry.can_run(Utc::now()),
            Err(TaskRunRefusal::BudgetExhausted {
                runs: 4,
                max_runs: 4
            }),
            "预算由主管守门：跑满就不许再跑，而不是靠模型记得"
        );

        entry.transition(TaskStatus::Paused).expect("在跑 → 暂停");
        entry.transition(TaskStatus::Retired).expect("暂停 → 退休");
        assert_eq!(
            entry.transition(TaskStatus::Running),
            Err(TaskTransitionError::RetiredIsFinal {
                from: TaskStatus::Retired
            }),
            "退休是终态"
        );
    }
}
