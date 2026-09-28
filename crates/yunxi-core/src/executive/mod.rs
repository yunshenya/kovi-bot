//! Executive control: bounded arbitration, budgets, plans, expectations and
//! model-tier selection. This module owns metadata and policy, never side
//! effects or hidden chain-of-thought.

macro_rules! executive_id {
    ($name:ident) => {
        #[derive(
            Debug,
            Clone,
            Copy,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            serde::Serialize,
            serde::Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(uuid::Uuid);

        impl $name {
            #[must_use]
            pub fn new() -> Self {
                Self(uuid::Uuid::new_v4())
            }

            #[must_use]
            pub const fn from_uuid(value: uuid::Uuid) -> Self {
                Self(value)
            }

            #[must_use]
            pub const fn as_uuid(&self) -> &uuid::Uuid {
                &self.0
            }

            #[must_use]
            pub const fn into_uuid(self) -> uuid::Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl From<uuid::Uuid> for $name {
            fn from(value: uuid::Uuid) -> Self {
                Self::from_uuid(value)
            }
        }

        impl From<$name> for uuid::Uuid {
            fn from(value: $name) -> Self {
                value.into_uuid()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(formatter)
            }
        }
    };
}

executive_id!(ExpectationId);
executive_id!(DecisionRecordId);

pub mod arbiter;
pub mod decision;
mod decision_record;
mod outgoing;
mod persistence;
pub mod plan;
mod policy;
mod snapshot;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub use crate::world_model::expectation::{
    Expectation, ExpectationObservation, ExpectationSnapshot, ExpectationStatus,
    ExpectationSubject, ExpectedEventPattern, ResolvedExpectation, TOOL_BATCH_OPERATION,
};
pub use decision_record::{
    DecisionActionKind, DecisionRecord, DecisionRecordRetention, DecisionRecordSnapshot,
    DecisionRecordStore, ExecutiveReasonTag, MAX_REASON_TAGS,
};
pub use outgoing::OutgoingSource;
pub use persistence::{
    DecisionRecordPersistence, ExecutivePersistenceError, ExecutiveScope, ExecutiveStore,
    ExecutiveStoreFuture, ExpectationStore,
};
pub use policy::{ExecutivePolicy, ExecutivePolicyError, ExpressionPolicy};
pub use snapshot::{
    ExecutiveSnapshot, ExpectationSnapshot as SnapshotExpectation, MAX_SNAPSHOT_ITEMS,
};

#[derive(Debug)]
struct ExecutiveState {
    expectations: VecDeque<Expectation>,
    expectation_scopes: HashMap<ExpectationId, ExecutiveScope>,
    decisions: DecisionRecordStore,
    decision_scopes: HashMap<DecisionRecordId, ExecutiveScope>,
    capability: crate::CognitiveCapabilitySnapshot,
    version: u64,
    /// 各作用域最近几次**真的开了口**的时刻（进程内限流用）。
    ///
    /// 与 `calibration` / `prediction` 两个账本同一条先例：**不落盘**。跨重启
    /// 记住"她昨天说过几句"不是这里要解决的问题，而把限流状态持久化会带来
    /// 一个没人读的快照字段。重启之后冷却从头算，这是如实的。
    expression_marks: HashMap<ExecutiveScope, VecDeque<DateTime<Utc>>>,
    expression_order: VecDeque<ExecutiveScope>,
}

/// 每个作用域最多记住几次开口；更早的不再参与限流判定。
const MAX_EXPRESSION_MARKS_PER_SCOPE: usize = 64;
/// 限流最多覆盖多少个作用域（与预期配额同一量级的保守上限）。
const MAX_EXPRESSION_SCOPES: usize = 256;
/// 24 小时窗口，配额判据用它。
const EXPRESSION_QUOTA_WINDOW_SECS: i64 = 24 * 60 * 60;

/// **一次表达请求**：要裁决的是"这一轮许不许开口"。
///
/// 它刻意**不含冲动强度**：许不许开口与她有多想说是两件事，把冲动传进来只会
/// invite 一个"冲动够高就放行"的滑坡——那正是把政策混回判定的老路。冲动由
/// 调用方自己留着，用于记账与表达提案。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExpressionRequest {
    /// 这一轮是不是冲她来的。冷却**只压她自己的主动**，从不压答话。
    pub addressed: bool,
    /// 紧急度（`0..=1`）：够高可以打破冷却与负载这两道"时机不对"的闸门。
    pub urgency: f32,
    /// 结构上投得出去吗（没有落点时不必问政策）。
    pub deliverable: bool,
    /// 宿主报来的系统负载（`0..=100`）；`None` = 没有读数，不因此否决。
    pub system_load: Option<u8>,
}

impl ExpressionRequest {
    /// 一条入站消息：冲她来的、结构上有落点、没有负载读数。
    #[must_use]
    pub const fn inbound(deliverable: bool) -> Self {
        Self {
            addressed: true,
            urgency: 0.0,
            deliverable,
            system_load: None,
        }
    }
}

/// 政策否决的理由。它只回答"为什么不许"，不回答"她有多想说"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionVetoReason {
    /// 24 小时配额用完。
    DailyLimitReached,
    /// 系统负载过高。
    SystemBusy,
    /// 冷却还没过（只对主动开口生效）。
    CooldownActive,
    /// 这一轮没有可投递的落点。
    TargetUnavailable,
}

/// **Executive 对一次表达的裁决。**
///
/// 它是"Executive 拥有最终行为决策权"的载体：表达判定给出"她有多想说"，这里给出
/// "许不许说"。两者都同意才轮到模型——`Veto` 一票否决，而 `Approve` **不是**
/// "必须说"（她仍然可以对一次批准选择沉默，那是判定自己的事）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionVerdict {
    Approve,
    Veto(ExpressionVetoReason),
}

impl ExpressionVerdict {
    #[must_use]
    pub const fn is_approved(self) -> bool {
        matches!(self, Self::Approve)
    }

    #[must_use]
    pub const fn veto_reason(self) -> Option<ExpressionVetoReason> {
        match self {
            Self::Approve => None,
            Self::Veto(reason) => Some(reason),
        }
    }
}

/// Thread-safe synchronous state holder. Callers take a clone snapshot before
/// any model await; no Executive lock is held while a backend runs.
#[derive(Debug, Clone)]
pub struct ExecutiveController {
    policy: ExecutivePolicy,
    state: Arc<Mutex<ExecutiveState>>,
}

pub type ExecutiveRuntime = ExecutiveController;

