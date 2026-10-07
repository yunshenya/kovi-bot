//! Persistent, platform-neutral Mind v2 domain state.
//!
//! Mind state is deliberately separate from [`crate::WorkingState`]. It is
//! durable, retrieved as a bounded snapshot, and never owns external actions.
//!
//! # 门面契约：**外部只走这一层，子模块是内部实现**
//!
//! ```text
//! 外部（core 其它模块、宿主）
//!         │  只允许经下面这些入口
//!         ▼
//!     Mind 的公开面：MindSnapshot / MindServices / MindStoreError
//!                    + 本文件 `pub use` 出去的领域类型
//!         │
//!         ▼
//!   20 个内部文件（belief / preference / interest / agenda / …）
//! ```
//!
//! **这条契约不是靠自觉，是靠编译器**：所有子模块一律声明成私有 `mod`，只有
//! `pub use` 出去的名字对外可见。所以 `mind::belief::X` 这种写法**根本编译不过**，
//! 谁也不必在评审时盯着。
//!
//! 于是维护规则只有两条：
//!
//! 1. **不要**把 `mod x;` 改成 `pub mod x;`。要暴露什么，就在本文件加一条
//!    `pub use`——那样"对外面是什么"永远只有这一处答案。
//! 2. 内部继续按 20 个文件拆，**不要**为了"像个门面"把它们压成一个文件：
//!    门面是**访问边界**，不是文件数量。belief / interest / agenda 是真实存在的
//!    不同东西，各有自己的生命周期与持久化。
//!
//! （2026-09-18 用户口径：*"Mind 作为门面应该定义为概念边界，而不是代码目录边界"*。）

macro_rules! mind_id {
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

        impl std::str::FromStr for $name {
            type Err = uuid::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                uuid::Uuid::parse_str(value).map(Self::from_uuid)
            }
        }
    };
}

mod agenda;
pub(crate) mod belief;
pub(crate) mod common;
mod curiosity;
mod decision;
mod episode;
mod in_memory;
pub(crate) mod interest;
mod open_question;
mod ports;
mod preference;
mod reflection;
mod relevance;
mod self_evidence;
mod self_model;
mod snapshot;

#[cfg(test)]
mod tests;

pub use self::ports::{
    AgendaStore, BeliefStore, CuriosityStore, EpisodeStore, InterestStore, MindConsolidationStore,
    MindDataErasure, MindDataErasureError, MindDataErasureFuture, MindServices, MindStoreError,
    MindStoreFuture, OpenQuestionStore, PreferenceStore, SelfModelStore,
};
pub use crate::memory::consolidation::{
    AgendaOperation, AgendaUpdateProposal, Consolidation, ConsolidationConfig, ConsolidationError,
    ConsolidationPlan, ConsolidationResult, InterestOperation, InterestUpdateProposal, MindUpsert,
    OpenQuestionOperation, OpenQuestionUpdateProposal, PreferenceOperation,
    PreferenceUpdateProposal, storage_validation_config,
};
pub use crate::memory::promotion::{
    EpisodePromotion, EpisodePromotionContext, EpisodePromotionError, MAX_EPISODE_PROMOTIONS,
    SETTLED_EPISODE_RELEVANCE, episode_evidence, episodes_since, memory_scope_of, promote_episodes,
    promote_episodes_into, promoted_memory,
};
pub use agenda::{
    AgendaItem, AgendaItemId, AgendaItemKind, AgendaSource, AgendaStatus, AgendaSubject,
    InnerAgenda, InnerAgendaLimits,
};
pub use belief::{
    BELIEF_SOURCE_TIERS, Belief, BeliefEvidenceSummary, BeliefId, BeliefNature, BeliefOperation,
    BeliefSource, BeliefUpdateProposal, EvidenceKind, EvidencePolarity, EvidenceRef,
    evidence_tier_of_memory_source, reliability_of, seeded_beliefs, summarize_belief_evidence,
};
pub use common::{
    MindInfluenceMode, MindReasonTag, MindScope, MindSource, MindValidationError, SCHEMA_VERSION,
    contains_structural_account_id, normalized_key,
};
pub use curiosity::{CuriosityId, CuriosityItem, CuriosityStatus};
pub use decision::{MindDecisionProjection, MindDecisionReference};
pub use episode::{Episode, EpisodeId};
pub use in_memory::InMemoryMindStore;
pub use interest::InterestTuning;
pub use interest::{Interest, InterestId};
pub use open_question::{OpenQuestion, OpenQuestionId, OpenQuestionStatus};
pub use preference::{Preference, PreferenceId, PreferenceSource};
pub use reflection::{
    ReflectionDepth, ReflectionEvent, ReflectionInput, ReflectionMemory, ReflectionProposal,
    ReflectionQueue, ReflectionQueueConfig, ReflectionTrigger, ReflectionWorthiness,
};
pub use relevance::{MAX_LEXICAL_TERMS, explicitly_opposes, lexical_relevance, lexical_terms};
pub use self_evidence::{
    SelfBeliefObservation, SelfEvidenceError, SelfEvidenceTuning, calibration_statement,
    self_belief_observations,
};
pub use self_model::{SelfIdentity, SelfLimitation, SelfModel, SelfTrait, TraitName, ValueProfile};
pub use snapshot::{
    AgendaItemSnapshot, BeliefSnapshot, InterestSnapshot, MindSnapshot, MindSnapshotFuture,
    MindSnapshotLimits, MindSnapshotProvider, MindSnapshotRequest, MindSnapshotStoreProvider,
    OpenQuestionSnapshot, PreferenceSnapshot, SelfModelSnapshot, SnapshotProviderError,
};

#[cfg(test)]
mod reliability_tests;
