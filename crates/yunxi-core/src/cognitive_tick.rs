//! **分时间尺度的认知节拍**——她没事的时候也在维护自己，但代价封顶。
//!
//! 没有外部消息时，系统不该死机，也不该"无限思考"。这里把内部维护拆成四种节拍，
//! 每一拍都有自己的周期、自己的预算、以及**允许做什么**：
//!
//! | 节拍 | 周期 | 做什么 |
//! |---|---|---|
//! | [`TickKind::Fast`] | 秒级 | 即时事件、attention、表达判定（有动静时的那条路） |
//! | [`TickKind::Normal`] | 分钟级 | 常规整理：装上下文、刷新工作记忆 |
//! | [`TickKind::Reflection`] | 小时级 | 记忆晋升结算、归纳、未结之事复盘、预期复盘、预测校准 |
//! | [`TickKind::Maintenance`] | 小时级（更长） | 衰减、过期、清理、陈旧状态、缓存 |
//!
//! # 三条不许越过的线
//!
//! 1. **Runtime 只调度，不做思考。** 这个模块决定"该不该跑、跑得起跑不起"，至于
//!    跑什么，是各领域自己的事（`memory` 的衰减、`open_loop` 的复盘、`calibration`
//!    的重算）。调度器里没有一句领域逻辑。
//! 2. **离线认知一律带预算**（[`TickBudget`]）：时间、模型/工具调用、读多少条记忆、
//!    想多少条念头。超了就是超了，这一拍停下来而不是"再想一会儿"。
//! 3. **没有无限递归的思考。** 念头可以从念头里长出来，但必须同时过四道闸门：
//!    深度上限、显著度门槛、条数预算、寿命。四道都过了才允许再想一层
//!    （见 [`crate::thought::think_deeper`]）。
//!
//! # Idle 不等于什么都不做
//!
//! 安静下来只是把**能做的事变便宜**：Idle 之后仍然可以跑整理与维护，但模型调用
//! 预算归零——"没人跟她说话的时候，她自己想点事"是允许的，"她自己花钱"不是。
//! 更久的 Offline 连归纳都不做，只留最便宜的那一档维护。

use crate::thought::Thought;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 四种节拍，顺序就是优先级（快的在前）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TickKind {
    Fast,
    Normal,
    Reflection,
    Maintenance,
}

impl TickKind {
    /// 全部节拍，按从快到慢。
    pub const ALL: [Self; 4] = [
        Self::Fast,
        Self::Normal,
        Self::Reflection,
        Self::Maintenance,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Normal => "normal",
            Self::Reflection => "reflection",
            Self::Maintenance => "maintenance",
        }
    }

    /// 这一拍需不需要语义处理（也就是**允不允许调模型**）。
    ///
    /// 只有归纳、复盘、抽象这些真要读懂内容的地方需要模型；衰减、过期、清理、
    /// 校准全是纯算术，一次模型都不该花。这是"LLM 只在明确需要语义处理时调用"
    /// 在调度层的落点。
    #[must_use]
    pub const fn needs_semantics(self) -> bool {
        matches!(self, Self::Normal | Self::Reflection)
    }
}

/// 她此刻有多"在场"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    /// 最近有人跟她说话：一切都按正常节奏。
    Active,
    /// 安静了一阵子：仍然可以做内部维护，但**不许花模型预算**。
    Idle,
    /// 安静了很久：只留最便宜的那一档维护。
    Offline,
}

impl ActivityState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::Offline => "offline",
        }
    }

    /// 这一状态下允许跑哪些节拍。
    ///
    /// **Idle 不是什么都不做**：整理与维护照跑，省下的是"想"的价钱。Offline 连
    /// 归纳都不做——没有新东西可归纳，做也是空转；维护照旧，因为衰减与过期恰恰
    /// 是"她不在场"时最该发生的事。
    #[must_use]
    pub const fn allows(self, kind: TickKind) -> bool {
        match self {
            Self::Active => true,
            Self::Idle => !matches!(kind, TickKind::Fast),
            Self::Offline => matches!(kind, TickKind::Maintenance),
        }
    }
}

/// 每一拍隔多久、多久算安静——全部带名字，可注入。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TickTuning {
    /// 秒级：即时事件的节奏。
    pub fast_interval: Duration,
    /// 分钟级：常规整理。
    pub normal_interval: Duration,
    /// 小时级：复盘与归纳。
    pub reflection_interval: Duration,
    /// 小时级、更长：衰减与清理。
    pub maintenance_interval: Duration,
    /// 多久没有外部动静就算 `Idle`。
    pub idle_after: Duration,
    /// 多久没有外部动静就算 `Offline`。
    pub offline_after: Duration,
}

