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

executive_id!(PlanId);
executive_id!(PlanStepId);
executive_id!(ExpectationId);
executive_id!(DecisionRecordId);

mod decision_record;
mod expectation;
mod outgoing;
mod persistence;
mod plan;
mod policy;
mod snapshot;

use chrono::Utc;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub use decision_record::{
    DecisionActionKind, DecisionRecord, DecisionRecordRetention, DecisionRecordSnapshot,
    DecisionRecordStore, ExecutiveReasonTag, MAX_REASON_TAGS,
};
pub use expectation::{
    Expectation, ExpectationObservation, ExpectationSnapshot, ExpectationStatus,
    ExpectationSubject, ExpectedEventPattern, ResolvedExpectation,
};
pub use outgoing::OutgoingSource;
pub use persistence::{
    DecisionRecordPersistence, ExecutivePersistenceError, ExecutiveScope, ExecutiveStore,
    ExecutiveStoreFuture, ExpectationStore, PlanStore,
};
pub use plan::{
    MAX_PLAN_REVISIONS, MAX_PLAN_STEPS, PlanError, PlanRevision, PlanSnapshot, PlanStaleReason,
    PlanState, PlanStatus, PlanStep, PlanStepKind, PlanStepStatus, PlanValidationError,
    RetryPolicy,
};
pub use policy::{ExecutivePolicy, ExecutivePolicyError};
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
            })),
        })
    }

    #[must_use]
    pub fn policy(&self) -> ExecutivePolicy {
        self.policy
    }

    /// 这个回合能看见的执行层状态。
    ///
    /// **它不再分作用域。** 之前有一对 `snapshot_for_scope{s}`，存在的唯一理由是
    /// "按作用域挑出那一个 active_plan"——目标/计划那两份投影删掉之后，剩下的
    /// （待结算的预期、最近的决策、能力快照）本来就是全局的，按作用域取只会给出
    /// 一个会变的视图。作用域仍然管**写入归属**（`record_decision_for_scope`、
    /// 擦除），但不再管读取。
    #[must_use]
    pub fn snapshot(&self) -> ExecutiveSnapshot {
        let state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        let mut expectations = state.expectations.iter().cloned().collect::<Vec<_>>();
        expectations.truncate(MAX_SNAPSHOT_ITEMS);
        let mut decisions = state.decisions.recent();
        if decisions.len() > MAX_SNAPSHOT_ITEMS {
            decisions = decisions.split_off(decisions.len() - MAX_SNAPSHOT_ITEMS);
        }
        ExecutiveSnapshot {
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
    /// 数是不行的：那个投影按全局列表截断，不按作用域过滤，于是别的会话里的
    /// 待办会算到她头上。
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

    /// Register an expectation with an explicit owner for scoped erasure.
    pub fn register_expectation_for_scope(
        &self,
        scope: ExecutiveScope,
        expectation: Expectation,
    ) -> Result<bool, &'static str> {
        expectation.validate()?;
        let mut state = self.state.lock().unwrap_or_else(|lock| lock.into_inner());
        if state.expectations.len() >= expectation::MAX_EXPECTATIONS {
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
    /// [`crate::ExpectationError::from_resolved`]），而那条误差要的是预期本身的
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
    pub fn restore_snapshot(&self, snapshot: ExecutiveSnapshot) -> Result<(), &'static str> {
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
        state.expectation_scopes.clear();
        let expectation_ids = state
            .expectations
            .iter()
            .map(|expectation| expectation.id)
            .collect::<Vec<_>>();
        for expectation_id in expectation_ids {
            state
                .expectation_scopes
                .insert(expectation_id, ExecutiveScope::Global);
        }
        state.decisions = decisions;
        state.decision_scopes.clear();
        for decision in state.decisions.recent() {
            state
                .decision_scopes
                .insert(decision.id, ExecutiveScope::Global);
        }
        state.capability = snapshot.cognitive_capability;
        state.version = snapshot.version.max(1);
        Ok(())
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
        prune_scope_indexes(&mut state);
        if changed {
            bump(&mut state.version);
        }
        changed
    }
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
    /// （[`crate::ExpectationError::from_resolved`]），而那条误差要的是预期本身的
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
        let error = crate::ExpectationError::from_resolved(
            resolved,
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
}