impl ExecutiveController {
    pub fn new(policy: ExecutivePolicy) -> Result<Self, ExecutivePolicyError> {
        policy.validate()?;
        let decisions = DecisionRecordStore::new(DecisionRecordRetention {
            max_records: policy.decision_record_limit,
            ..DecisionRecordRetention::default()
        })
        .map_err(|_| ExecutivePolicyError::InvalidBound {
            field: "decision_record_limit",
        })?;
        Ok(Self {
            policy,
            state: Arc::new(Mutex::new(ExecutiveState {
                expectations: VecDeque::new(),
                expectation_scopes: HashMap::new(),
                decisions,
                decision_scopes: HashMap::new(),
                capability: crate::CognitiveCapabilitySnapshot::default(),
                version: 0,
                expression_marks: HashMap::new(),
                expression_order: VecDeque::new(),
            })),
        })
    }

    #[must_use]
    pub fn policy(&self) -> ExecutivePolicy {
        self.policy
    }

    /// 全局诊断快照。模型上下文必须使用按作用域过滤的快照。
    #[must_use]
    pub fn snapshot(&self) -> ExecutiveSnapshot {
        self.snapshot_matching(|_| true)
    }

    pub(crate) fn snapshot_for_scope(&self, scope: &ExecutiveScope) -> ExecutiveSnapshot {
        self.snapshot_matching(|owner| {
            owner.is_some_and(|owner| owner == scope || *owner == ExecutiveScope::Global)
        })
    }

    fn snapshot_matching(
        &self,
        visible: impl Fn(Option<&ExecutiveScope>) -> bool,
    ) -> ExecutiveSnapshot {
        let state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let expectations: Vec<_> = state
            .expectations
            .iter()
            .filter(|item| visible(state.expectation_scopes.get(&item.id)))
            .take(MAX_SNAPSHOT_ITEMS)
            .cloned()
            .collect();
        let mut decisions = state.decisions.recent();
        decisions.retain(|item| visible(state.decision_scopes.get(&item.id)));
        if decisions.len() > MAX_SNAPSHOT_ITEMS {
            decisions = decisions.split_off(decisions.len() - MAX_SNAPSHOT_ITEMS);
        }
        ExecutiveSnapshot {
            expectation_scopes: expectations
                .iter()
                .filter_map(|item| {
                    state
                        .expectation_scopes
                        .get(&item.id)
                        .map(|scope| (item.id, scope.clone()))
                })
                .collect(),
            decision_scopes: decisions
                .iter()
                .filter_map(|item| {
                    state
                        .decision_scopes
                        .get(&item.id)
                        .map(|scope| (item.id, scope.clone()))
                })
                .collect(),
            pending_expectations: expectations,
            recent_decisions: decisions,
            cognitive_capability: state.capability.clone(),
            version: state.version,
        }
    }

    #[must_use]
    pub fn version(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .version
    }

