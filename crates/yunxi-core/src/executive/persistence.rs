//! Small persistence ports for Executive state.
//!
//! These traits intentionally stop at Core domain values. PostgreSQL, Redis,
//! migrations, and transaction policy belong to host infrastructure.
//!
//! [`ExecutiveScope`] 只回答"这份账记在谁名下"（预期与决策记录的作用域）。
//! 它**不是** [`crate::Goal`] / [`crate::OpenLoop`] / [`crate::Memory`] 的归属：
//! 那三者各有自己的 owner 类型（`GoalOwner` / `OpenLoopOwner` / `MemoryScope`），
//! 四者边界见 crate 文档的「四种"未来 / 过去"的东西，不要混」一节。

use super::{ExecutiveSnapshot, Expectation};
use crate::{ActionId, ConversationId, GoalId, PersonId};
use std::error::Error as StdError;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;

pub type ExecutiveStoreFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ExecutivePersistenceError>> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecutiveScope {
    Global,
    Person { person_id: PersonId },
    Conversation { conversation_id: ConversationId },
    Goal { goal_id: GoalId },
}

impl ExecutiveScope {
    /// The subject an event belongs to.
    ///
    /// Conversation scope wins when an event has one: a message in a group is
    /// about that group even though it also has a sender, and two people's
    /// expectations must not be satisfied by each other's traffic.
    #[must_use]
    pub fn for_event(event: &crate::WorldEvent) -> Self {
        match event.scope() {
            crate::EventScope::Conversation { conversation_id } => {
                Self::Conversation { conversation_id }
            }
            crate::EventScope::Person { person_id } => Self::Person { person_id },
            crate::EventScope::Goal { goal_id } => Self::Goal { goal_id },
            crate::EventScope::Global => Self::Global,
        }
    }

    /// Whether an event in `event_scope` can settle an expectation owned here.
    ///
    /// `Global` owns everything, which is what a host that never scopes an
    /// expectation already gets.
    ///
    /// **`Goal` 由同一个 goal 自己的事件了结。** 这里曾经写死 `false`，于是挂在
    /// goal 上的预期永远无法被任何事件兑现——它只能等到期或任务静默结束。
    /// 判据与另外两档同形：**同一个主体**才算数（一个 goal 的完成事件不该兑现
    /// 另一个 goal 的预期），而不是"goal 天生不可兑现"。
    #[must_use]
    pub fn admits(&self, event_scope: &Self) -> bool {
        match self {
            Self::Global => true,
            Self::Conversation { conversation_id } => matches!(
                event_scope,
                Self::Conversation {
                    conversation_id: candidate
                } if candidate == conversation_id
            ),
            Self::Person { person_id } => matches!(
                event_scope,
                Self::Person {
                    person_id: candidate
                } if candidate == person_id
            ),
            Self::Goal { goal_id } => matches!(
                event_scope,
                Self::Goal {
                    goal_id: candidate
                } if candidate == goal_id
            ),
        }
    }
}

#[derive(Debug, Error)]
pub enum ExecutivePersistenceError {
    #[error("executive persistence is unavailable")]
    Unavailable,
    #[error("executive persistence operation failed")]
    Storage {
        #[source]
        source: Arc<dyn StdError + Send + Sync>,
    },
    #[error("executive persistence request is invalid: {reason}")]
    InvalidRequest { reason: String },
    #[error("executive state version conflicts with the stored version")]
    Conflict,
    #[error("executive record was not found")]
    NotFound,
}

impl ExecutivePersistenceError {
    #[must_use]
    pub fn storage(source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Storage {
            source: Arc::new(source),
        }
    }
}

/// Composite state port for implementations that persist a complete bounded
/// snapshot. Hosts may instead implement the narrower Plan/Expectation ports.
pub trait ExecutiveStore: Send + Sync {
    fn load<'a>(
        &'a self,
        scope: &'a ExecutiveScope,
    ) -> ExecutiveStoreFuture<'a, Option<ExecutiveSnapshot>>;

    fn save<'a>(
        &'a self,
        scope: &'a ExecutiveScope,
        snapshot: &'a ExecutiveSnapshot,
    ) -> ExecutiveStoreFuture<'a, ()>;

    fn erase<'a>(&'a self, scope: &'a ExecutiveScope) -> ExecutiveStoreFuture<'a, usize>;
}

pub trait ExpectationStore: Send + Sync {
    fn create<'a>(&'a self, expectation: &'a Expectation) -> ExecutiveStoreFuture<'a, Expectation>;
    fn list_for_action(
        &self,
        action_id: ActionId,
        limit: usize,
    ) -> ExecutiveStoreFuture<'_, Vec<Expectation>>;
    fn update<'a>(&'a self, expectation: &'a Expectation) -> ExecutiveStoreFuture<'a, Expectation>;
    fn delete(&self, id: super::ExpectationId) -> ExecutiveStoreFuture<'_, bool>;
}

/// Optional narrower port for hosts that store decision records separately.
pub trait DecisionRecordPersistence: Send + Sync {
    fn append<'a>(&'a self, record: &'a super::DecisionRecord) -> ExecutiveStoreFuture<'a, ()>;
    fn recent(&self, limit: usize) -> ExecutiveStoreFuture<'_, Vec<super::DecisionRecord>>;
    fn purge(&self) -> ExecutiveStoreFuture<'_, usize>;
}