impl Default for TickTuning {
    fn default() -> Self {
        Self {
            fast_interval: Duration::seconds(30),
            normal_interval: Duration::minutes(10),
            reflection_interval: Duration::hours(6),
            maintenance_interval: Duration::hours(12),
            // 半小时没人说话 → Idle；一整天没人 → Offline。两个都是"安静"的
            // 不同量级，不是一个阈值调两次。
            idle_after: Duration::minutes(30),
            offline_after: Duration::hours(24),
        }
    }
}

impl TickTuning {
    pub fn validate(self) -> Result<(), TickError> {
        for (field, value) in [
            ("fast_interval", self.fast_interval),
            ("normal_interval", self.normal_interval),
            ("reflection_interval", self.reflection_interval),
            ("maintenance_interval", self.maintenance_interval),
            ("idle_after", self.idle_after),
            ("offline_after", self.offline_after),
        ] {
            if value <= Duration::zero() {
                return Err(TickError::NonPositiveInterval { field });
            }
        }
        if self.fast_interval >= self.normal_interval
            || self.normal_interval > self.reflection_interval
            || self.reflection_interval > self.maintenance_interval
        {
            return Err(TickError::IntervalsNotOrdered);
        }
        if self.idle_after >= self.offline_after {
            return Err(TickError::IdleAfterOffline);
        }
        Ok(())
    }