    pub fn set_capability(
        &self,
        capability: crate::CognitiveCapabilitySnapshot,
    ) -> Result<(), &'static str> {
        capability.validate()?;
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        if state.capability != capability {
            state.capability = capability;
            bump(&mut state.version);
        }
        Ok(())
    }

    /// Whether an equivalent expectation is already pending.
    ///
    /// Two turns that expect the same thing are the same expectation, and
    /// re-registering it would spend a second slot of a bounded quota on a
    /// duplicate answer. Equality ignores the id and the observation deadline:
    /// what matters is the pattern and the action it came from.
    #[must_use]
    pub fn has_pending_expectation(
        &self,
        source_action_id: crate::ActionId,
        expected_event: &ExpectedEventPattern,
    ) -> bool {
        let state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        state.expectations.iter().any(|expectation| {
            expectation.status == ExpectationStatus::Pending
                && expectation.source_action_id == source_action_id
                && &expectation.expected_event == expected_event
        })
    }

    pub fn register_expectation(&self, expectation: Expectation) -> Result<bool, &'static str> {
        self.register_expectation_for_scope(ExecutiveScope::Global, expectation)
    }

    /// 这个作用域里还有多少条没结算的预期。
    ///
    /// 表达判定要拿它当"她手上还有没有悬着的事"的判据。用 `snapshot_for_scope`
    /// 数是不行的：那个投影是给模型看的有界视图，只保留 `MAX_SNAPSHOT_ITEMS`
    /// 条，数出来永远不超过 8；这里要的是这个作用域的真实条数。
    #[must_use]
    pub fn pending_expectation_count_for(&self, scope: &ExecutiveScope) -> usize {
        let state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        state
            .expectations
            .iter()
            .filter(|expectation| expectation.status == ExpectationStatus::Pending)
            .filter(|expectation| {
                state
                    .expectation_scopes
                    .get(&expectation.id)
                    .is_none_or(|owner| owner == scope || owner == &ExecutiveScope::Global)
            })
            .count()
    }

    /// 这个作用域里还没结算的那几条预期（最旧的在前，最多 `limit` 条）。
    ///
    /// 与 [`Self::pending_expectation_count_for`] 是一对：计数回答"有几件"，
    /// 这一份回答"是哪几件"。表达判定要记下"她在等什么"时用的是后者——
    /// 只说"还在等"而说不出等的是哪一条，到点重新评估时就无从对上。
    #[must_use]
    pub fn pending_expectation_ids_for(
        &self,
        scope: &ExecutiveScope,
        limit: usize,
    ) -> Vec<ExpectationId> {
        let state = self.state.lock().expect("executive state lock");
        state
            .expectations
            .iter()
            .filter(|expectation| expectation.status == ExpectationStatus::Pending)
            .filter(|expectation| {
                state
                    .expectation_scopes
                    .get(&expectation.id)
                    .is_some_and(|owner| owner == scope || matches!(owner, ExecutiveScope::Global))
            })
            .map(|expectation| expectation.id)
            .take(limit)
            .collect()
    }

    /// Register an expectation with an explicit owner for scoped erasure.
    pub fn register_expectation_for_scope(
        &self,
        scope: ExecutiveScope,
        expectation: Expectation,
    ) -> Result<bool, &'static str> {
        expectation.validate()?;
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        if state.expectations.len() >= crate::world_model::expectation::MAX_EXPECTATIONS {
            return Ok(false);
        }
        if state.expectations.iter().any(|existing| {
            existing.source_action_id == expectation.source_action_id
                && state
                    .expectation_scopes
                    .get(&existing.id)
                    .is_some_and(|existing_scope| existing_scope == &scope)
        }) {
            return Ok(false);
        }
        let pending_in_scope = state
            .expectations
            .iter()
            .filter(|existing| {
                state
                    .expectation_scopes
                    .get(&existing.id)
                    .is_some_and(|existing_scope| existing_scope == &scope)
            })
            .count();
        if pending_in_scope >= self.policy.expectation_limit {
            return Ok(false);
        }
        state.expectation_scopes.insert(expectation.id, scope);
        state.expectations.push_back(expectation);
        prune_scope_indexes(&mut state);
        bump(&mut state.version);
        Ok(true)
    }

    /// Observe one valid world event against all pending expectations. Terminal
    /// statuses are reported to the caller and removed from the pending
    /// projection, so satisfied/expired rows cannot consume future quota.
    ///
    /// 四个终态**都要**上报：`retain(Pending)` 在同一趟里把非 Pending 的全部删掉，
    /// 落进空分支的终态既不会被调用方看到、也不会当场清理。
    ///
    /// Identifier-only 形态，供只需要计数或断言的调用方使用；Core 的运行时用
    /// [`Self::observe_expectations_resolved`]，因为要把结果送回它所属的任务。
    pub fn observe_expectations(&self, event: &crate::WorldEvent) -> ExpectationObservation {
        let mut observation = ExpectationObservation::default();
        for resolved in self.observe_expectations_resolved(event) {
            match resolved.status {
                ExpectationStatus::Satisfied => observation.satisfied.push(resolved.expectation.id),
                ExpectationStatus::Expired => observation.expired.push(resolved.expectation.id),
                ExpectationStatus::Violated => observation.violated.push(resolved.expectation.id),
                ExpectationStatus::Cancelled => observation.cancelled.push(resolved.expectation.id),
                ExpectationStatus::Pending => {}
            }
        }
        observation
    }

    /// Observes one event and returns the expectations that reached a terminal
    /// status, each with the expectation it was.
    ///
    /// The tracker removes terminal expectations in the same pass, so a caller
    /// that needs to tell a task what it expected can only do so from here.
    pub fn observe_expectations_resolved(
        &self,
        event: &crate::WorldEvent,
    ) -> Vec<ResolvedExpectation> {
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let now = Utc::now();
        let event_scope = crate::executive::ExecutiveScope::for_event(event);
        let scopes = state.expectation_scopes.clone();
        let mut resolved = Vec::new();
        for expectation in &mut state.expectations {
            let scope = scopes
                .get(&expectation.id)
                .cloned()
                .unwrap_or(crate::executive::ExecutiveScope::Global);
            // A deadline is about time, not about subject matter: anything that
            // passes through the runtime may notice one has passed. A *match* is
            // about subject matter, so an expectation owned by one conversation
            // must never be satisfied by another conversation's event.
            let status = if scope.admits(&event_scope) {
                expectation.observe(event, now)
            } else if expectation.expire_if_due(now) {
                ExpectationStatus::Expired
            } else {
                expectation.status
            };
            if status.is_terminal() {
                resolved.push(ResolvedExpectation {
                    expectation: expectation.clone(),
                    status,
                    scope,
                });
            }
        }
        if !resolved.is_empty() {
            state
                .expectations
                .retain(|expectation| expectation.status == ExpectationStatus::Pending);
            prune_scope_indexes(&mut state);
            bump(&mut state.version);
        }
        resolved
    }

    /// Resolves every pending expectation that belongs to `trace_root`.
    ///
    /// A task that has stopped producing events can no longer satisfy anything
    /// it expected: whatever it was waiting for did not arrive. Wall-clock
    /// deadlines cannot express this, because a task that goes quiet may not
    /// outlive its own deadline — so the lifecycle, not the clock, is what
    /// settles these.
    pub fn settle_trace_expectations(
        &self,
        trace_root: crate::EventId,
    ) -> Vec<ResolvedExpectation> {
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let scopes = state.expectation_scopes.clone();
        let mut resolved = Vec::new();
        for expectation in &mut state.expectations {
            if expectation.trace_root() != Some(trace_root) {
                continue;
            }
            if expectation.expire_if_due(Utc::now()) || expectation.violate() {
                let scope = scopes
                    .get(&expectation.id)
                    .cloned()
                    .unwrap_or(crate::executive::ExecutiveScope::Global);
                resolved.push(ResolvedExpectation {
                    expectation: expectation.clone(),
                    status: expectation.status,
                    scope,
                });
            }
        }
        if !resolved.is_empty() {
            state
                .expectations
                .retain(|expectation| expectation.status == ExpectationStatus::Pending);
            prune_scope_indexes(&mut state);
            bump(&mut state.version);
        }
        resolved
    }

    /// 按**挂钟**结算到期的预期，返回完整结算结果。
    ///
    /// 与 [`Self::observe_expectations_resolved`] 的分工：那一条是"有事件路过时
    /// 顺手看一眼钟"，这一条只认钟、不需要任何事件。差别在**什么时候**用得着：
    /// 事件被拒（`RejectedEvent`）或状态不接受（`RejectedState`）时，运行时会在
    /// 到达那条顺手检查**之前**就返回，于是"钟一直在走"这件事没人负责。回合入口
    /// 显式调这一条，把"这个回合之前就到期的预期"先结掉。
    ///
    /// **必须返回 [`ResolvedExpectation`] 而不是 id。** 到期的意义是把"我以为会
    /// 发生、结果没发生"变成一条可以进情绪与账本的误差（见
    /// [`crate::PredictionError::from_resolved`]），而那条误差要的是预期本身的
    /// 形状与作用域；只回一串 id 的话，调用方拿不到足够的信息，过期就只是"删掉
    /// 一行"，闭环断在这里。
    pub fn expire_expectations(&self) -> Vec<ResolvedExpectation> {
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let now = Utc::now();
        let scopes = state.expectation_scopes.clone();
        let mut expired = Vec::new();
        for expectation in &mut state.expectations {
            if expectation.expire_if_due(now) {
                let scope = scopes
                    .get(&expectation.id)
                    .cloned()
                    .unwrap_or(ExecutiveScope::Global);
                expired.push(ResolvedExpectation {
                    expectation: expectation.clone(),
                    status: expectation.status,
                    scope,
                });
            }
        }
        if !expired.is_empty() {
            state
                .expectations
                .retain(|expectation| expectation.status == ExpectationStatus::Pending);
            prune_scope_indexes(&mut state);
            bump(&mut state.version);
        }
        expired
    }

    /// 撤回指定预期：它们**从来没有被尝试过**，所以不该被当成落空。
    ///
    /// 用途只有一个，但那一个是非有不可的：计划在派发**之前**就把预期登记好了
    /// （"结果比预期先到就没人能发现"，见 `CognitiveRuntime::register_plan_expectations`），
    /// 而这一轮随后可能被顶掉（stop、租约失效、宿主守卫）——那些行动从未发出。
    /// 不撤回的话，它们会在到点时以 `Expired` 收场，被 [`crate::CalibrationOutcome`]
    /// 记成"这个工具不准"，于是**一次取消把她的工具名声弄坏了，尽管工具一次都没被调用**。
    ///
    /// 只有仍然是 `Pending` 的会被撤回；已经结算的交给既有的结算路径，不在这里
    /// 抢答。落进终态的会与其它结算一样从待办里摘掉。
    pub fn withdraw_expectations(&self, ids: &[ExpectationId]) -> Vec<ResolvedExpectation> {
        if ids.is_empty() {
            return Vec::new();
        }
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let scopes = state.expectation_scopes.clone();
        let mut withdrawn = Vec::new();
        for expectation in &mut state.expectations {
            if !ids.contains(&expectation.id) || !expectation.cancel() {
                continue;
            }
            let scope = scopes
                .get(&expectation.id)
                .cloned()
                .unwrap_or(ExecutiveScope::Global);
            withdrawn.push(ResolvedExpectation {
                expectation: expectation.clone(),
                status: expectation.status,
                scope,
            });
        }
        if !withdrawn.is_empty() {
            state
                .expectations
                .retain(|expectation| expectation.status == ExpectationStatus::Pending);
            prune_scope_indexes(&mut state);
            bump(&mut state.version);
        }
        withdrawn
    }

    /// **这一轮许不许开口。**
    ///
    /// 这是 Executive 在表达链上的**唯一裁决入口**，也是"她想说"与"她该说"
    /// 的分界：判定层回答前者，这里回答后者。判据只有政策四样——有没有落点、
    /// 负载、冷却、24 小时配额；**冲动强度不参与**，因为"很想说"永远不是
    /// "可以说"的理由。
    ///
    /// 紧急度可以打破冷却与负载这两道"时机不对"的闸门，但**破不了配额**：
    /// 时机可以商量，上限不行。
    #[must_use]
    pub fn evaluate_expression(
        &self,
        scope: &ExecutiveScope,
        request: &ExpressionRequest,
        now: DateTime<Utc>,
    ) -> ExpressionVerdict {
        let policy = self.policy.expression;
        // 无状态的那一半（落点 / 负载 / 紧急豁免）与主动路径共用同一份判据。
        let stateless = policy.evaluate(request);
        if !stateless.is_approved() {
            return stateless;
        }
        let urgent = request.urgency.is_finite() && request.urgency >= policy.urgency_override;
        // 冷却与配额是"她最近说过几次"，只有 Executive 记着账。
        if !request.addressed && !urgent {
            let state = self.state.lock().expect("executive state lock");
            if let Some(marks) = state.expression_marks.get(scope)
                && let Some(last) = marks.back()
                && !cooldown_elapsed(*last, now, policy.cooldown)
            {
                return ExpressionVerdict::Veto(ExpressionVetoReason::CooldownActive);
            }
        }
        if let Some(limit) = policy.daily_limit {
            let state = self.state.lock().expect("executive state lock");
            let used = state.expression_marks.get(scope).map_or(0, |marks| {
                marks
                    .iter()
                    .filter(|mark| within_quota_window(**mark, now))
                    .count()
            });
            if used >= limit as usize {
                return ExpressionVerdict::Veto(ExpressionVetoReason::DailyLimitReached);
            }
        }
        ExpressionVerdict::Approve
    }

    /// 记下"她这一轮真的开了口"。
    ///
    /// 冷却与配额都从这一份标记里读出来，所以它必须在**动作真的派发之后**调用，
    /// 而不是判定批准的时候：一次被模型丢掉、或被投递拒绝的开口没有发生，
    /// 记成发生会让冷却白白吃掉下一步。
    pub fn record_expression(&self, scope: &ExecutiveScope, now: DateTime<Utc>) {
        let mut state = self.state.lock().expect("executive state lock");
        if !state.expression_marks.contains_key(scope) {
            state.expression_order.push_back(scope.clone());
            while state.expression_order.len() > MAX_EXPRESSION_SCOPES {
                if let Some(expired) = state.expression_order.pop_front() {
                    state.expression_marks.remove(&expired);
                }
            }
        }
        let marks = state.expression_marks.entry(scope.clone()).or_default();
        while marks.len() >= MAX_EXPRESSION_MARKS_PER_SCOPE {
            marks.pop_front();
        }
        marks.push_back(now);
        let version = &mut state.version;
        bump(version);
    }

    pub fn record_decision(&self, record: DecisionRecord) -> Result<bool, &'static str> {
        self.record_decision_for_scope(ExecutiveScope::Global, record)
    }

    /// Record decision metadata with an explicit owner for scoped erasure.
    pub fn record_decision_for_scope(
        &self,
        scope: ExecutiveScope,
        record: DecisionRecord,
    ) -> Result<bool, &'static str> {
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let recorded = state.decisions.record(record, Utc::now())?;
        if recorded {
            if let Some(record) = state.decisions.recent().last() {
                state.decision_scopes.insert(record.id, scope);
            }
            prune_scope_indexes(&mut state);
            bump(&mut state.version);
        }
        Ok(recorded)
    }

    /// Restore a bounded persisted snapshot without holding the state lock
    /// across any asynchronous boundary.  The persisted representation is
    /// validated before the live state is replaced, so a corrupt row leaves
    /// the current controller untouched and the host can safely discard it.
    ///
    /// **不是给宿主用的入口**：宿主一律走 [`Self::restore_startup_snapshot`]
    /// ——库里那份能力位是上一进程的事实，必须按当前启动事实校正、并相应推进
    /// 版本。这里保留为 crate 内部的装载原语（`restore_startup_snapshot` 与
    /// 往返测试共用）；对外不再是公开面，因为公开项必须有生产消费者
    /// （`scripts/ci-check-wired.sh` 那条门禁）。
    fn restore_snapshot(&self, snapshot: ExecutiveSnapshot) -> Result<(), &'static str> {
        snapshot.validate()?;
        let now = Utc::now();
        let mut decisions = DecisionRecordStore::new(DecisionRecordRetention {
            max_records: self.policy.decision_record_limit,
            ..DecisionRecordRetention::default()
        })
        .map_err(|_| "current Executive decision policy is invalid")?;
        decisions.restore(snapshot.recent_decisions.clone(), now)?;

        let mut expectations = VecDeque::new();
        for expectation in snapshot.pending_expectations {
            expectation.validate()?;
            if expectation.status != ExpectationStatus::Pending {
                continue;
            }
            if expectations
                .iter()
                .any(|existing: &Expectation| existing.id == expectation.id)
                || expectations.len() >= self.policy.expectation_limit
            {
                continue;
            }
            expectations.push_back(expectation);
        }

        snapshot.cognitive_capability.validate()?;

        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        state.expectations = expectations;
        state.expectation_scopes = snapshot.expectation_scopes;
        state.decisions = decisions;
        state.decision_scopes = snapshot.decision_scopes;
        prune_scope_indexes(&mut state);
        state.capability = snapshot.cognitive_capability;
        state.version = snapshot.version.max(1);
        Ok(())
    }

    /// Restore a persisted snapshot while replacing its capability bits with
    /// **this process's** startup facts, advancing the version when that
    /// replacement actually changes the state.
    ///
    /// 能力位（健康度、外部可用性、已加载的清单版本）是**启动事实**，上一进程写下
    /// 的那一份不能信：换模型包、模型掉线或恢复都会让它变。替换之后这份投影与库里
    /// 那一份就不再是同一个状态，而持久化层对"同版本、不同内容"是**如实报冲突**的
    /// （防丢更新，见 `PostgresExecutiveStore::save_runtime_snapshot_for_scope`），
    /// 所以替换必须同时把版本推进一格。
    ///
    /// **不推进会怎样**（2026-09-28 线上实测）：把修好的 intrinsic 包装上、重启之后
    /// capability 由 `unavailable` 变成可用，于是每一次落盘都被判成冲突、**每秒重试
    /// 一次**（`Yunxi Executive persistence failed: executive state version conflicts
    /// with the stored version`），一直刷到下一次真实回合把版本推上去为止。
    /// 那次重启之前 7 天里同样的告警是 0 条——它不是"历史遗留的刷屏"，是开关一拨
    /// 就现形的边。
    ///
    /// 能力位没变的那些重启**不**推进版本：那次重启没有产生新状态，落盘是幂等重存。
    pub fn restore_startup_snapshot(
        &self,
        mut snapshot: ExecutiveSnapshot,
        capability: crate::model::CognitiveCapabilitySnapshot,
    ) -> Result<(), &'static str> {
        if snapshot.cognitive_capability != capability {
            snapshot.cognitive_capability = capability;
            bump(&mut snapshot.version);
        }
        self.restore_snapshot(snapshot)
    }

    /// Clear all in-memory Executive state at a completed data-erasure
    /// barrier.  Capability and policy are installation metadata rather than
    /// user-scoped content, so they remain available for the next turn.
    pub fn clear_for_data_erasure(&self) {
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        state.expectations.clear();
        state.expectation_scopes.clear();
        state.decisions = DecisionRecordStore::new(DecisionRecordRetention {
            max_records: self.policy.decision_record_limit,
            ..DecisionRecordRetention::default()
        })
        .expect("validated Executive decision policy must remain valid");
        state.decision_scopes.clear();
        // 限流标记也是那个人的数据：留着它等于擦除之后她还占着冷却与配额。
        state.expression_marks.clear();
        state.expression_order.clear();
        bump(&mut state.version);
    }

    /// Remove only Executive records attributable to one non-global scope.
    /// Explicitly scoped mutation APIs populate the ownership index; legacy
    /// calls remain global and therefore cannot be erased as another user.
    pub fn clear_for_scope_data_erasure(&self, scope: &ExecutiveScope) -> bool {
        if matches!(scope, ExecutiveScope::Global) {
            self.clear_for_data_erasure();
            return true;
        }
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let mut changed = false;
        let expectation_ids = state
            .expectations
            .iter()
            .filter(|expectation| {
                state
                    .expectation_scopes
                    .get(&expectation.id)
                    .is_some_and(|existing| existing == scope)
            })
            .map(|expectation| expectation.id)
            .collect::<Vec<_>>();
        if !expectation_ids.is_empty() {
            state
                .expectations
                .retain(|expectation| !expectation_ids.contains(&expectation.id));
            for id in expectation_ids {
                state.expectation_scopes.remove(&id);
            }
            changed = true;
        }

        let decision_ids = state
            .decisions
            .recent()
            .into_iter()
            .filter(|decision| {
                state
                    .decision_scopes
                    .get(&decision.id)
                    .is_some_and(|existing| existing == scope)
            })
            .map(|decision| decision.id)
            .collect::<Vec<_>>();
        let removed_decisions = state
            .decisions
            .remove_where(|decision| decision_ids.contains(&decision.id));
        if removed_decisions > 0 {
            for decision_id in decision_ids {
                state.decision_scopes.remove(&decision_id);
            }
            changed = true;
        }
        if state.expression_marks.remove(scope).is_some() {
            state.expression_order.retain(|existing| existing != scope);
            changed = true;
        }
        prune_scope_indexes(&mut state);
        if changed {
            bump(&mut state.version);
        }
        changed
    }
}

