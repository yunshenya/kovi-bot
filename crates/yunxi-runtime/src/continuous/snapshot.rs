// SPDX-License-Identifier: GPL-3.0-only
//! 跨重启状态持久化快照（`AgentSnapshot`）。
//!
//! 防止进程重启后情绪惯性、今日经历流、内心便签、空间水位、连续未回复停线、
//! 跨空间熟络度、特权授权账本与规则 4 漂移监测计数归零；同时强制校验 WP-C 代次围栏，
//! 拒绝把旧代次快照回放到更高代次实例上。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use yunxi_contracts::identity::{AgentId, GrantLedger, RelationshipStore, SpaceId};

use super::habit::{
    AuditSampler, HabitAuditStats, HabitPolicy, HabitTrustState, ProceduralMemoryCache,
    SelfDistillationBuffer,
};
use super::loop_engine::ContinuousAgent;
use super::scheduler::SpaceRuntimeState;
use super::self_state::GlobalSelfState;
use super::situation_card::MemoryBlurb;

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSnapshot {
    pub schema_version: u32,
    pub agent_id: AgentId,
    pub generation: u64,
    pub active_fence_generation: u64,
    pub saved_at_ms: i64,
    pub self_state: GlobalSelfState,
    pub relationships: RelationshipStore,
    pub spaces: BTreeMap<SpaceId, SpaceRuntimeState>,
    pub memories: BTreeMap<SpaceId, Vec<MemoryBlurb>>,
    pub grants: GrantLedger,
    #[serde(default)]
    pub procedural_cache: ProceduralMemoryCache,
    #[serde(default)]
    pub habit_trust: HabitTrustState,
    #[serde(default)]
    pub distillation: SelfDistillationBuffer,
    pub audit_stats: HabitAuditStats,
    pub audit_sampler: AuditSampler,
    pub halted: bool,
    pub halt_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotError {
    UnsupportedSchemaVersion {
        found: u32,
        expected: u32,
    },
    AgentIdMismatch {
        found: String,
        expected: String,
    },
    StaleSnapshotGeneration {
        snapshot_gen: u64,
        current_active: u64,
    },
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion { found, expected } => {
                write!(f, "不支持的快照 schema 版本 {found}（期望 {expected}）")
            }
            Self::AgentIdMismatch { found, expected } => {
                write!(f, "快照 agent_id={found} 与当前实例 {expected} 不一致")
            }
            Self::StaleSnapshotGeneration {
                snapshot_gen,
                current_active,
            } => write!(
                f,
                "拒绝加载旧代次快照（snapshot={snapshot_gen} < active_fence={current_active}）"
            ),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl<P: HabitPolicy> ContinuousAgent<P> {
    /// 导出可序列化的完整运行态快照，用于跨重启无损恢复。
    pub fn export_snapshot(&self, saved_at_ms: i64) -> AgentSnapshot {
        AgentSnapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            agent_id: self.agent_id.clone(),
            generation: self.generation,
            active_fence_generation: self.fence.active_generation,
            saved_at_ms,
            self_state: self.self_state.clone(),
            relationships: self.relationships.clone(),
            spaces: self.spaces.clone(),
            memories: self.memories.clone(),
            grants: self.grants.clone(),
            procedural_cache: self.procedural_cache.clone(),
            habit_trust: self.habit_trust.clone(),
            distillation: self.distillation.clone(),
            audit_stats: self.audit_stats.clone(),
            audit_sampler: self.audit_sampler.clone(),
            halted: self.halted,
            halt_reason: self.halt_reason.clone(),
        }
    }

    /// 从快照恢复运行态；严格校验 schema 版本、agent 身份与 WP-C 代次围栏。
    pub fn restore_snapshot(&mut self, snap: AgentSnapshot) -> Result<(), SnapshotError> {
        if snap.schema_version != SNAPSHOT_SCHEMA_VERSION {
            return Err(SnapshotError::UnsupportedSchemaVersion {
                found: snap.schema_version,
                expected: SNAPSHOT_SCHEMA_VERSION,
            });
        }
        if snap.agent_id != self.agent_id {
            return Err(SnapshotError::AgentIdMismatch {
                found: snap.agent_id.0,
                expected: self.agent_id.0.clone(),
            });
        }
        let current_active = self.fence.active_generation;
        if snap.generation < current_active {
            return Err(SnapshotError::StaleSnapshotGeneration {
                snapshot_gen: snap.generation,
                current_active,
            });
        }
        self.generation = snap.generation;
        while self.fence.active_generation < snap.active_fence_generation {
            self.fence.advance();
        }
        self.self_state = snap.self_state;
        self.relationships = snap.relationships;
        self.spaces = snap.spaces;
        self.memories = snap.memories;
        self.grants = snap.grants;
        self.procedural_cache = snap.procedural_cache;
        self.habit_trust = snap.habit_trust;
        self.distillation = snap.distillation;
        self.audit_stats = snap.audit_stats;
        self.audit_sampler = snap.audit_sampler;
        self.halted = snap.halted;
        self.halt_reason = snap.halt_reason;
        Ok(())
    }
}