    /// 这一拍隔多久。
    #[must_use]
    pub const fn interval(self, kind: TickKind) -> Duration {
        match kind {
            TickKind::Fast => self.fast_interval,
            TickKind::Normal => self.normal_interval,
            TickKind::Reflection => self.reflection_interval,
            TickKind::Maintenance => self.maintenance_interval,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TickError {
    #[error("cognitive tick `{field}` must be greater than zero")]
    NonPositiveInterval { field: &'static str },
    #[error("cognitive tick intervals must go fast < normal <= reflection <= maintenance")]
    IntervalsNotOrdered,
    #[error("`idle_after` must be below `offline_after`")]
    IdleAfterOffline,
    #[error("tick budget `{field}` exhausted")]
    BudgetExhausted { field: &'static str },
}

/// **一次离线认知的预算。** 三类硬上限，外加两条与念头有关的闸门。
///
/// 它不是"目标"而是"封顶"：跑到上限就停，剩下的留到下一拍——这正是"低频内部维护"
/// 与"无限思考"的分界。预算是**每一拍一份**，不跨拍累积，所以安静一整天也不会
/// 攒出一笔一次性花掉的大额度。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TickBudget {
    /// 这一拍最多花多少时间。
    pub time: Duration,
    /// 这一拍最多调几次模型。
    pub model_calls: u32,
    /// 这一拍最多调几次工具。
    pub tool_calls: u32,
    /// 这一拍最多读多少条记忆。
    pub memories: u32,
    /// 这一拍最多想多少条念头。
    pub thoughts: u32,
    /// 念头最多能推到第几层（`0` = 只有当前这一批，不许再往外想）。
    pub max_thought_depth: u8,
    /// 再往外想一层至少要有多抓人。
    pub min_thought_salience: f32,
}

impl TickBudget {
    /// 每一拍的口径。
    ///
    /// - `Fast`：即时事件本来就有预算，这里给得很小，只够把队列里的活干完。
    /// - `Normal`：允许**一次**模型调用（常规整理里真的有需要语义的地方）。
    /// - `Reflection`：允许**两次**——归纳一次、复盘一次，再多就该问"是不是在空转"。
    /// - `Maintenance`：**零次模型调用**。衰减、过期、清理、校准全是纯算术。
    #[must_use]
    pub const fn for_kind(kind: TickKind) -> Self {
        match kind {
            TickKind::Fast => Self {
                time: Duration::seconds(2),
                model_calls: 1,
                tool_calls: 0,
                memories: 16,
                thoughts: 4,
                max_thought_depth: 1,
                min_thought_salience: 0.5,
            },
            TickKind::Normal => Self {
                time: Duration::seconds(10),
                model_calls: 1,
                tool_calls: 0,
                memories: 32,
                thoughts: 6,
                max_thought_depth: 2,
                min_thought_salience: 0.45,
            },
            TickKind::Reflection => Self {
                time: Duration::seconds(30),
                model_calls: 2,
                tool_calls: 0,
                memories: 64,
                thoughts: 8,
                max_thought_depth: 3,
                min_thought_salience: 0.4,
            },
            TickKind::Maintenance => Self {
                time: Duration::seconds(15),
                model_calls: 0,
                tool_calls: 0,
                memories: 8,
                thoughts: 0,
                max_thought_depth: 0,
                min_thought_salience: 1.0,
            },
        }
    }

    /// **不在场时的预算：模型调用一律归零。**
    ///
    /// "没人跟她说话的时候她自己想点事"是允许的；"没人跟她说话的时候她自己花钱"
    /// 不是。Offline 更狠一步：连念头都不再生成，只留维护。
    #[must_use]
    pub const fn quietened(self, activity: ActivityState) -> Self {
        match activity {
            ActivityState::Active => self,
            ActivityState::Idle => Self {
                model_calls: 0,
                tool_calls: 0,
                thoughts: if self.thoughts > 4 { 4 } else { self.thoughts },
                ..self
            },
            ActivityState::Offline => Self {
                model_calls: 0,
                tool_calls: 0,
                memories: if self.memories > 8 { 8 } else { self.memories },
                thoughts: 0,
                max_thought_depth: 0,
                ..self
            },
        }
    }

    /// 这一拍的时间用完了吗。
    #[must_use]
    pub fn expired(self, elapsed: Duration) -> bool {
        elapsed >= self.time
    }
}

/// 一次离线认知实际花掉了什么。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TickSpend {
    pub elapsed: Duration,
    pub model_calls: u32,
    pub tool_calls: u32,
    pub memories: u32,
    pub thoughts: u32,
}

impl TickSpend {
    /// 记一笔模型调用；超预算就是错误，调用方据此停下。
    pub fn charge_model(&mut self, budget: TickBudget) -> Result<(), TickError> {
        if self.model_calls >= budget.model_calls {
            return Err(TickError::BudgetExhausted {
                field: "model_calls",
            });
        }
        self.model_calls += 1;
        Ok(())
    }

    pub fn charge_tool(&mut self, budget: TickBudget) -> Result<(), TickError> {
        if self.tool_calls >= budget.tool_calls {
            return Err(TickError::BudgetExhausted {
                field: "tool_calls",
            });
        }
        self.tool_calls += 1;
        Ok(())
    }

    /// 记一笔记忆读取（一次可以读好几条）。
    pub fn charge_memories(&mut self, budget: TickBudget, count: u32) -> Result<(), TickError> {
        if self.memories.saturating_add(count) > budget.memories {
            return Err(TickError::BudgetExhausted { field: "memories" });
        }
        self.memories += count;
        Ok(())
    }

    pub fn charge_thoughts(&mut self, budget: TickBudget, count: u32) -> Result<(), TickError> {
        if self.thoughts.saturating_add(count) > budget.thoughts {
            return Err(TickError::BudgetExhausted { field: "thoughts" });
        }
        self.thoughts += count;
        Ok(())
    }

    /// 还剩多少条念头额度。
    #[must_use]
    pub const fn thoughts_left(self, budget: TickBudget) -> u32 {
        budget.thoughts.saturating_sub(self.thoughts)
    }
}

/// 一排咬合的时间表：谁该跑了、她此刻在不在场。
#[derive(Debug, Clone, PartialEq)]
pub struct TickScheduler {
    tuning: TickTuning,
    last_run: BTreeMap<TickKind, DateTime<Utc>>,
    last_activity: DateTime<Utc>,
}

impl TickScheduler {
    /// 建一份时间表。**所有节拍都从"现在"开始计时**，不会一启动就把攒下来的
    /// 每一拍都补跑一遍——那样她每次重启都会经历一次"想很多"。
    #[must_use]
    pub fn new(tuning: TickTuning, now: DateTime<Utc>) -> Self {
        let last_run = TickKind::ALL
            .iter()
            .map(|kind| (*kind, now))
            .collect::<BTreeMap<_, _>>();
        Self {
            tuning,
            last_run,
            last_activity: now,
        }
    }

    #[must_use]
    pub const fn tuning(&self) -> TickTuning {
        self.tuning
    }

    /// 有人跟她说话了（或宿主送来了别的事件）。**只有外部动静能把她从 Idle 里
    /// 叫回来**——她自己想事不算"在场"。
    pub fn record_activity(&mut self, now: DateTime<Utc>) {
        self.last_activity = now;
    }

    #[must_use]
    pub const fn last_activity(&self) -> DateTime<Utc> {
        self.last_activity
    }

    /// 她此刻在不在场。
    #[must_use]
    pub fn activity_at(&self, now: DateTime<Utc>) -> ActivityState {
        let quiet = now.signed_duration_since(self.last_activity);
        if quiet >= self.tuning.offline_after {
            ActivityState::Offline
        } else if quiet >= self.tuning.idle_after {
            ActivityState::Idle
        } else {
            ActivityState::Active
        }
    }

    /// 这一刻该跑哪几拍，从快到慢。
    ///
    /// 三道门一起决定：到点了没有、她此刻允不允许这一拍、以及她在不在场。
    #[must_use]
    pub fn due_at(&self, now: DateTime<Utc>) -> Vec<TickKind> {
        let activity = self.activity_at(now);
        TickKind::ALL
            .iter()
            .copied()
            .filter(|kind| activity.allows(*kind))
            .filter(|kind| {
                let elapsed = now.signed_duration_since(self.last_run[kind]);
                elapsed >= self.tuning.interval(*kind)
            })
            .collect()
    }

    /// 跑过了，从现在重新计时。
    pub fn mark_ran(&mut self, kind: TickKind, now: DateTime<Utc>) {
        self.last_run.insert(kind, now);
    }

    /// 她上一次跑这一拍是什么时候。
    #[must_use]
    pub fn last_run_at(&self, kind: TickKind) -> DateTime<Utc> {
        self.last_run[&kind]
    }

    /// 下一拍什么时候到——宿主用它决定"要不要叫醒我"。
    #[must_use]
    pub fn next_due_at(&self, now: DateTime<Utc>) -> Option<(TickKind, DateTime<Utc>)> {
        let activity = self.activity_at(now);
        TickKind::ALL
            .iter()
            .copied()
            .filter(|kind| activity.allows(*kind))
            .map(|kind| {
                let at = self.last_run[&kind] + self.tuning.interval(kind);
                (kind, at)
            })
            .min_by_key(|(_, at)| *at)
    }
}

/// 一拍里做了什么（一行一条，可读）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickLine {
    pub what: String,
}

/// 一次节拍跑完之后的账。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TickReport {
    kind: TickKind,
    activity: ActivityState,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    spend: TickSpend,
    lines: Vec<TickLine>,
    /// 这一拍为什么停下来了（预算用尽时说明是哪一项）。
    stopped_by_budget: Option<&'static str>,
}

impl TickReport {
    #[must_use]
    pub fn new(kind: TickKind, activity: ActivityState, now: DateTime<Utc>) -> Self {
        Self {
            kind,
            activity,
            started_at: now,
            finished_at: now,
            spend: TickSpend::default(),
            lines: Vec::new(),
            stopped_by_budget: None,
        }
    }