/// 冷却过了吗。
fn cooldown_elapsed(
    last: DateTime<Utc>,
    now: DateTime<Utc>,
    cooldown: std::time::Duration,
) -> bool {
    let Ok(cooldown) = chrono::Duration::from_std(cooldown) else {
        return true;
    };
    now.signed_duration_since(last) >= cooldown
}

/// 这条标记还在 24 小时配额窗口里吗。
fn within_quota_window(mark: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(mark) < chrono::Duration::seconds(EXPRESSION_QUOTA_WINDOW_SECS)
}

impl Default for ExecutiveController {
    fn default() -> Self {
        Self::new(ExecutivePolicy::default()).expect("default Executive policy is valid")
    }
}

fn bump(version: &mut u64) {
    *version = version.saturating_add(1).max(1);
}

fn prune_scope_indexes(state: &mut ExecutiveState) {
    let expectation_ids = state
        .expectations
        .iter()
        .map(|expectation| expectation.id)
        .collect::<std::collections::HashSet<_>>();
    state
        .expectation_scopes
        .retain(|id, _| expectation_ids.contains(id));

    let decision_ids = state
        .decisions
        .recent()
        .into_iter()
        .map(|decision| decision.id)
        .collect::<std::collections::HashSet<_>>();
    state
        .decision_scopes
        .retain(|id, _| decision_ids.contains(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_snapshot_excludes_records_without_an_owner() {
        let controller = ExecutiveController::default();
        let expectation = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::Custom("unowned".to_owned()),
            0.8,
            None,
        );
        let decision = DecisionRecord::new(EventId::new(), DecisionDisposition::Silent, Utc::now());
        assert!(
            controller
                .register_expectation(expectation.clone())
                .unwrap()
        );
        assert!(controller.record_decision(decision).unwrap());
        {
            let mut state = controller.state.lock().unwrap();
            state.expectation_scopes.clear();
            state.decision_scopes.clear();
        }
        let snapshot = controller.snapshot_for_scope(&ExecutiveScope::Global);
        assert!(snapshot.pending_expectations.is_empty());
        assert!(snapshot.recent_decisions.is_empty());
        assert_eq!(
            controller.snapshot().pending_expectations,
            vec![expectation]
        );
    }

    /// **启动事实换了 ⇔ 版本必须推进一格**，否则落盘永远冲突。
    ///
    /// 2026-09-28 线上：把修好的 intrinsic 包装上、重启之后 capability 由
    /// `unavailable` 变成 `text_available/vision_available`，而库里那一行还是旧事实，
    /// 于是每一次保存都是"同版本、不同内容"，`Yunxi Executive persistence failed:
    /// executive state version conflicts with the stored version` **每秒一条**，
    /// 一直刷到下一次真实回合把版本推上去。判据：替换能力位必须同时 `bump`。
    ///
    /// 变异：把 `restore_startup_snapshot` 里那行 `bump(&mut snapshot.version)` 删掉
    /// ⇒ 第一条断言红（版本没动）；把 `!=` 改成 `==` ⇒ 第二条断言红（没变也推进）。
    #[test]
    fn startup_facts_advance_the_version_only_when_they_actually_change() {
        // 线上那一次的形状：库里是"intrinsic 不可用"，启动事实是"能看能读"。
        let unavailable = crate::model::CognitiveCapabilitySnapshot::default();
        let available = crate::model::CognitiveCapabilitySnapshot::intrinsic(
            crate::model::ModelHealth::Degraded,
            None,
            true,
        );
        let persisted = ExecutiveSnapshot {
            cognitive_capability: unavailable.clone(),
            version: 40,
            ..Default::default()
        };

        // 启动事实变了：能力位被替换，版本推进到 41——这样落盘才是"版本更高"。
        let controller = ExecutiveController::default();
        controller
            .restore_startup_snapshot(persisted.clone(), available.clone())
            .expect("startup snapshot restores");
        let restored = controller.snapshot();
        assert_eq!(restored.cognitive_capability, available);
        assert_eq!(
            restored.version, 41,
            "启动事实变了却没推进版本 ⇒ 库里那句 WHERE version < EXCLUDED.version 不成立，保存必冲突"
        );

        // 启动事实没变：这是幂等重存，版本不许动。
        let controller = ExecutiveController::default();
        controller
            .restore_startup_snapshot(persisted, unavailable.clone())
            .expect("startup snapshot restores");
        assert_eq!(controller.snapshot().version, 40);
        assert_eq!(controller.snapshot().cognitive_capability, unavailable);
    }

    #[test]
    fn snapshot_round_trip_preserves_owners_and_legacy_is_not_global() {
        let controller = ExecutiveController::default();
        let scope = ExecutiveScope::Conversation {
            conversation_id: ConversationId::new(),
        };
        let expectation = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::Custom("private".to_owned()),
            0.8,
            None,
        );
        let decision = DecisionRecord::new(EventId::new(), DecisionDisposition::Silent, Utc::now());
        assert!(
            controller
                .register_expectation_for_scope(scope.clone(), expectation.clone())
                .unwrap()
        );
        assert!(
            controller
                .record_decision_for_scope(scope.clone(), decision.clone())
                .unwrap()
        );
        let encoded = serde_json::to_value(controller.snapshot()).unwrap();
        let restored = ExecutiveController::default();
        restored
            .restore_snapshot(serde_json::from_value(encoded.clone()).unwrap())
            .unwrap();
        let own = restored.snapshot_for_scope(&scope);
        assert_eq!(own.pending_expectations, vec![expectation.clone()]);
        assert_eq!(own.recent_decisions, vec![decision]);
        let global = restored.snapshot_for_scope(&ExecutiveScope::Global);
        assert!(global.pending_expectations.is_empty());
        assert!(global.recent_decisions.is_empty());

        let mut legacy = encoded;
        legacy.as_object_mut().unwrap().remove("expectation_scopes");
        legacy.as_object_mut().unwrap().remove("decision_scopes");
        restored
            .restore_snapshot(serde_json::from_value(legacy).unwrap())
            .unwrap();
        for scope in [&scope, &ExecutiveScope::Global] {
            let snapshot = restored.snapshot_for_scope(scope);
            assert!(snapshot.pending_expectations.is_empty());
            assert!(snapshot.recent_decisions.is_empty());
        }
        assert_eq!(restored.snapshot().pending_expectations, vec![expectation]);
    }

    fn request(addressed: bool, urgency: f32) -> super::ExpressionRequest {
        super::ExpressionRequest {
            addressed,
            urgency,
            deliverable: true,
            system_load: None,
        }
    }

    fn with_policy(expression: super::ExpressionPolicy) -> ExecutiveController {
        ExecutiveController::new(ExecutivePolicy {
            decision_record_limit: 32,
            expectation_limit: 8,
            expression,
        })
        .expect("valid policy")
    }

    /// **Executive 能否决一个活生生的冲动**，而紧急破不了配额。
    ///
    /// 这一条钉的是"Executive 拥有最终行为决策权"：判定层说她很想开口，
    /// 政策说这一轮不行，结果就是不行——而且紧急度只能打破"时机不对"那两道
    /// 闸门（冷却、负载），打不破配额。
    #[test]
    fn the_executive_vetoes_a_live_impulse() {
        let now = Utc::now();
        let scope = ExecutiveScope::Global;
        // 冷却显式关掉：这一条要钉的是配额，而冷却是一道更近的闸门
        // （它先判，因为"刚刚才说过"比"今天说够了"更即时）。
        let executive = with_policy(super::ExpressionPolicy {
            daily_limit: Some(1),
            cooldown: std::time::Duration::ZERO,
            ..super::ExpressionPolicy::default()
        });

        assert!(
            executive
                .evaluate_expression(&scope, &request(false, 0.0), now)
                .is_approved(),
            "还没用过配额时该批准"
        );
        executive.record_expression(&scope, now);

        let vetoed = executive.evaluate_expression(&scope, &request(false, 0.0), now);
        assert_eq!(
            vetoed,
            super::ExpressionVerdict::Veto(super::ExpressionVetoReason::DailyLimitReached)
        );
        assert_eq!(
            executive.evaluate_expression(&scope, &request(false, 1.0), now),
            super::ExpressionVerdict::Veto(super::ExpressionVetoReason::DailyLimitReached),
            "紧急破不了配额：时机可以商量，上限不行"
        );
        // 冲她来的话也不破配额——它破的是**不可用**，不是政策。
        assert!(
            !executive
                .evaluate_expression(&scope, &request(true, 1.0), now)
                .is_approved()
        );
    }

    /// 冷却与负载只压**主动**开口，紧急可以破；没有落点是硬否决。
    #[test]
    fn cooldown_and_load_only_press_her_own_initiative() {
        let now = Utc::now();
        let scope = ExecutiveScope::Global;
        let executive = with_policy(super::ExpressionPolicy {
            cooldown: std::time::Duration::from_secs(600),
            busy_load: 90,
            ..super::ExpressionPolicy::default()
        });
        executive.record_expression(&scope, now - chrono::Duration::seconds(30));

        assert_eq!(
            executive.evaluate_expression(&scope, &request(false, 0.0), now),
            super::ExpressionVerdict::Veto(super::ExpressionVetoReason::CooldownActive)
        );
        assert!(
            executive
                .evaluate_expression(&scope, &request(true, 0.0), now)
                .is_approved(),
            "冷却是防她连着冒泡的，不是防她答话的"
        );
        assert!(
            executive
                .evaluate_expression(&scope, &request(false, 0.9), now)
                .is_approved(),
            "够紧急就能打破冷却"
        );

        let busy = super::ExpressionRequest {
            addressed: false,
            urgency: 0.0,
            deliverable: true,
            system_load: Some(95),
        };
        assert_eq!(
            executive.evaluate_expression(&scope, &busy, now),
            super::ExpressionVerdict::Veto(super::ExpressionVetoReason::SystemBusy)
        );

        let unreachable = super::ExpressionRequest {
            deliverable: false,
            ..busy
        };
        assert_eq!(
            executive.evaluate_expression(&scope, &unreachable, now),
            super::ExpressionVerdict::Veto(super::ExpressionVetoReason::TargetUnavailable),
            "没有落点是硬否决，负载与紧急都轮不到"
        );
    }

    /// 擦除要连限流标记一起清，否则擦掉的人还占着冷却与配额。
    #[test]
    fn erasure_clears_the_expression_marks() {
        let now = Utc::now();
        let person_id = crate::PersonId::new();
        let scope = ExecutiveScope::Person { person_id };
        let executive = with_policy(super::ExpressionPolicy {
            daily_limit: Some(1),
            cooldown: std::time::Duration::ZERO,
            ..super::ExpressionPolicy::default()
        });
        executive.record_expression(&scope, now);
        assert!(
            !executive
                .evaluate_expression(&scope, &request(false, 0.0), now)
                .is_approved()
        );

        assert!(executive.clear_for_scope_data_erasure(&scope));
        assert!(
            executive
                .evaluate_expression(&scope, &request(false, 0.0), now)
                .is_approved(),
            "擦除之后配额与冷却都该从头算"
        );
    }
    use crate::model::{CognitiveCapabilitySnapshot, ModelHealth};
    use crate::{
        ActionId, ConversationId, DecisionDisposition, EventId, EventPriority, EventScope,
        WorldEvent, WorldEventKind,
    };

    #[test]
    fn expectation_quota_is_per_scope_and_observation_releases_capacity() {
        let controller = ExecutiveController::new(ExecutivePolicy {
            expectation_limit: 2,
            ..ExecutivePolicy::default()
        })
        .expect("policy is valid");
        let scope_a = ExecutiveScope::Conversation {
            conversation_id: ConversationId::new(),
        };
        let scope_b = ExecutiveScope::Conversation {
            conversation_id: ConversationId::new(),
        };
        for scope in [&scope_a, &scope_a, &scope_b, &scope_b] {
            assert!(
                controller
                    .register_expectation_for_scope(
                        scope.clone(),
                        Expectation::new(
                            ActionId::new(),
                            ExpectedEventPattern::EventType(crate::EventType::IdleTick),
                            0.8,
                            None,
                        ),
                    )
                    .expect("expectation is valid")
            );
        }
        assert!(
            !controller
                .register_expectation_for_scope(
                    scope_a.clone(),
                    Expectation::new(
                        ActionId::new(),
                        ExpectedEventPattern::EventType(crate::EventType::IdleTick),
                        0.8,
                        None,
                    ),
                )
                .expect("expectation is valid")
        );

        // A global event is not about either conversation, so it must not
        // settle what they are waiting for. Before scope-aware matching this
        // satisfied all four, which meant one conversation's event could answer
        // another's expectation.
        let global = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::IdleTick,
        );
        assert!(
            controller.observe_expectations(&global).is_empty(),
            "全局事件不该结算任何一个会话的预期"
        );

        let in_scope = |scope: &ExecutiveScope| {
            let ExecutiveScope::Conversation { conversation_id } = scope else {
                unreachable!("this test only scopes to conversations")
            };
            WorldEvent::new(
                Utc::now(),
                EventScope::Conversation {
                    conversation_id: *conversation_id,
                },
                EventPriority::Normal,
                WorldEventKind::IdleTick,
            )
        };

        // Each conversation's own event settles its own expectations, and the
        // terminal statuses release that scope's quota.
        let observed = controller.observe_expectations(&in_scope(&scope_a));
        assert_eq!(observed.satisfied.len(), 2);
        assert!(observed.expired.is_empty());
        assert!(!observed.is_empty(), "有终态时就不该算空观察");
        let observed = controller.observe_expectations(&in_scope(&scope_b));
        assert_eq!(observed.satisfied.len(), 2);
        assert!(controller.snapshot().pending_expectations.is_empty());
        assert!(
            controller
                .register_expectation_for_scope(
                    scope_a,
                    Expectation::new(
                        ActionId::new(),
                        ExpectedEventPattern::EventType(crate::EventType::IdleTick),
                        0.8,
                        None,
                    ),
                )
                .expect("released expectation capacity can be reused")
        );
    }

    #[test]
    fn cancelled_expectations_are_reported_and_release_their_quota_at_once() {
        // 终态里 Satisfied/Expired 一直会被上报，Violated/Cancelled 却落进空分支：
        // 既不上报，也要等**下一条别的预期**变动才被 retain 顺带删掉——中间一直占着
        // `MAX_EXPECTATIONS` 的配额。将来谁真接上"预期落空/取消"这条语义，这就是静默
        // 漏掉的状态。这里把观察结果与当场清账都钉住。
        let controller = ExecutiveController::default();
        let expectation = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::EventType(crate::EventType::IdleTick),
            0.8,
            None,
        );
        assert!(
            controller
                .register_expectation_for_scope(ExecutiveScope::Global, expectation.clone())
                .expect("expectation is valid")
        );
        {
            let mut state = controller
                .state
                .lock()
                .unwrap_or_else(|lock| lock.into_inner());
            let stored = state
                .expectations
                .iter_mut()
                .find(|item| item.id == expectation.id)
                .expect("registered expectation is stored");
            // `ExpectationSet::cancel` 走的就是这一步。
            assert!(stored.cancel(), "Pending 的预期应当能取消");
        }

        let event = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::IdleTick,
        );
        let observed = controller.observe_expectations(&event);
        assert_eq!(
            observed.cancelled,
            vec![expectation.id],
            "取消掉的预期必须上报，而不是静默删掉"
        );
        assert!(observed.satisfied.is_empty(), "已经取消的不该同时算满足");
        assert!(!observed.is_empty(), "有终态时 is_empty 必须为假");
        assert!(
            controller.snapshot().pending_expectations.is_empty(),
            "终态要在同一趟里释放配额"
        );
    }

    #[test]
    fn global_erasure_clears_user_state_but_retains_capability() {
        let controller = ExecutiveController::default();
        let scope = ExecutiveScope::Conversation {
            conversation_id: ConversationId::new(),
        };
        let capability = CognitiveCapabilitySnapshot::intrinsic(ModelHealth::Healthy, None, true);

        controller
            .set_capability(capability.clone())
            .expect("capability is valid");
        controller
            .register_expectation_for_scope(
                scope.clone(),
                Expectation::new(
                    ActionId::new(),
                    ExpectedEventPattern::Custom("idle_tick".to_owned()),
                    0.7,
                    None,
                ),
            )
            .expect("expectation is valid")
            .then_some(())
            .expect("expectation was registered");
        controller
            .record_decision_for_scope(
                scope.clone(),
                DecisionRecord::new(EventId::new(), DecisionDisposition::Silent, Utc::now()),
            )
            .expect("decision is valid")
            .then_some(())
            .expect("decision was recorded");
        let before_version = controller.version();

        controller.clear_for_data_erasure();

        let snapshot = controller.snapshot();
        assert!(snapshot.pending_expectations.is_empty());
        assert!(snapshot.recent_decisions.is_empty());
        assert_eq!(snapshot.cognitive_capability, capability);
        assert!(snapshot.version > before_version);
    }
    /// `expire_expectations` 必须交出**完整的结算结果**，不能只给一串 id。
    ///
    /// 到期的意义是把"我以为会发生、结果没发生"变成一条可以进情绪与账本的误差
    /// （[`crate::PredictionError::from_resolved`]），而那条误差要的是预期本身的
    /// 形状（结局标签、关于谁）与作用域。只回 id 的话调用方拿不到足够信息，
    /// 过期就只剩"删掉一行"——闭环正好断在这里。这条用例把"结果够用"钉住：
    /// 拿返回的第一条直接折，必须折得出来。
    #[test]
    fn expiry_reports_a_full_resolution_not_just_an_id() {
        let controller = ExecutiveController::default();
        let deadline = Utc::now() - chrono::Duration::minutes(5);
        let expectation = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::ToolCompleted {
                operation: "time.now".to_owned(),
            },
            0.8,
            Some(deadline),
        );
        let id = expectation.id;
        controller
            .register_expectation_for_scope(ExecutiveScope::Global, expectation)
            .expect("valid expectation");

        let expired = controller.expire_expectations();
        assert_eq!(expired.len(), 1, "到点的那条必须被结算");
        let resolved = &expired[0];
        assert_eq!(resolved.expectation.id, id);
        assert_eq!(resolved.status, ExpectationStatus::Expired);
        assert_eq!(resolved.scope, ExecutiveScope::Global);
        assert_eq!(
            resolved.expectation.confidence, 0.8,
            "把握要跟着结果一起出来"
        );

        // 直接折成预测误差——这正是"只回 id"做不到的那一步。
        let error = crate::PredictionError::from_resolved(
            resolved,
            None,
            Utc::now(),
            crate::ExpectationTuning::default(),
        )
        .expect("到期要折出一条误差");
        assert_eq!(error.outcome, crate::ExpectationOutcome::Overdue);

        // 已经结算过的不会再来一次。
        assert!(controller.expire_expectations().is_empty());
    }

    /// 还没到点的不会被提前结算，撤回过的也不会被算成到期。
    #[test]
    fn expiry_only_touches_what_is_actually_due() {
        let controller = ExecutiveController::default();
        let future = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::ToolCompleted {
                operation: "weather.current".to_owned(),
            },
            0.5,
            Some(Utc::now() + chrono::Duration::hours(1)),
        );
        let no_deadline = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::ToolCompleted {
                operation: "web.search".to_owned(),
            },
            0.5,
            None,
        );
        for expectation in [future, no_deadline] {
            controller
                .register_expectation_for_scope(ExecutiveScope::Global, expectation)
                .expect("valid expectation");
        }
        assert!(
            controller.expire_expectations().is_empty(),
            "没到点的、以及压根没有期限的，都不该被钟结算掉"
        );
    }

    /// **挂在 goal 上的预期，由那个 goal 自己的完成事件了结。**
    ///
    /// 这条判据曾经写死 `false`：goal 作用域的预期永远无法被任何事件兑现，
    /// 只能等到期或任务静默结束——而"等这个目标完成"恰恰是它唯一该被兑现的方式。
    #[tokio::test]
    async fn a_goal_scoped_expectation_is_settled_by_its_own_goal_completion() {
        let controller = ExecutiveController::new(ExecutivePolicy::default())
            .expect("default Executive policy is valid");
        let goal_id = crate::GoalId::new();
        let other_goal = crate::GoalId::new();
        let scope = crate::executive::ExecutiveScope::Goal { goal_id };
        let expectation = Expectation::new(
            crate::ActionId::new(),
            ExpectedEventPattern::EventType(crate::EventType::GoalCompleted),
            0.7,
            Some(Utc::now() + chrono::Duration::minutes(5)),
        );
        let expectation_id = expectation.id;
        assert!(
            controller
                .register_expectation_for_scope(scope.clone(), expectation)
                .expect("registration succeeds")
        );

        // ① 另一个 goal 的完成事件不该兑现它：判据是同一个主体，不是"goal 一律不算"。
        let stranger = crate::WorldEvent::new(
            Utc::now(),
            crate::EventScope::Goal {
                goal_id: other_goal,
            },
            crate::EventPriority::High,
            crate::WorldEventKind::GoalCompleted(crate::perception::event::GoalCompletedEvent {
                goal_id: other_goal,
            }),
        );
        assert!(
            controller
                .observe_expectations_resolved(&stranger)
                .is_empty(),
            "别的 goal 完成不该消费它"
        );
        assert_eq!(
            controller.snapshot().pending_expectations.len(),
            1,
            "它仍然挂着"
        );

        // ② 它自己的 goal 完成了：这才是它等的那件事。
        let mine = crate::WorldEvent::new(
            Utc::now(),
            crate::EventScope::Goal { goal_id },
            crate::EventPriority::High,
            crate::WorldEventKind::GoalCompleted(crate::perception::event::GoalCompletedEvent {
                goal_id,
            }),
        );
        let resolved = controller.observe_expectations_resolved(&mine);
        assert_eq!(resolved.len(), 1, "同一个 goal 的完成事件该兑现它");
        assert_eq!(resolved[0].expectation.id, expectation_id);
        assert_eq!(resolved[0].status, ExpectationStatus::Satisfied);
        assert_eq!(resolved[0].scope, scope);
        assert!(
            controller.snapshot().pending_expectations.is_empty(),
            "终态之后不该再挂着"
        );
    }
}