    /// 记一行"做了什么"。
    pub fn note(&mut self, what: impl Into<String>) {
        self.lines.push(TickLine { what: what.into() });
    }

    pub fn finish(&mut self, now: DateTime<Utc>) {
        self.finished_at = now;
        self.spend.elapsed = now.signed_duration_since(self.started_at);
    }

    /// 预算用尽：这一拍到此为止，剩下的留到下一拍。
    pub fn stop_for_budget(&mut self, field: &'static str) {
        self.stopped_by_budget = Some(field);
    }

    pub fn charge(&mut self, spend: TickSpend) {
        self.spend.memories = self.spend.memories.saturating_add(spend.memories);
        self.spend.thoughts = self.spend.thoughts.saturating_add(spend.thoughts);
        self.spend.model_calls = self.spend.model_calls.saturating_add(spend.model_calls);
        self.spend.tool_calls = self.spend.tool_calls.saturating_add(spend.tool_calls);
    }

    #[must_use]
    pub const fn kind(&self) -> TickKind {
        self.kind
    }

    #[must_use]
    pub const fn activity(&self) -> ActivityState {
        self.activity
    }

    #[must_use]
    pub const fn spend(&self) -> TickSpend {
        self.spend
    }

    #[must_use]
    pub fn lines(&self) -> &[TickLine] {
        &self.lines
    }

    #[must_use]
    pub const fn stopped_by_budget(&self) -> Option<&'static str> {
        self.stopped_by_budget
    }

    /// 这一拍是不是什么都没做。
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.lines.is_empty() && self.stopped_by_budget.is_none()
    }

    /// 一行可读账目，给日志与诊断面用。
    #[must_use]
    pub fn describe(&self) -> String {
        let stopped = self
            .stopped_by_budget
            .map_or_else(String::new, |field| format!(" stopped_by={field}"));
        format!(
            "tick[{}] activity={} elapsed={}ms model={} tool={} memories={} thoughts={} did={}{stopped}",
            self.kind.as_str(),
            self.activity.as_str(),
            self.spend.elapsed.num_milliseconds(),
            self.spend.model_calls,
            self.spend.tool_calls,
            self.spend.memories,
            self.spend.thoughts,
            self.lines.len(),
        )
    }
}

/// **念头能不能再往外长一层。**
///
/// 四道闸门缺一不可：深度没到顶、够抓人、还有条数额度、而且它自己还没过期。
/// 这是"Thought → Thought → Thought → …"必须被拦住的地方——拦不住的话，
/// 一个安静的下午就能让她把自己的念头推成一棵无限深的树。
#[must_use]
pub fn may_derive_thought(
    parent: &Thought,
    depth: u8,
    budget: TickBudget,
    spend: TickSpend,
    now: DateTime<Utc>,
    tuning: crate::ThoughtTuning,
) -> bool {
    parent.is_alive_at(now)
        && depth < budget.max_thought_depth
        && parent.pressure_at(now, tuning) >= budget.min_thought_salience
        && spend.thoughts_left(budget) > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 17, 12, 0, 0).unwrap()
    }

    fn scheduler() -> TickScheduler {
        TickScheduler::new(TickTuning::default(), now())
    }

    /// **刚建好的时间表不会把攒下来的每一拍都补跑一遍。**
    #[test]
    fn a_fresh_scheduler_runs_nothing_until_an_interval_has_passed() {
        let schedule = scheduler();
        assert!(schedule.due_at(now()).is_empty(), "第一刻什么都不该跑");
        assert!(
            schedule.due_at(now() + Duration::seconds(10)).is_empty(),
            "十秒还不到快节拍的周期"
        );
        assert_eq!(
            schedule.due_at(now() + Duration::seconds(31)),
            vec![TickKind::Fast]
        );
    }

    /// **安静下来之后四拍仍然各按各的周期跑。**
    #[test]
    fn every_scale_runs_on_its_own_cadence() {
        let mut schedule = scheduler();
        // 一直有人说话：只该有快节拍到点。
        schedule.record_activity(now());
        assert_eq!(
            schedule.due_at(now() + Duration::seconds(31)),
            vec![TickKind::Fast]
        );
        schedule.mark_ran(TickKind::Fast, now() + Duration::seconds(31));

        // 半小时没人说话 → Idle：快节拍不再跑，慢的照跑。
        let idle_now = now() + Duration::minutes(31);
        let due = schedule.due_at(idle_now);
        assert!(
            !due.contains(&TickKind::Fast),
            "没人在场时快节拍没有意义：{due:?}"
        );
        assert!(due.contains(&TickKind::Normal));
        assert!(
            !due.contains(&TickKind::Reflection),
            "复盘要六小时才到点：{due:?}"
        );

        // 一整天没人 → Offline：只剩维护。
        let offline_now = now() + Duration::hours(25);
        assert_eq!(schedule.activity_at(offline_now), ActivityState::Offline);
        assert_eq!(schedule.due_at(offline_now), vec![TickKind::Maintenance]);
    }

    /// **Idle 不等于什么都不做**：整理与维护照跑，省下的是模型的钱。
    #[test]
    fn idle_still_does_maintenance_but_never_pays_for_a_model() {
        assert!(ActivityState::Idle.allows(TickKind::Maintenance));
        assert!(ActivityState::Idle.allows(TickKind::Reflection));
        assert!(!ActivityState::Idle.allows(TickKind::Fast));

        let reflection = TickBudget::for_kind(TickKind::Reflection);
        assert!(reflection.model_calls > 0, "在场时复盘允许用模型");
        let idle = reflection.quietened(ActivityState::Idle);
        assert_eq!(idle.model_calls, 0, "不在场时一次模型都不许调");
        assert!(idle.thoughts > 0, "但她仍然可以想点事");

        let offline = reflection.quietened(ActivityState::Offline);
        assert_eq!(offline.model_calls, 0);
        assert_eq!(offline.thoughts, 0, "离线时连念头都不再生成");
        assert!(offline.memories <= 8, "读库也要更省");
    }

    /// **维护那一拍一次模型都不调**：衰减、过期、清理、校准都是纯算术。
    #[test]
    fn maintenance_and_fast_ticks_do_not_need_semantics() {
        assert!(!TickKind::Maintenance.needs_semantics());
        assert!(!TickKind::Fast.needs_semantics());
        assert_eq!(TickBudget::for_kind(TickKind::Maintenance).model_calls, 0);
        assert!(TickKind::Reflection.needs_semantics());
    }

    /// **预算超了就是超了**：这一拍停下来，不"再想一会儿"。
    #[test]
    fn the_budget_stops_runaway_cognition() {
        let budget = TickBudget::for_kind(TickKind::Maintenance);
        let mut spend = TickSpend::default();
        assert_eq!(
            spend.charge_model(budget),
            Err(TickError::BudgetExhausted {
                field: "model_calls"
            })
        );
        assert_eq!(
            spend.charge_memories(budget, budget.memories + 1),
            Err(TickError::BudgetExhausted { field: "memories" })
        );
        assert_eq!(
            spend.charge_thoughts(budget, 1),
            Err(TickError::BudgetExhausted { field: "thoughts" })
        );

        // 念头额度是有限的，而且是"还剩几条"这种可查的数。
        let reflection = TickBudget::for_kind(TickKind::Reflection);
        let mut spend = TickSpend::default();
        spend
            .charge_thoughts(reflection, reflection.thoughts)
            .expect("刚好用完");
        assert_eq!(spend.thoughts_left(reflection), 0);
        assert_eq!(
            spend.charge_thoughts(reflection, 1),
            Err(TickError::BudgetExhausted { field: "thoughts" })
        );

        // 时间也是一条：超时同样停。
        assert!(reflection.expired(Duration::seconds(31)));
        assert!(!reflection.expired(Duration::seconds(29)));
    }

    /// **账目说得清这一拍干了什么、为什么停。**
    #[test]
    fn the_report_says_what_happened_and_why_it_stopped() {
        let mut report = TickReport::new(TickKind::Reflection, ActivityState::Idle, now());
        report.note("open-loop review: 2 reviewed, 1 expired");
        report.charge(TickSpend {
            memories: 3,
            thoughts: 1,
            ..TickSpend::default()
        });
        report.stop_for_budget("model_calls");
        report.finish(now() + Duration::seconds(2));

        let line = report.describe();
        assert!(line.contains("tick[reflection]"), "{line}");
        assert!(line.contains("activity=idle"), "{line}");
        assert!(line.contains("thoughts=1"), "{line}");
        assert!(line.contains("stopped_by=model_calls"), "{line}");
        assert!(!report.is_noop());
        assert_eq!(report.lines().len(), 1);
    }

    /// 时间表的规则表本身要过关：周期必须递增、两个安静阈值必须有序。
    #[test]
    fn the_tuning_is_validated() {
        assert!(TickTuning::default().validate().is_ok());
        assert_eq!(
            TickTuning {
                fast_interval: Duration::minutes(20),
                ..TickTuning::default()
            }
            .validate(),
            Err(TickError::IntervalsNotOrdered)
        );
        assert_eq!(
            TickTuning {
                idle_after: Duration::hours(30),
                ..TickTuning::default()
            }
            .validate(),
            Err(TickError::IdleAfterOffline)
        );
        assert_eq!(
            TickTuning {
                maintenance_interval: Duration::zero(),
                ..TickTuning::default()
            }
            .validate(),
            Err(TickError::NonPositiveInterval {
                field: "maintenance_interval"
            })
        );
    }

    /// 下一拍什么时候到——宿主据此决定要不要叫她。
    #[test]
    fn the_next_due_instant_is_answerable() {
        let schedule = scheduler();
        let (kind, at) = schedule
            .next_due_at(now())
            .expect("something is due eventually");
        assert_eq!(kind, TickKind::Fast, "最快的那一拍先到");
        assert!(at > now());
        assert_eq!(schedule.last_run_at(TickKind::Fast), now());

        // 跑到点上之后，下一拍往后推。
        let mut schedule = schedule;
        let later = now() + Duration::seconds(31);
        schedule.mark_ran(TickKind::Fast, later);
        let (kind, at) = schedule.next_due_at(later).expect("next");
        assert_eq!(kind, TickKind::Fast);
        assert!(at > later);
    }
}
