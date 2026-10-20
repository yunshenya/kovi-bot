//! Platform-neutral planning boundary.
//!
//! A planner turns a bounded snapshot of the Core world into a validated
//! high-level decision.  It does not execute actions and it does not know
//! which host will eventually deliver an intent.

// 情绪、关系与交互信号已搬进状态层（v2 的聚合 `cognitive_state`）。
// 这里保留转口，旧的 `crate::executive::plan::X` 路径与 lib.rs 导出照旧可用。
pub use crate::perception::intent::{
    InteractionCueValidationError, InteractionCues, InteractionStateEvolution,
    apply_interaction_cues, evolve_interaction_state,
};
pub use crate::state::affect::{
    AffectInfluence, AffectState, AffectTransition, AffectTuning, AffectTuningError, MINIMUM_DRIFT,
    PredictionMissTuning, UnsettledPressureTuning, drift_affect_state, drift_affect_state_with,
};
pub use crate::state::relation::{
    RelationConfidence, RelationConfidenceTuning, RelationNudge, RelationPull, RelationState,
    adjust_relation_tension, apply_relation_nudge, apply_relation_nudge_damped,
    drift_relation_state, relation_evidence_nudge,
};

use crate::action::intent::{CognitiveIntent, IntentValidationError};
use crate::executive::ExecutiveSnapshot;
use crate::executive::arbiter::ActionCapability;
use crate::executive::arbiter::ActionDescriptor;
use crate::identity::Owner;
use crate::identity::{
    ConversationId, ConversationKind, ConversationMember, GoalId, OpenLoopId, PersonId,
};
use crate::memory::Memory;
use crate::mind::{MindSnapshot, MindValidationError};
use crate::motivation::goal::{Goal, GoalDraft};
use crate::motivation::open_loop::{OpenLoop, OpenLoopDraft};
use crate::perception::event::WorldEvent;
use crate::state::working::ConversationSnapshot;
use crate::state::working_memory::PlannerWorkingMemory;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

pub const MAX_PLANNER_INTENTS: usize = 32;
/// Most expectations one plan may declare. Kept well under the tracker's own
/// pending cap so a single turn cannot fill it.
pub const MAX_PLAN_EXPECTATIONS: usize = 4;
pub const MAX_PLANNER_STATE_UPDATES: usize = 32;
pub const MAX_PLANNER_MEMORIES: usize = 128;
/// 一轮最多带几条念头进上下文（与 [`crate::MAX_THOUGHTS`] 同一个数）。
pub const MAX_PLANNER_THOUGHTS: usize = crate::thought::MAX_THOUGHTS;
pub const MAX_PLANNER_OPEN_LOOPS: usize = 128;
pub const MAX_PLANNER_GOALS: usize = 128;
pub const MAX_PLANNER_PARTICIPANTS: usize = 256;
pub const MAX_PLANNER_TOPIC_CHARS: usize = 512;
pub const MAX_PLANNER_TOPIC_BYTES: usize = 2 * 1_024;

/// 一条消息的**结构**信号（与语义 cues 分开：这一半只看形状）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StructuralMessageSignals {
    pub arousal_target: f32,
    pub social_energy_target: f32,
    pub curiosity_target: f32,
    pub question: bool,
    pub character_count: usize,
}

/// 从消息的结构折出它对情绪的影响面。
///
/// 只看消息自己的形状：长短、标点、私聊还是群聊、有没有要求她停。语义那一半
/// 归 [`apply_interaction_cues`]。两条路各自只写一次，不重复计入。
#[must_use]
pub fn structural_message_signals(
    message: &crate::MessageReceivedEvent,
) -> StructuralMessageSignals {
    const MAX_SIGNAL_CHARS: usize = 1_024;
    let mut character_count = 0usize;
    let mut question = false;
    let mut emphasis_count = 0usize;
    for character in message.content.as_text().chars().take(MAX_SIGNAL_CHARS + 1) {
        character_count = character_count.saturating_add(1);
        question |= matches!(character, '?' | '？');
        if matches!(character, '!' | '！') {
            emphasis_count = emphasis_count.saturating_add(1).min(3);
        }
    }
    character_count = character_count.min(MAX_SIGNAL_CHARS);

    let structural_arousal = if question { 0.18 } else { 0.0 } + emphasis_count as f32 * 0.12;
    let arousal_target = structural_arousal
        .clamp(-1.0, 1.0)
        .max(if message.stop_requested { 0.65 } else { -1.0 });
    let length_load = match character_count {
        0..=40 => 0.0,
        41..=160 => 0.06,
        161..=480 => 0.13,
        _ => 0.2,
    };
    let attachment_load = (message.content.attachments().len().min(4) as f32) * 0.05;
    let social_energy_target = (0.88 - length_load - attachment_load
        + if message.replies_to_agent { 0.04 } else { 0.0 }
        - if message.stop_requested { 0.12 } else { 0.0 })
    .clamp(0.25, 0.95);
    let curiosity_target = (0.5_f32
        + if message.explicit_request { 0.08 } else { 0.0 }
        + if question { 0.24 } else { 0.0 }
        + if message.content.attachments().is_empty() {
            0.0
        } else {
            0.05
        }
        - if message.stop_requested { 0.16 } else { 0.0 })
    .clamp(0.0, 1.0);
    StructuralMessageSignals {
        arousal_target,
        social_energy_target,
        curiosity_target,
        question,
        character_count,
    }
}

/// Half-lives of the five relation dimensions, in seconds.
///
/// These are the single source of truth for decay: [`drift_relation_state`]
/// uses them for reads, and a persistence adapter that materialises drift
/// inside its own UPDATE must bind these same values rather than restating
/// them. A second copy of the numbers is how the two paths would silently
/// disagree.
pub mod relation_half_lives {
    const DAY_SECONDS: f64 = 24.0 * 60.0 * 60.0;

    /// 180 days.
    pub const FAMILIARITY_SECONDS: f64 = 180.0 * DAY_SECONDS;
    /// 365 days.
    pub const AFFINITY_SECONDS: f64 = 365.0 * DAY_SECONDS;
    /// 730 days.
    pub const TRUST_SECONDS: f64 = 730.0 * DAY_SECONDS;
    /// 30 days.
    pub const COMFORT_SECONDS: f64 = 30.0 * DAY_SECONDS;
    /// 3 days.
    pub const TENSION_SECONDS: f64 = 3.0 * DAY_SECONDS;
}

/// 指数保持率：经过 `elapsed` 之后还剩多少比例，半衰期为 `half_life_seconds`。
///
/// **这是全 crate 唯一的衰减公式。** 情绪漂移、关系漂移、未结之事的激活、
/// 预测误差的余压都走它——各写一份的结果是"同一个半衰期"在四条路上有四个
/// 略微不同的解释，而那种偏差看不出来、只会在几个月后表现为手感不一致。
#[must_use]
pub fn exponential_retention(elapsed: Duration, half_life_seconds: f64) -> f64 {
    if !half_life_seconds.is_finite() || half_life_seconds <= 0.0 {
        return 0.0;
    }
    (-std::f64::consts::LN_2 * elapsed.as_secs_f64() / half_life_seconds).exp()
}

/// The bounded working-state view exposed to a model.  Keeping the complete
/// mutable [`WorkingState`](crate::WorkingState) out of this type prevents a
/// planner from retaining a lock or mutating runtime state after a call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannerStateSnapshot {
    pub global_version: u64,
    pub conversation: Option<ConversationSnapshot>,
}

impl PlannerStateSnapshot {
    #[must_use]
    pub const fn new(global_version: u64, conversation: Option<ConversationSnapshot>) -> Self {
        Self {
            global_version,
            conversation,
        }
    }

    #[must_use]
    pub const fn empty() -> Self {
        Self {
            global_version: 0,
            conversation: None,
        }
    }

    #[must_use]
    pub fn conversation_id(&self) -> Option<ConversationId> {
        self.conversation
            .as_ref()
            .map(ConversationSnapshot::conversation_id)
    }
}

impl Default for PlannerStateSnapshot {
    fn default() -> Self {
        Self::empty()
    }
}

/// Outcome of reading one persisted per-person row for this turn.
///
/// A planner must be able to tell "this person has no row yet" from "nobody
/// could read the row". The two look identical on the value itself, but they
/// call for opposite write decisions: creating a row for a new person is
/// normal, while writing back a default for a person whose row merely failed
/// to load would erase it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonStateRead {
    /// Storage answered. The accompanying value may still be absent (a person
    /// with no row yet), and a write derived from it is safe.
    #[default]
    Ok,
    /// Storage failed. Core must not persist anything derived from this
    /// snapshot — least of all a fresh default over a real row.
    Unavailable,
}

impl PersonStateRead {
    /// Whether a state update derived from this snapshot may be persisted.
    #[must_use]
    pub const fn is_writable(self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// All context needed for one planning turn.  The event is included in full,
/// while durable context is bounded by the stores and the caller's retrieval
/// policy before it reaches a model backend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannerInput {
    pub event: WorldEvent,
    pub state: PlannerStateSnapshot,
    /// 她此刻想到的事（[`crate::thought`]）。**它们是认知状态，不是待发的消息。**
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thoughts: Vec<crate::thought::Thought>,
    pub memories: Vec<Memory>,
    pub open_loops: Vec<OpenLoop>,
    #[serde(default)]
    pub goals: Vec<Goal>,
    /// Membership is a Core identity projection, never a platform-specific
    /// nickname or external user id. It lets group-capable model backends
    /// reason about roles and stable speakers without coupling to QQ.
    #[serde(default)]
    pub participants: Vec<ConversationMember>,
    /// 这个人的**常驻档案**：他自己说过的、必须一直遵守的稳定事实（怎么称呼、
    /// 边界、忌讳、长期要求）。见 [`crate::memory::MemoryQuery::profile`]。
    ///
    /// 它和 [`Self::memories`] 不是一回事：`memories` 是**按这一轮的话搜出来的**
    /// 背景（候选不足时用最近的记忆补满），档案是**每轮都在场**的状态。稳定事实与当前
    /// 这句话没有理由相似，所以放进检索就注定靠运气——"他让我叫他小明"与三天后的"在吗"
    /// 没有任何字面或语义重叠，它只能靠"还很新"暂时留在最近窗口里，窗口一过就没了。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub person_profile: Vec<Memory>,
    pub relation: Option<RelationState>,
    /// Whether `relation` was actually readable this turn. V1 payloads default
    /// to `Ok`, which preserves their original write behavior.
    #[serde(default)]
    pub relation_read: PersonStateRead,
    pub affect: AffectState,
    /// Whether `affect` was actually readable this turn, with the same
    /// fail-closed rule as `relation_read`.
    #[serde(default)]
    pub affect_read: PersonStateRead,
    pub capabilities: Vec<ActionDescriptor>,
    /// Bounded, replayable Mind v2 context. Older payloads and V1 hosts
    /// deserialize to an empty snapshot and preserve their original behavior.
    #[serde(default)]
    pub mind: MindSnapshot,
    /// Bounded Executive context. This is additive so V1/V2 hosts can keep
    /// deserializing old planner inputs without manufacturing executive data.
    #[serde(default)]
    pub executive: ExecutiveSnapshot,
    /// What this task has already tried, keyed by the runtime to the trace
    /// root. Empty for the first round of a task and for every host that never
    /// runs the driver's follow-up rounds.
    #[serde(default, skip_serializing_if = "PlannerWorkingMemory::is_empty")]
    pub working_memory: PlannerWorkingMemory,
    /// The largest effect any action may have this round.
    ///
    /// Core derives it from what this task has already taken in and how its
    /// last step went. The host reads it to decide what to offer, so the offered
    /// tool set and the enforced tool set are the same judgment instead of two
    /// near-copies that can drift apart.
    #[serde(default)]
    pub effect_ceiling: crate::EffectScope,
    /// What this conversation was waiting for, and how it turned out.
    ///
    /// Distinct from [`Self::working_memory`] because it is not this task's
    /// history: an expectation that outlives the task it came from — "I sent it
    /// and waited for a reply" — reports back here, so the next turn in that
    /// conversation learns whether the thing she was waiting for ever arrived.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expectation_notes: Vec<crate::WorkingObservation>,
    /// Core 对这一轮表达的候选：说、等或沉默，以及真要表达时的约束。
    ///
    /// 模型以计划接受候选或请求改判，Core 再执行最终硬约束。缺席表示这一轮没有
    /// 经过表达判定（例如记录性事件或旧宿主事件），不再表示"模型不会被调用"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression_proposal: Option<crate::ExpressionProposal>,
    /// Core 对这一轮经历的编码判定（记忆的"要不要记"与"记多重"）。
    ///
    /// `None` 表示这次经历**不值得进入长期记忆**——不是"模型可以自己决定"，
    /// 而是 Core 已经算过并否决了。见 [`crate::EncodingStrength`]。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<crate::EncodingStrength>,
    /// 这一轮被当前这句话重新激活的未结之事，按激活度降序、有界。
    ///
    /// 它和 [`Self::open_loops`] 不是一回事：后者是"她名下所有还没闭合的事"，
    /// 前者是"其中此刻真正在拽她的那几件"。列出全部会让每一次判定都被
    /// 无关的待办稀释。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activated_open_loops: Vec<crate::OpenLoopActivation>,
    /// 她对自己判断力的把握（**算出来的**，见 [`crate::calibration`]）。
    ///
    /// 与 [`Self::prediction_errors`] 配成一对：那些是"这一轮她发现现实和预期
    /// 不一样"，这一条是"**她总体上还准不准**"。它只由持续、跨领域的失败推动，
    /// 所以一个工具坏掉时它是 `None`——**不动**。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_assessment: Option<crate::SelfAssessment>,
    /// 分域的可靠性读数，最不可靠的在前、有界。
    ///
    /// 这是校准回路"影响未来的预测与选择"的那一头：规划看得见"她在哪个工具、
    /// 哪片领域上最近不准"，于是可以换个工具、换个说法，或者干脆说实话
    /// （"这个我不太确定"）。在这之前这些数字只活在日志里。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_reliability: Vec<crate::ConfidenceRecord>,
    /// 宿主那一侧（世界模型）的置信度读数。
    ///
    /// 与 [`Self::tool_reliability`] 并列而不是合并：**两套状态各自留着**，
    /// 一个是"她叫的工具准不准"，一个是"她对世界的判断准不准"。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub world_confidence: Vec<crate::WorldConfidence>,
    /// 她原本以为会发生、而现实给出了别的答案的那些事。
    ///
    /// 与 [`Self::expectation_notes`] 的区别是性质：notes 说"结果是什么"，
    /// 这里说"差了多少、往哪个方向"。模型需要后者才能理解她为什么情绪不对。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prediction_errors: Vec<crate::PredictionError>,
    /// Own-reply promises still open for this person/conversation.
    ///
    /// They are living commitments she made (`kind=promise`, `source=own_reply`),
    /// not retrieval hits. Empty on old payloads and hosts that never extract them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub own_promises: Vec<crate::OwnPromiseBrief>,
    /// Unfinished topics still open for this person/conversation.
    ///
    /// Living `kind=open_thread` items, not retrieval hits. Empty on old
    /// payloads and hosts that never extract them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_threads: Vec<crate::OpenThreadBrief>,
    /// Salient feelings toward this person or this group's atmosphere.
    ///
    /// Data only. They never quiet speak; the host already applied the bounded
    /// multiplier. Empty on old payloads and hosts that never extract them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feelings: Vec<crate::FeelingBrief>,
    /// Dated shared experiences still worth recalling with this person / group.
    ///
    /// Living `kind=episode` items, not Mind episodes or LTM retrieval hits.
    /// Empty on old payloads and hosts that never consolidate them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub episodes: Vec<crate::EpisodeBrief>,
}

impl PlannerInput {
    #[must_use]
    pub fn new(event: WorldEvent, state: PlannerStateSnapshot) -> Self {
        Self {
            event,
            state,
            thoughts: Vec::new(),
            memories: Vec::new(),
            person_profile: Vec::new(),
            open_loops: Vec::new(),
            goals: Vec::new(),
            participants: Vec::new(),
            relation: None,
            relation_read: PersonStateRead::Ok,
            affect: AffectState::default(),
            affect_read: PersonStateRead::Ok,
            capabilities: Vec::new(),
            mind: MindSnapshot::empty(),
            executive: ExecutiveSnapshot::default(),
            working_memory: PlannerWorkingMemory::new(),
            expectation_notes: Vec::new(),
            expression_proposal: None,
            encoding: None,
            activated_open_loops: Vec::new(),
            self_assessment: None,
            tool_reliability: Vec::new(),
            world_confidence: Vec::new(),
            prediction_errors: Vec::new(),
            effect_ceiling: crate::EffectScope::default(),
            own_promises: Vec::new(),
            open_threads: Vec::new(),
            feelings: Vec::new(),
            episodes: Vec::new(),
        }
    }

    /// Attaches open own-reply promises for this turn (see [`Self::own_promises`]).
    #[must_use]
    pub fn with_own_promises(mut self, own_promises: Vec<crate::OwnPromiseBrief>) -> Self {
        self.own_promises = own_promises;
        self
    }

    /// Attaches unfinished topics for this turn (see [`Self::open_threads`]).
    #[must_use]
    pub fn with_open_threads(mut self, open_threads: Vec<crate::OpenThreadBrief>) -> Self {
        self.open_threads = open_threads;
        self
    }

    /// Attaches salient feelings for this turn (see [`Self::feelings`]).
    #[must_use]
    pub fn with_feelings(mut self, feelings: Vec<crate::FeelingBrief>) -> Self {
        self.feelings = feelings;
        self
    }

    /// Attaches dated shared experiences for this turn (see [`Self::episodes`]).
    #[must_use]
    pub fn with_episodes(mut self, episodes: Vec<crate::EpisodeBrief>) -> Self {
        self.episodes = episodes;
        self
    }

    /// Attaches Core's expression proposal for one bounded model review.
    #[must_use]
    pub fn with_expression_proposal(
        mut self,
        expression_proposal: crate::ExpressionProposal,
    ) -> Self {
        self.expression_proposal = Some(expression_proposal);
        self
    }

    /// Attaches Core's memory-encoding verdict (see [`Self::encoding`]).
    #[must_use]
    pub const fn with_encoding(mut self, encoding: crate::EncodingStrength) -> Self {
        self.encoding = if encoding.admits() {
            Some(encoding)
        } else {
            None
        };
        self
    }

    /// Attaches the open loops this turn's message actually re-activated.
    #[must_use]
    pub fn with_activated_open_loops(mut self, activated: Vec<crate::OpenLoopActivation>) -> Self {
        self.activated_open_loops = activated;
        self
    }

    /// Attaches the prediction errors still weighing on this subject.
    #[must_use]
    pub fn with_prediction_errors(mut self, errors: Vec<crate::PredictionError>) -> Self {
        self.prediction_errors = errors;
        self
    }

    /// Attaches how well she currently trusts her own judgement.
    ///
    /// `SelfAssessment::steady()` 明确表示"没有跨领域失败"或"样本不够"，
    /// 与"没接这条线"是两回事——前者会如实告诉模型她还没把握，后者什么都不说。
    #[must_use]
    pub const fn with_self_assessment(mut self, assessment: crate::SelfAssessment) -> Self {
        self.self_assessment = Some(assessment);
        self
    }

    /// Attaches the per-scope reliability readings she has earned so far.
    #[must_use]
    pub fn with_tool_reliability(mut self, records: Vec<crate::ConfidenceRecord>) -> Self {
        self.tool_reliability = records;
        self
    }

    /// Attaches the host's world-model confidence readings.
    #[must_use]
    pub fn with_world_confidence(mut self, readings: Vec<crate::WorldConfidence>) -> Self {
        self.world_confidence = readings;
        self
    }

    /// Attaches this person's standing profile (see [`Self::person_profile`]).
    #[must_use]
    pub fn with_person_profile(mut self, person_profile: Vec<Memory>) -> Self {
        self.person_profile = person_profile;
        self
    }

    /// Attaches what this task has already tried.
    #[must_use]
    pub fn with_working_memory(mut self, working_memory: PlannerWorkingMemory) -> Self {
        self.working_memory = working_memory;
        self
    }

    /// Attaches the round's effect ceiling.
    #[must_use]
    pub const fn with_effect_ceiling(mut self, effect_ceiling: crate::EffectScope) -> Self {
        self.effect_ceiling = effect_ceiling;
        self
    }

    /// Attaches what this conversation was waiting for.
    #[must_use]
    pub fn with_expectation_notes(
        mut self,
        expectation_notes: Vec<crate::WorkingObservation>,
    ) -> Self {
        self.expectation_notes = expectation_notes;
        self
    }

    /// Record that this turn's relation read failed. `relation` should then be
    /// `None`, and Core will decline to persist a relation for the turn.
    #[must_use]
    pub const fn with_relation_unavailable(mut self, unavailable: bool) -> Self {
        self.relation_read = if unavailable {
            PersonStateRead::Unavailable
        } else {
            PersonStateRead::Ok
        };
        self
    }

    /// Record that this turn's affect read failed, with the same consequence.
    #[must_use]
    pub const fn with_affect_unavailable(mut self, unavailable: bool) -> Self {
        self.affect_read = if unavailable {
            PersonStateRead::Unavailable
        } else {
            PersonStateRead::Ok
        };
        self
    }

    /// 装上她此刻的念头（有界，超出的截断）。
    #[must_use]
    pub fn with_thoughts(mut self, thoughts: Vec<crate::thought::Thought>) -> Self {
        self.thoughts = thoughts;
        self
    }

    #[must_use]
    pub fn with_memories(mut self, memories: Vec<Memory>) -> Self {
        self.memories = memories;
        self
    }

    #[must_use]
    pub fn with_open_loops(mut self, open_loops: Vec<OpenLoop>) -> Self {
        self.open_loops = open_loops;
        self
    }

    #[must_use]
    pub fn with_goals(mut self, goals: Vec<Goal>) -> Self {
        self.goals = goals;
        self
    }

    #[must_use]
    pub fn with_participants(mut self, participants: Vec<ConversationMember>) -> Self {
        self.participants = participants;
        self
    }

    #[must_use]
    pub fn with_relation(mut self, relation: Option<RelationState>) -> Self {
        self.relation = relation;
        self
    }

    #[must_use]
    pub fn with_affect(mut self, affect: AffectState) -> Self {
        self.affect = affect;
        self
    }

    #[must_use]
    pub fn with_capabilities(mut self, capabilities: Vec<ActionDescriptor>) -> Self {
        self.capabilities = capabilities;
        self
    }

    #[must_use]
    pub fn with_mind(mut self, mind: MindSnapshot) -> Self {
        self.mind = mind;
        self
    }

    #[must_use]
    pub fn with_executive(mut self, executive: ExecutiveSnapshot) -> Self {
        self.executive = executive;
        self
    }

    pub fn validate(&self, max_trace_depth: u8) -> Result<(), PlannerInputValidationError> {
        self.event
            .validate(max_trace_depth)
            .map_err(PlannerInputValidationError::InvalidEvent)?;
        if self.memories.len() > MAX_PLANNER_MEMORIES {
            return Err(PlannerInputValidationError::TooManyMemories {
                length: self.memories.len(),
                maximum: MAX_PLANNER_MEMORIES,
            });
        }
        if self.thoughts.len() > MAX_PLANNER_THOUGHTS {
            return Err(PlannerInputValidationError::TooManyThoughts {
                length: self.thoughts.len(),
                maximum: MAX_PLANNER_THOUGHTS,
            });
        }
        if self.open_loops.len() > MAX_PLANNER_OPEN_LOOPS {
            return Err(PlannerInputValidationError::TooManyOpenLoops {
                length: self.open_loops.len(),
                maximum: MAX_PLANNER_OPEN_LOOPS,
            });
        }
        if self.goals.len() > MAX_PLANNER_GOALS {
            return Err(PlannerInputValidationError::TooManyGoals {
                length: self.goals.len(),
                maximum: MAX_PLANNER_GOALS,
            });
        }
        if self.participants.len() > MAX_PLANNER_PARTICIPANTS {
            return Err(PlannerInputValidationError::TooManyParticipants {
                length: self.participants.len(),
                maximum: MAX_PLANNER_PARTICIPANTS,
            });
        }
        if self.own_promises.len() > crate::MAX_PLANNER_OWN_PROMISES {
            return Err(PlannerInputValidationError::TooManyOwnPromises {
                length: self.own_promises.len(),
                maximum: crate::MAX_PLANNER_OWN_PROMISES,
            });
        }
        if self.open_threads.len() > crate::MAX_PLANNER_OPEN_THREADS {
            return Err(PlannerInputValidationError::TooManyOpenThreads {
                length: self.open_threads.len(),
                maximum: crate::MAX_PLANNER_OPEN_THREADS,
            });
        }
        if self.feelings.len() > crate::MAX_PLANNER_FEELINGS {
            return Err(PlannerInputValidationError::TooManyFeelings {
                length: self.feelings.len(),
                maximum: crate::MAX_PLANNER_FEELINGS,
            });
        }
        if self.episodes.len() > crate::MAX_PLANNER_EPISODES {
            return Err(PlannerInputValidationError::TooManyEpisodes {
                length: self.episodes.len(),
                maximum: crate::MAX_PLANNER_EPISODES,
            });
        }
        if let Some(conversation_id) = self.state.conversation_id()
            && self
                .participants
                .iter()
                .any(|member| member.conversation_id() != conversation_id)
        {
            return Err(PlannerInputValidationError::ParticipantOutsideConversation);
        }
        self.affect.validate()?;
        if let Some(relation) = self.relation {
            relation.validate()?;
        }
        self.mind.validate()?;
        self.executive
            .validate()
            .map_err(|reason| PlannerInputValidationError::InvalidExecutive(reason.to_owned()))?;
        Ok(())
    }

    #[must_use]
    pub fn supports(&self, capability: ActionCapability) -> bool {
        let scope = self
            .state
            .conversation_id()
            .map(crate::ActionScope::Conversation)
            .unwrap_or(crate::ActionScope::Global);
        self.capabilities
            .iter()
            .any(|descriptor| descriptor.capability == capability && descriptor.allows(scope))
    }

    /// Whether the host declared this **tool**.
    ///
    /// Tools are asked about by name, not by a capability: every tool rides on
    /// [`ActionCapability::Act`] and the name is what distinguishes them
    /// (see [`crate::EnvironmentCapabilities::declares_tool`]). Callers that
    /// want "can this host place calls?" ask for `call.start`, not for some
    /// per-tool capability variant.
    #[must_use]
    pub fn declares_tool(&self, tool_name: &str) -> bool {
        self.capabilities
            .iter()
            .any(|descriptor| descriptor.tool.as_deref() == Some(tool_name))
    }
}

/// The planner's disposition is intentionally less specific than an action.
/// A host only sees an action after an intent has passed the arbiter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DecisionDisposition {
    Reply,
    #[default]
    Silent,
    Defer,
    ReactOnly,
    AskQuestion,
    ChangeTopic,
    ResumeAgenda,
    SpecialAction,
}

/// 一条群消息是不是**没有指向她**的（旁听）。
///
/// 判据只用事件自带的字段：群聊 ∧ 没点名 ∧ 没引用她 ∧ 不是接续 ∧ 没明确要求。
/// 放在 Core：它是会话语义（"这句话是不是对她说的"），不是平台事实。
#[must_use]
pub fn is_ambient_group_message(message: &crate::MessageReceivedEvent) -> bool {
    message.conversation_kind == ConversationKind::Group
        && !message.addressed_to_agent
        && !message.replies_to_agent
        && !message.continuation_to_agent
        && !message.explicit_request
}

impl WorldEvent {
    /// 这一轮**该不该给她一句话**的平台无关基线。
    ///
    /// 为什么归 Core：它是一张把"事件 + 它的标志位"映到 `DecisionDisposition` 的表，判据全部
    /// 来自 Core 自己的字段。以前这张表整个写在 QQ 宿主里（而 `attention.rs` 与
    /// `mind/decision.rs` 各写了一遍同样的析取），于是第二条宿主必须重写一遍——漏掉旁听那一条，
    /// 她会对每一条群消息都回话；漏掉"点了名要回"，她想了一轮却一句话不说（静默失败）。
    ///
    /// **平台自己的闸门仍然归宿主**：命令前缀（`#`）、只观察不回复的副本、静默时段这类事，
    /// 由宿主在提交事件或做计划时收窄——它们不是"谁值得回一句"的领域判据。
    ///
    /// 这里**故意不留 `_` 兜底**：新增一个事件种类时编译器会拦住，逼人当场判一遍
    /// （台账 §1.2.1 的两半机制）。
    #[must_use]
    pub fn baseline_disposition(&self) -> DecisionDisposition {
        match self.kind() {
            crate::WorldEventKind::MessageReceived(message) => {
                if !message.visible_reply_allowed || message.stop_requested {
                    // 宿主说了别回，或者她已经被要求停下：观察即可。
                    DecisionDisposition::Silent
                } else if is_ambient_group_message(message) {
                    DecisionDisposition::Silent
                } else {
                    DecisionDisposition::Reply
                }
            }
            crate::WorldEventKind::ProspectiveMemoryDue(_)
            | crate::WorldEventKind::AutonomousConversationTick(_)
            | crate::WorldEventKind::ToolCompleted(_)
            | crate::WorldEventKind::ToolFailed(_) => DecisionDisposition::Reply,
            // 宿主声明的种类：**档位由宿主声明**（`HostDeclaredEvent.attention`）。"必办"才值得
            // 她说一句话；被声明为观察/关注的只记下来。这个种类有没有话术是宿主的事，
            // 宿主可以再收窄（它没有话术时不发）。
            crate::WorldEventKind::HostDeclared(host) => {
                if host.attention() == crate::AttentionDisposition::MustHandle {
                    DecisionDisposition::Reply
                } else {
                    DecisionDisposition::Silent
                }
            }
            // 以下都是**记录性**事件：她自己动作的回执、别人的动静、宿主生命周期、心跳。
            // 逐条写出来（不留兜底），新增种类时编译器会在这里拦住。
            crate::WorldEventKind::MessageSent(_)
            | crate::WorldEventKind::MessageCollisionDetected(_)
            | crate::WorldEventKind::InteractionCuesObserved(_)
            | crate::WorldEventKind::MessageInterpreted(_)
            | crate::WorldEventKind::ReminderDue(_)
            | crate::WorldEventKind::GoalUpdated(_)
            | crate::WorldEventKind::GoalCompleted(_)
            | crate::WorldEventKind::ActionSucceeded(_)
            | crate::WorldEventKind::ActionFailed(_)
            | crate::WorldEventKind::ActionRejected(_)
            | crate::WorldEventKind::IdleTick
            | crate::WorldEventKind::MaintenanceTick
            | crate::WorldEventKind::HostStarted
            | crate::WorldEventKind::HostStopping => DecisionDisposition::Silent,
        }
    }
}

/// Model-selected lifecycle for an autonomous conversation turn.
///
/// Disposition describes the visible turn; this directive tells the host
/// whether the session should wake again without a new inbound message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationTurnDirective {
    Continue,
    Wait,
    End,
}

impl DecisionDisposition {
    /// Compatibility spelling for callers that use "respond" in their
    /// product language while the wire representation remains `reply`.
    #[allow(non_upper_case_globals)]
    pub const Respond: Self = Self::Reply;
    #[allow(non_upper_case_globals)]
    pub const Ignore: Self = Self::Silent;
}

/// A bounded, declarative update requested alongside a decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum StateUpdateProposal {
    Affect(AffectState),
    Relation(RelationState),
    /// Semantic evidence from this message's existing understanding pass.
    /// Core computes the affect change; hosts must not pre-evolve a snapshot.
    InteractionCues {
        person_id: PersonId,
        cues: InteractionCues,
    },
    SetTopic {
        conversation_id: ConversationId,
        topic: String,
    },
    ConversationDirective {
        conversation_id: ConversationId,
        directive: ConversationTurnDirective,
    },
    ResolveOpenLoop {
        open_loop_id: OpenLoopId,
    },
    DeferOpenLoop {
        open_loop_id: OpenLoopId,
        due_at: Option<DateTime<Utc>>,
    },
    /// 新建一条未结之事。
    ///
    /// 未结之事是 **Core 自己的状态**，所以它走这条通道——它不是一个动作，
    /// 宿主也不是它的主人（台账 §1、§2.3）。这曾经是 `ProposedAction` 上的四个
    /// 变体之一，于是同一批语义有两条通道：一条给宿主执行，一条给 Core 记账。
    ///
    /// **生产侧现状**：唯一的生产者是 CLI 宿主的 `/todo` 命令
    /// （`apps/yunxi-cli/src/lib.rs`）；QQ 宿主的模型计划不构造它。
    CreateOpenLoop {
        draft: OpenLoopDraft,
    },
    /// 起一个目标。
    ///
    /// 通道是完整的（`StateReducer` 会落 `GoalStore`，并按 `goal:<id>` 派生出那条
    /// 跟踪用的未结之事）。QQ 宿主的 planner 现在通过原生 `goal.start` 工具生产它；
    /// CLI 宿主的 `/todo` 仍然只生产 `CreateOpenLoop`。凡是有计划真的带上它，落库
    /// 链路是通的——`runtime::tests::a_plan_that_starts_a_goal_*` 钉住了这一面。
    ///
    /// 接生产者时注意两件事：① `draft.owner()` 必须落在**这一轮自己的作用域**上，
    /// 否则 `StateWriteScope` 整批拒绝；② 目标是长期方向，不该由普通事件反复生成。
    StartGoal {
        draft: GoalDraft,
    },
    /// 取消一个目标。
    ///
    /// 与 [`Self::StartGoal`] 同一状态：QQ 宿主的 planner 通过原生 `goal.cancel` 工具
    /// 生产它，但只接受当前事件作用域中已水合、且尚未终结的目标 id。
    CancelGoal {
        goal_id: GoalId,
        owner: Owner,
    },
}

impl StateUpdateProposal {
    pub fn validate(&self) -> Result<(), PlannerOutputValidationError> {
        match self {
            Self::Affect(affect) => affect
                .validate()
                .map_err(PlannerOutputValidationError::InvalidAffect),
            Self::Relation(relation) => relation
                .validate()
                .map_err(PlannerOutputValidationError::InvalidRelation),
            Self::InteractionCues { cues, .. } => cues
                .validate()
                .map_err(PlannerOutputValidationError::InvalidInteractionCues),
            Self::SetTopic { topic, .. } => validate_topic(topic),
            Self::ConversationDirective { .. } => Ok(()),
            Self::ResolveOpenLoop { .. } | Self::DeferOpenLoop { .. } => Ok(()),
            Self::CreateOpenLoop { draft } => draft
                .validate()
                .map_err(|error| PlannerOutputValidationError::InvalidOpenLoop(error.to_string())),
            Self::StartGoal { draft } => draft
                .validate()
                .map_err(|error| PlannerOutputValidationError::InvalidGoal(error.to_string())),
            Self::CancelGoal { .. } => Ok(()),
        }
    }
}

/// High-level planner output.  It contains no adapter call and no side
/// effect; conversion to [`ProposedAction`](crate::ProposedAction) is a later
/// boundary that remains under arbiter policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionPlan {
    pub disposition: DecisionDisposition,
    pub intents: Vec<CognitiveIntent>,
    pub state_updates: Vec<StateUpdateProposal>,
    /// What this turn expects to happen next.
    ///
    /// A plan already implies its tool expectations structurally, and Core
    /// derives those itself. This field exists for the expectations a plan
    /// cannot imply: what should follow *after* the turn is over — a reply to
    /// the message it just sent, a reminder being honoured, a reaction from
    /// someone. Nothing else in Core can report those, because "the thing I
    /// waited for never arrived" produces no event to observe.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expectations: Vec<PlanExpectation>,
    /// What this task is *for*.
    ///
    /// [`Self::expectations`] says what should happen next; this says why any
    /// of it is happening. Without it a multi-step task is only a sequence of
    /// calls with no way to tell "I am done" from "I used up my rounds" — the
    /// loop can stop but cannot finish. It is set when the task is formed and
    /// carried into every later round, so the task's purpose cannot silently
    /// drift from one step to the next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<PlanGoal>,
}

/// A bounded statement of what a task is trying to accomplish.
///
/// Natural language, because that is what an intent actually is — Core cannot
/// check "answer the question about tomorrow's weather" against an event, and
/// pretending otherwise would push the model into emitting a structured form it
/// would then reason about less well. What Core *can* do with it is keep it
/// stable, show it to every round, and notice when the same step keeps failing
/// against it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanGoal {
    summary: String,
}

/// Longest goal statement accepted.
pub const MAX_PLAN_GOAL_CHARS: usize = 512;
/// Byte ceiling for a goal statement.
pub const MAX_PLAN_GOAL_BYTES: usize = 2 * 1_024;

impl PlanGoal {
    pub fn new(summary: impl Into<String>) -> Result<Self, PlannerOutputValidationError> {
        let summary = summary.into();
        validate_goal(&summary)?;
        Ok(Self {
            summary: bounded_goal(&summary),
        })
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

impl std::fmt::Display for PlanGoal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.summary)
    }
}

fn validate_goal(goal: &str) -> Result<(), PlannerOutputValidationError> {
    if goal.trim().is_empty() {
        return Err(PlannerOutputValidationError::InvalidGoal(
            "goal must not be empty".to_owned(),
        ));
    }
    if goal.as_bytes().contains(&0) {
        return Err(PlannerOutputValidationError::InvalidGoal(
            "goal must not contain NUL".to_owned(),
        ));
    }
    if goal.len() > MAX_PLAN_GOAL_BYTES {
        return Err(PlannerOutputValidationError::InvalidGoal(format!(
            "goal is {} bytes, above the {MAX_PLAN_GOAL_BYTES} byte limit",
            goal.len()
        )));
    }
    Ok(())
}

fn bounded_goal(goal: &str) -> String {
    let mut bounded = String::with_capacity(goal.len().min(MAX_PLAN_GOAL_BYTES));
    for character in goal.chars().take(MAX_PLAN_GOAL_CHARS) {
        if bounded.len() + character.len_utf8() > MAX_PLAN_GOAL_BYTES {
            break;
        }
        bounded.push(character);
    }
    bounded.trim().to_owned()
}

/// One thing a plan expects to happen after this turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum PlanExpectation {
    /// An event of this kind should occur within `within_secs`.
    ///
    /// The window is required: an expectation with no deadline would hold quota
    /// until its task ended, and a task that ends without the event teaches
    /// nothing about whether waiting was reasonable.
    ExpectEvent {
        event_type: crate::EventType,
        within_secs: u32,
    },
    /// 宿主声明的**某一种**事件应在 `within_secs` 内发生。
    ///
    /// 光说"等一个宿主事件"太粗：`EventType::HostDeclared` 把"构建失败"与
    /// "传感器触发"归在同一类里，于是"我在等构建结果"会被任意一条宿主事件兑现。
    /// 所以这个变体带上种类名——它是宿主声明的那个键。
    ExpectHostEvent { kind: String, within_secs: u32 },
}

/// Longest window a plan may ask for.
///
/// Bounded for the same reason the expectation tracker is: a plan cannot park
/// quota on the scale of a product lifetime.
pub const MAX_PLAN_EXPECTATION_WINDOW_SECS: u32 = 30 * 24 * 60 * 60;
/// Shortest window a plan may ask for. A window of zero would expire before the
/// event it waits for could possibly be observed.
pub const MIN_PLAN_EXPECTATION_WINDOW_SECS: u32 = 1;

impl PlanExpectation {
    pub fn validate(&self) -> Result<(), PlannerOutputValidationError> {
        match self {
            Self::ExpectEvent { within_secs, .. } | Self::ExpectHostEvent { within_secs, .. } => {
                validate_expectation_window(*within_secs)
            }
        }
    }

    /// The `ExpectedEventPattern` this expectation becomes.
    #[must_use]
    pub fn pattern(&self) -> crate::executive::ExpectedEventPattern {
        match self {
            Self::ExpectEvent { event_type, .. } => {
                crate::executive::ExpectedEventPattern::EventType(*event_type)
            }
            Self::ExpectHostEvent { kind, .. } => {
                crate::executive::ExpectedEventPattern::HostEvent { kind: kind.clone() }
            }
        }
    }

    /// How long after registration the expectation stops waiting.
    #[must_use]
    pub fn window_secs(&self) -> u32 {
        match self {
            Self::ExpectEvent { within_secs, .. } | Self::ExpectHostEvent { within_secs, .. } => {
                *within_secs
            }
        }
    }
}

fn validate_expectation_window(within_secs: u32) -> Result<(), PlannerOutputValidationError> {
    if !(MIN_PLAN_EXPECTATION_WINDOW_SECS..=MAX_PLAN_EXPECTATION_WINDOW_SECS).contains(&within_secs)
    {
        return Err(PlannerOutputValidationError::InvalidExpectationWindow {
            seconds: within_secs,
            minimum: MIN_PLAN_EXPECTATION_WINDOW_SECS,
            maximum: MAX_PLAN_EXPECTATION_WINDOW_SECS,
        });
    }
    Ok(())
}

/// Alternate name used by integrations that speak in terms of input/output.
pub type PlannerOutput = DecisionPlan;

impl DecisionPlan {
    #[must_use]
    pub const fn new(disposition: DecisionDisposition) -> Self {
        Self {
            disposition,
            intents: Vec::new(),
            state_updates: Vec::new(),
            expectations: Vec::new(),
            goal: None,
        }
    }

    #[must_use]
    pub const fn silent() -> Self {
        Self {
            disposition: DecisionDisposition::Silent,
            intents: Vec::new(),
            state_updates: Vec::new(),
            expectations: Vec::new(),
            goal: None,
        }
    }

    /// States what this task is for.
    #[must_use]
    pub fn with_goal(mut self, goal: PlanGoal) -> Self {
        self.goal = Some(goal);
        self
    }

    /// Declares that this turn expects an event of `event_type` within the
    /// given window.
    #[must_use]
    pub fn expecting_event(mut self, event_type: crate::EventType, within_secs: u32) -> Self {
        self.expectations.push(PlanExpectation::ExpectEvent {
            event_type,
            within_secs,
        });
        self
    }

    /// Declares that this turn expects a **specific host-declared** event kind
    /// within the given window.
    #[must_use]
    pub fn expecting_host_event(mut self, kind: impl Into<String>, within_secs: u32) -> Self {
        self.expectations.push(PlanExpectation::ExpectHostEvent {
            kind: kind.into(),
            within_secs,
        });
        self
    }

    pub fn validate(&self) -> Result<(), PlannerOutputValidationError> {
        if self.intents.len() > MAX_PLANNER_INTENTS {
            return Err(PlannerOutputValidationError::TooManyIntents {
                length: self.intents.len(),
                maximum: MAX_PLANNER_INTENTS,
            });
        }
        if self.state_updates.len() > MAX_PLANNER_STATE_UPDATES {
            return Err(PlannerOutputValidationError::TooManyStateUpdates {
                length: self.state_updates.len(),
                maximum: MAX_PLANNER_STATE_UPDATES,
            });
        }
        for intent in &self.intents {
            intent
                .validate()
                .map_err(PlannerOutputValidationError::InvalidIntent)?;
        }
        let mut has_interaction_cues = false;
        for update in &self.state_updates {
            update.validate()?;
            if matches!(update, StateUpdateProposal::InteractionCues { .. }) {
                if has_interaction_cues {
                    return Err(PlannerOutputValidationError::RepeatedInteractionCues);
                }
                has_interaction_cues = true;
            }
        }
        if self.expectations.len() > MAX_PLAN_EXPECTATIONS {
            return Err(PlannerOutputValidationError::TooManyExpectations {
                length: self.expectations.len(),
                maximum: MAX_PLAN_EXPECTATIONS,
            });
        }
        for expectation in &self.expectations {
            expectation.validate()?;
        }
        if let Some(goal) = &self.goal {
            validate_goal(&goal.summary)?;
        }
        Ok(())
    }

    /// Whether this plan asks Core to revise a `Wait` / `Silence` expression proposal.
    ///
    /// `Silent` and `Defer` without a substantive intent accept Core's proposal.
    /// Any active disposition or real intent requests one bounded reconsideration;
    /// Core still applies permission, capability, budget and arbitration constraints.
    #[must_use]
    pub fn requests_expression_reconsideration(&self) -> bool {
        !matches!(
            self.disposition,
            DecisionDisposition::Silent | DecisionDisposition::Defer
        ) || self
            .intents
            .iter()
            .any(|intent| !matches!(intent, CognitiveIntent::Noop))
    }

    #[must_use]
    pub fn with_intent(mut self, intent: CognitiveIntent) -> Self {
        self.intents.push(intent);
        self
    }

    #[must_use]
    pub fn with_state_update(mut self, update: StateUpdateProposal) -> Self {
        self.state_updates.push(update);
        self
    }
}

// 模型端口住在 `model/`（它有自己的变化原因：换模型/换宿主，与换规划策略无关）。
// 这里只**使用**它：规划需要一个语言/语义能力，但不拥有这个能力的契约。
// 之所以接受 `model` 与 `planner` 的模块级双向引用（端口的签名提到
// `PlannerInput`/`PlannerOutput`），见 `model/backend.rs` 顶部的取舍说明。
use crate::model::{ModelBackend, ModelBackendError, ModelResponse};

/// Planner orchestration and output validation.  The planner owns no runtime
/// state, so the same instance can safely be shared by multiple runtimes.
#[derive(Clone)]
pub struct Planner {
    model: Arc<dyn ModelBackend>,
    max_trace_depth: u8,
}

impl std::fmt::Debug for Planner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Planner")
            .field("max_trace_depth", &self.max_trace_depth)
            .finish_non_exhaustive()
    }
}

impl Planner {
    #[must_use]
    pub fn new(model: Arc<dyn ModelBackend>) -> Self {
        Self {
            model,
            max_trace_depth: u8::MAX,
        }
    }

    /// **这一轮被注意力判据挡下了**（转发给后端，见
    /// [`ModelBackend::note_gate_blocked_turn`]）。
    ///
    /// Core 只报事实：模型没被叫起来，而这条事件本来可能产生可见回复。
    /// 要不要据此留一条反事实读数是后端的事。
    pub(crate) fn note_gate_blocked_turn(&self, input: &PlannerInput) {
        self.model.note_gate_blocked_turn(input);
    }

    #[must_use]
    pub fn from_model<M>(model: M) -> Self
    where
        M: ModelBackend + 'static,
    {
        Self::new(Arc::new(model))
    }

    #[must_use]
    pub fn with_max_trace_depth(mut self, max_trace_depth: u8) -> Self {
        self.max_trace_depth = max_trace_depth;
        self
    }

    #[must_use]
    pub fn model(&self) -> &Arc<dyn ModelBackend> {
        &self.model
    }

    pub async fn plan(&self, input: &PlannerInput) -> Result<PlannerOutput, PlannerError> {
        Ok(self.plan_attributed(input).await?.plan)
    }

    /// 与 [`Self::plan`] 相同，但把**执行来源**一起交出来。
    ///
    /// 决策账本要的是"谁真的答了"，只有端口能回答；规划这一层只负责校验，
    /// 不替后端猜。
    pub async fn plan_attributed(
        &self,
        input: &PlannerInput,
    ) -> Result<ModelResponse, PlannerError> {
        input
            .validate(self.max_trace_depth)
            .map_err(PlannerError::InvalidInput)?;
        let response = self
            .model
            .complete_attributed(input)
            .await
            .map_err(PlannerError::Model)?;
        response
            .plan
            .validate()
            .map_err(PlannerError::InvalidOutput)?;
        Ok(response)
    }
}

#[derive(Debug, Error)]
pub enum PlannerError {
    #[error("planner input is invalid: {0}")]
    InvalidInput(PlannerInputValidationError),
    #[error(transparent)]
    Model(#[from] ModelBackendError),
    #[error("planner output is invalid: {0}")]
    InvalidOutput(PlannerOutputValidationError),
    #[error(
        "planner state update `{kind}` failed after {applied_before_failure} earlier update(s) were applied: {message}"
    )]
    StateUpdate {
        kind: &'static str,
        message: String,
        /// State-update ports are independent and cannot share a transaction.
        /// This count makes a fail-fast partial commit explicit to callers.
        applied_before_failure: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PlannerInputValidationError {
    #[error("world event is invalid: {0}")]
    InvalidEvent(crate::EventValidationError),
    #[error("planner received too many memories: {length}, maximum {maximum}")]
    TooManyMemories { length: usize, maximum: usize },
    #[error("planner received too many thoughts: {length}, maximum {maximum}")]
    TooManyThoughts { length: usize, maximum: usize },
    #[error("planner received too many open loops: {length}, maximum {maximum}")]
    TooManyOpenLoops { length: usize, maximum: usize },
    #[error("planner received too many goals: {length}, maximum {maximum}")]
    TooManyGoals { length: usize, maximum: usize },
    #[error("planner received too many conversation participants: {length}, maximum {maximum}")]
    TooManyParticipants { length: usize, maximum: usize },
    #[error("planner received too many own promises: {length}, maximum {maximum}")]
    TooManyOwnPromises { length: usize, maximum: usize },
    #[error("planner received too many open threads: {length}, maximum {maximum}")]
    TooManyOpenThreads { length: usize, maximum: usize },
    #[error("planner received too many feelings: {length}, maximum {maximum}")]
    TooManyFeelings { length: usize, maximum: usize },
    #[error("planner received too many episodes: {length}, maximum {maximum}")]
    TooManyEpisodes { length: usize, maximum: usize },
    #[error("planner received a participant outside the current conversation")]
    ParticipantOutsideConversation,
    #[error("affect contains a non-finite value")]
    NonFiniteAffect,
    #[error("affect value is outside its supported range")]
    AffectOutOfRange,
    #[error("relation contains a non-finite value")]
    NonFiniteRelation,
    #[error("relation value is outside its supported range")]
    RelationOutOfRange,
    #[error("mind snapshot is invalid: {0}")]
    InvalidMind(#[from] MindValidationError),
    #[error("executive snapshot is invalid: {0}")]
    InvalidExecutive(String),
}

#[derive(Debug, Error)]
pub enum PlannerOutputValidationError {
    #[error("planner returned too many intents: {length}, maximum {maximum}")]
    TooManyIntents { length: usize, maximum: usize },
    #[error(
        "planner requested too many tool actions for this causal trace: used {used}, requested {requested}, maximum {maximum}"
    )]
    ToolActionBudgetExceeded {
        used: usize,
        requested: usize,
        maximum: usize,
    },
    #[error("planner returned too many state updates: {length}, maximum {maximum}")]
    TooManyStateUpdates { length: usize, maximum: usize },
    #[error("planner returned too many expectations: {length}, maximum {maximum}")]
    TooManyExpectations { length: usize, maximum: usize },
    #[error("planner goal is invalid: {0}")]
    InvalidGoal(String),
    #[error("planner expectation window {seconds}s is outside {minimum}..={maximum} seconds")]
    InvalidExpectationWindow {
        seconds: u32,
        minimum: u32,
        maximum: u32,
    },
    #[error("planner returned an invalid intent: {0}")]
    InvalidIntent(#[from] IntentValidationError),
    #[error("planner returned an intent outside the current event scope: {reason}")]
    IntentOutsideEventScope { reason: String },
    #[error("planner returned an invalid affect update: {0}")]
    InvalidAffect(PlannerInputValidationError),
    #[error("planner returned an invalid relation update: {0}")]
    InvalidRelation(PlannerInputValidationError),
    #[error("planner returned invalid interaction cues: {0}")]
    InvalidInteractionCues(InteractionCueValidationError),
    #[error("planner returned semantic cues more than once for the same message")]
    RepeatedInteractionCues,
    #[error("planner returned an invalid topic: {0}")]
    InvalidTopic(String),
    #[error("planner returned an invalid open-loop update: {0}")]
    InvalidOpenLoop(String),
}

fn validate_topic(topic: &str) -> Result<(), PlannerOutputValidationError> {
    if topic.trim().is_empty() {
        return Err(PlannerOutputValidationError::InvalidTopic(
            "topic must not be empty".to_owned(),
        ));
    }
    if topic.as_bytes().contains(&0) {
        return Err(PlannerOutputValidationError::InvalidTopic(
            "topic must not contain NUL".to_owned(),
        ));
    }
    if topic.len() > MAX_PLANNER_TOPIC_BYTES {
        return Err(PlannerOutputValidationError::InvalidTopic(format!(
            "topic is {} bytes, maximum {}",
            topic.len(),
            MAX_PLANNER_TOPIC_BYTES
        )));
    }
    if topic.chars().count() > MAX_PLANNER_TOPIC_CHARS {
        return Err(PlannerOutputValidationError::InvalidTopic(format!(
            "topic is too long, maximum {} characters",
            MAX_PLANNER_TOPIC_CHARS
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::PersonId;
    use crate::perception::event::{EventPriority, EventScope, MessageReceivedEvent};
    use chrono::Utc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn expression_reconsideration_requires_an_active_plan_or_substantive_intent() {
        assert!(
            !DecisionPlan::silent().requests_expression_reconsideration(),
            "纯静默接受 Core 的候选"
        );
        assert!(
            !DecisionPlan::silent()
                .with_intent(CognitiveIntent::Noop)
                .requests_expression_reconsideration(),
            "Noop 不是反向改判"
        );
        assert!(
            DecisionPlan::new(DecisionDisposition::Reply).requests_expression_reconsideration(),
            "主动处置会请求一次反向改判"
        );
        assert!(
            DecisionPlan::silent()
                .with_intent(CognitiveIntent::Act {
                    tool_name: "world.inspect".to_owned(),
                    input: "{}".to_owned(),
                    scope: crate::ActionScope::Global,
                    notification_policy: crate::ToolNotificationPolicy::Final,
                })
                .requests_expression_reconsideration(),
            "有真实意图时，即使处置仍标静默，也必须算作改判"
        );
    }

    /// "该不该给她一句话"这张表归 Core：判据全部来自事件自己的字段。
    ///
    /// 以前它整个写在 QQ 宿主里，于是第二条宿主必须重写一遍——漏掉旁听那一条她会对每条群消息
    /// 都回话；漏掉"点了名要回"，她想了一轮却一句话不说。
    /// **"这一类事件有没有可能说话"必须与基线判据一致。**
    ///
    /// 两处是无兜底的 `match`，所以"新增一种事件"编译器会同时拦住两边；
    /// 这条用例补的是另一半：**同一种事件在两边被归到不同类别**。
    ///
    /// 为什么值得单独一条：指标基线用它筛人工标注的样本。2026-09-21 实测——
    /// 12 条 `must_handle × silent` **全部**是 `MessageInterpreted`（宿主晚到的
    /// 解释结果），基线对它的判据本来就是沉默。不筛掉就会请人去标 12 条假样本。
    #[test]
    fn the_reply_capability_table_agrees_with_the_baseline() {
        let scope = EventScope::Conversation {
            conversation_id: ConversationId::new(),
        };
        let event = |kind: crate::WorldEventKind| {
            WorldEvent::new(Utc::now(), scope, EventPriority::Normal, kind)
        };
        let expect = |kind: crate::WorldEventKind, reply: bool, why: &str| {
            let built = event(kind.clone());
            assert_eq!(
                built.baseline_disposition() == DecisionDisposition::Reply,
                reply,
                "{why}"
            );
            assert_eq!(
                kind.event_type().may_produce_a_visible_reply(),
                reply,
                "{why}：两类表漂开了"
            );
        };

        // ① 声明为"可能说话"的每一种，都要能构造出一个真判成 Reply 的载荷。
        expect(
            crate::WorldEventKind::ProspectiveMemoryDue(
                crate::perception::event::ProspectiveMemoryEvent {
                    open_loop_id: OpenLoopId::new(),
                },
            ),
            true,
            "到期线索要回",
        );
        expect(
            crate::WorldEventKind::AutonomousConversationTick(
                crate::perception::event::AutonomousConversationTickEvent {
                    conversation_kind: Some(ConversationKind::Direct),
                    person_id: None,
                    claim_token: None,
                    context: None,
                    candidate: None,
                    tuning: None,
                    activity: None,
                },
            ),
            true,
            "自主回合要回",
        );
        expect(
            crate::WorldEventKind::ToolCompleted(crate::perception::event::ToolCompletedEvent {
                operation: "sticker.list".to_owned(),
                output: "[]".to_owned(),
                requires_follow_up: true,
            }),
            true,
            "要跟进的工具结果要回",
        );
        expect(
            crate::WorldEventKind::ToolFailed(crate::perception::event::ToolFailedEvent {
                operation: "sticker.list".to_owned(),
                error_category: "timeout".to_owned(),
                detail: "超时".to_owned(),
                requires_follow_up: true,
            }),
            true,
            "要跟进的工具失败要回",
        );
        expect(
            crate::WorldEventKind::HostDeclared(
                crate::perception::event::HostDeclaredEvent::new(
                    "build.failed",
                    crate::AttentionDisposition::MustHandle,
                    "CI 挂了",
                )
                .expect("合法的主机声明"),
            ),
            true,
            "必办的主机声明要回",
        );

        // ② 记录性事件：**任何载荷都不该判成 Reply**（基线一律沉默）。
        expect(crate::WorldEventKind::IdleTick, false, "空闲拍不说话");
        expect(
            crate::WorldEventKind::MaintenanceTick,
            false,
            "维护拍不说话",
        );
        expect(crate::WorldEventKind::HostStarted, false, "启动不说话");
        expect(crate::WorldEventKind::HostStopping, false, "停机不说话");
        expect(
            crate::WorldEventKind::MessageInterpreted(
                crate::perception::event::MessageInterpretedEvent {
                    person_id: PersonId::new(),
                    message_id: None,
                    conversation_id: None,
                    interpretation: crate::InterpretedMessage::new(
                        crate::SpeechAct::Unknown,
                        crate::InterpretationTarget::Unspecified,
                        crate::InterpretationEvidence::HostRule,
                        0.0,
                    ),
                },
            ),
            false,
            "晚到的解释结果不是一轮对话（§9.58 那 12 条假样本就是它）",
        );
    }

    #[test]
    fn the_reply_baseline_is_a_core_rule() {
        let conversation = ConversationId::new();
        let sender = PersonId::new();
        let message = |kind: ConversationKind,
                       addressed: bool,
                       replies: bool,
                       continuation: bool,
                       explicit: bool,
                       visible: bool,
                       stop: bool| {
            WorldEvent::message_received(
                EventPriority::Normal,
                MessageReceivedEvent {
                    message_id: crate::MessageId::new(),
                    conversation_id: conversation,
                    sender,
                    content: crate::MessageContent::text("在吗"),
                    reply_to: None,
                    timestamp: Utc::now(),
                    conversation_kind: kind,
                    addressed_to_agent: addressed,
                    replies_to_agent: replies,
                    continuation_to_agent: continuation,
                    stop_requested: stop,
                    explicit_request: explicit,
                    visible_reply_allowed: visible,
                },
            )
        };
        let expect = |event: &WorldEvent, disposition: DecisionDisposition, why: &str| {
            assert_eq!(event.baseline_disposition(), disposition, "{why}");
        };

        // 私聊：直接对话要回。
        expect(
            &message(
                ConversationKind::Direct,
                false,
                false,
                false,
                false,
                true,
                false,
            ),
            DecisionDisposition::Reply,
            "私聊直接对话",
        );
        // 群聊旁听：不回。
        expect(
            &message(
                ConversationKind::Group,
                false,
                false,
                false,
                false,
                true,
                false,
            ),
            DecisionDisposition::Silent,
            "没点到她的群消息",
        );
        // 群聊里点到她 / 引用她 / 接续 / 明确要求：都回。
        for (addressed, replies, continuation, explicit, why) in [
            (true, false, false, false, "被点名"),
            (false, true, false, false, "引用她"),
            (false, false, true, false, "接续上一轮"),
            (false, false, false, true, "明确要求"),
        ] {
            expect(
                &message(
                    ConversationKind::Group,
                    addressed,
                    replies,
                    continuation,
                    explicit,
                    true,
                    false,
                ),
                DecisionDisposition::Reply,
                why,
            );
        }
        // 宿主说"别回"、或者要求停下：不回。
        expect(
            &message(
                ConversationKind::Direct,
                false,
                false,
                false,
                false,
                false,
                false,
            ),
            DecisionDisposition::Silent,
            "宿主标记为只观察",
        );
        expect(
            &message(
                ConversationKind::Direct,
                false,
                false,
                false,
                false,
                true,
                true,
            ),
            DecisionDisposition::Silent,
            "这一轮被要求停下",
        );
        // 记录性事件不回；心跳不回。
        expect(
            &WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::Low,
                crate::WorldEventKind::IdleTick,
            ),
            DecisionDisposition::Silent,
            "心跳",
        );
        // 宿主声明的种类：档位由宿主声明，"必办"才值得她说一句。
        let declared = |attention| {
            WorldEvent::new(
                Utc::now(),
                EventScope::Person { person_id: sender },
                EventPriority::Normal,
                crate::WorldEventKind::HostDeclared(
                    crate::HostDeclaredEvent::new(
                        "qq.call.ended",
                        attention,
                        "她自己拨出的通话没接通",
                    )
                    .expect("valid declaration"),
                ),
            )
        };
        expect(
            &declared(crate::AttentionDisposition::MustHandle),
            DecisionDisposition::Reply,
            "宿主声明为必办",
        );
        expect(
            &declared(crate::AttentionDisposition::ObserveOnly),
            DecisionDisposition::Silent,
            "宿主声明为观察",
        );
    }

    fn input() -> PlannerInput {
        PlannerInput::new(
            WorldEvent::new(
                Utc::now(),
                EventScope::Global,
                EventPriority::High,
                crate::WorldEventKind::IdleTick,
            ),
            PlannerStateSnapshot::empty(),
        )
    }

    #[test]
    fn planner_input_rejects_too_many_own_promises() {
        let briefs = vec![
            crate::OwnPromiseBrief {
                id: crate::BehavioralItemId::new(),
                summary: "提醒".to_owned(),
                source_line: "明天提醒你".to_owned(),
                due_at: None,
                expires_at: None,
                scope: crate::QuietScopeKind::Person,
                person_id: Some(PersonId::new()),
                conversation_id: None,
            };
            crate::MAX_PLANNER_OWN_PROMISES + 1
        ];
        let error = input()
            .with_own_promises(briefs)
            .validate(8)
            .expect_err("over the planner cap");
        assert!(matches!(
            error,
            PlannerInputValidationError::TooManyOwnPromises { .. }
        ));
        assert!(
            input()
                .with_own_promises(vec![crate::OwnPromiseBrief {
                    id: crate::BehavioralItemId::new(),
                    summary: "下次不叫小笨蛋".to_owned(),
                    source_line: "好，我下次不叫你小笨蛋了".to_owned(),
                    due_at: None,
                    expires_at: None,
                    scope: crate::QuietScopeKind::Person,
                    person_id: Some(PersonId::new()),
                    conversation_id: None,
                }])
                .validate(8)
                .is_ok()
        );
    }

    #[test]
    fn planner_input_rejects_too_many_open_threads() {
        let briefs = vec![
            crate::OpenThreadBrief {
                id: crate::BehavioralItemId::new(),
                key: "exam".to_owned(),
                summary: "明天考试".to_owned(),
                why_it_matters: "对方紧张".to_owned(),
                source_line: "我明天考试".to_owned(),
                due_at: None,
                expires_at: None,
                scope: crate::QuietScopeKind::Person,
                person_id: Some(PersonId::new()),
                conversation_id: None,
            };
            crate::MAX_PLANNER_OPEN_THREADS + 1
        ];
        let error = input()
            .with_open_threads(briefs)
            .validate(8)
            .expect_err("over the planner cap");
        assert!(matches!(
            error,
            PlannerInputValidationError::TooManyOpenThreads { .. }
        ));
    }

    #[test]
    fn planner_input_rejects_too_many_feelings() {
        let briefs = vec![
            crate::FeelingBrief {
                id: crate::BehavioralItemId::new(),
                kind: crate::FeelingKind::Warmth,
                valence: 0.5,
                intensity: 0.4,
                summary: "刚才聊得很顺".to_owned(),
                confidence: 0.8,
                scope: crate::QuietScopeKind::Person,
                person_id: Some(PersonId::new()),
                conversation_id: None,
            };
            crate::MAX_PLANNER_FEELINGS + 1
        ];
        let error = input()
            .with_feelings(briefs)
            .validate(8)
            .expect_err("over the planner cap");
        assert!(matches!(
            error,
            PlannerInputValidationError::TooManyFeelings { .. }
        ));
    }

    #[test]
    fn planner_input_rejects_too_many_episodes() {
        let now = Utc::now();
        let briefs = vec![
            crate::EpisodeBrief {
                id: crate::BehavioralItemId::new(),
                key: "late_night_talk".to_owned(),
                summary: "那晚你们熬夜聊到很晚".to_owned(),
                valence: 0.3,
                salience: 0.5,
                started_at: now,
                ended_at: now,
                due_at: None,
                scope: crate::QuietScopeKind::Person,
                person_id: Some(PersonId::new()),
                conversation_id: None,
                related_ids: Vec::new(),
                participant_ids: Vec::new(),
                protected: false,
            };
            crate::MAX_PLANNER_EPISODES + 1
        ];
        let error = input()
            .with_episodes(briefs)
            .validate(8)
            .expect_err("over the planner cap");
        assert!(matches!(
            error,
            PlannerInputValidationError::TooManyEpisodes { .. }
        ));
    }

    fn interaction_message(
        sender: PersonId,
        conversation_kind: ConversationKind,
        text: &str,
    ) -> MessageReceivedEvent {
        MessageReceivedEvent {
            message_id: crate::MessageId::new(),
            conversation_id: ConversationId::new(),
            sender,
            content: crate::MessageContent::text(text),
            reply_to: None,
            timestamp: Utc::now(),
            conversation_kind,
            addressed_to_agent: false,
            replies_to_agent: false,
            continuation_to_agent: false,
            stop_requested: false,
            explicit_request: false,
            visible_reply_allowed: true,
        }
    }

    use crate::model::ModelBackendFuture;

    struct FakeModel {
        calls: AtomicUsize,
        output: DecisionPlan,
    }

    impl ModelBackend for FakeModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let output = self.output.clone();
            Box::pin(async move { Ok(output) })
        }
    }

    #[tokio::test]
    async fn planner_calls_fake_model_and_validates_declarative_output() {
        let model = Arc::new(FakeModel {
            calls: AtomicUsize::new(0),
            output: DecisionPlan {
                disposition: DecisionDisposition::Silent,
                intents: vec![CognitiveIntent::noop()],
                state_updates: Vec::new(),

                expectations: Vec::new(),

                goal: None,
            },
        });
        let planner = Planner::new(model.clone());
        let output = planner.plan(&input()).await.expect("valid plan");
        assert_eq!(output.disposition, DecisionDisposition::Silent);
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn planner_rejects_invalid_model_intent_before_host_execution() {
        let model = Arc::new(FakeModel {
            calls: AtomicUsize::new(0),
            output: DecisionPlan {
                disposition: DecisionDisposition::Reply,
                intents: vec![CognitiveIntent::reply(
                    crate::ConversationId::new(),
                    crate::MessageContent::text(""),
                )],
                state_updates: Vec::new(),

                expectations: Vec::new(),

                goal: None,
            },
        });
        let error = Planner::new(model)
            .plan(&input())
            .await
            .expect_err("invalid intent must be rejected");
        assert!(matches!(error, PlannerError::InvalidOutput(_)));
    }

    #[test]
    fn affect_and_relation_ranges_are_checked() {
        assert!(
            AffectState {
                valence: 2.0,
                ..AffectState::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            RelationState {
                person_id: PersonId::new(),
                tension: f32::NAN,
                ..RelationState::new(PersonId::new())
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn interaction_evolution_uses_normalized_engagement_signals() {
        let person_id = PersonId::new();
        let initial_affect = AffectState {
            valence: 0.4,
            arousal: 0.0,
            social_energy: 0.5,
            curiosity: 0.5,
        };
        let initial_relation = RelationState {
            person_id,
            familiarity: 0.2,
            affinity: 0.35,
            trust: 0.1,
            comfort: 0.0,
            tension: 0.2,
        };
        let mut engaged =
            interaction_message(person_id, ConversationKind::Direct, "Could you help?!!");
        engaged.addressed_to_agent = true;
        engaged.replies_to_agent = true;
        engaged.explicit_request = true;
        let ambient = interaction_message(person_id, ConversationKind::Group, "status update");

        let engaged = evolve_interaction_state(&engaged, Some(initial_relation), initial_affect);
        let ambient = evolve_interaction_state(&ambient, Some(initial_relation), initial_affect);

        assert!(engaged.relation.familiarity > ambient.relation.familiarity);
        assert!(engaged.relation.comfort > ambient.relation.comfort);
        assert!(engaged.affect.arousal > ambient.affect.arousal);
        assert!(engaged.affect.curiosity > ambient.affect.curiosity);
        assert!(engaged.affect.social_energy > ambient.affect.social_energy);
        // 结构演化只写 familiarity 与 comfort：tension / affinity / trust 由证据
        // delta 通道独占，回合收尾的整行回写不许碰它们。
        assert_eq!(engaged.relation.affinity, initial_relation.affinity);
        assert_eq!(engaged.relation.trust, initial_relation.trust);
        assert_eq!(engaged.relation.tension, initial_relation.tension);
        engaged.affect.validate().expect("affect stays bounded");
        engaged.relation.validate().expect("relation stays bounded");
    }

    #[test]
    fn interaction_cues_are_validated_at_the_cue_boundary() {
        assert_eq!(
            InteractionCues {
                sentiment_confidence: f32::NAN,
                ..InteractionCues::default()
            }
            .validate(),
            Err(InteractionCueValidationError::NonFinite {
                field: "sentiment_confidence"
            })
        );
        assert_eq!(
            InteractionCues {
                gratitude_strength: 1.1,
                ..InteractionCues::default()
            }
            .validate(),
            Err(InteractionCueValidationError::OutOfRange {
                field: "gratitude_strength"
            })
        );
        // 越界的 cues 整条拒绝，绝不截断成"近似有效"。
        assert!(
            apply_interaction_cues(
                PersonId::new(),
                None,
                AffectState::default(),
                InteractionCues {
                    sentiment_valence: -1.5,
                    ..InteractionCues::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn plans_reject_invalid_or_repeated_semantic_evidence() {
        let person_id = PersonId::new();
        let update = StateUpdateProposal::InteractionCues {
            person_id,
            cues: InteractionCues::default(),
        };
        assert!(
            DecisionPlan::silent()
                .with_state_update(update.clone())
                .validate()
                .is_ok()
        );
        assert!(matches!(
            DecisionPlan::silent()
                .with_state_update(update.clone())
                .with_state_update(update)
                .validate(),
            Err(super::PlannerOutputValidationError::RepeatedInteractionCues)
        ));
        for value in [f32::NAN, 1.1] {
            assert!(matches!(
                DecisionPlan::silent()
                    .with_state_update(StateUpdateProposal::InteractionCues {
                        person_id,
                        cues: InteractionCues {
                            sentiment_confidence: value,
                            ..InteractionCues::default()
                        },
                    })
                    .validate(),
                Err(super::PlannerOutputValidationError::InvalidInteractionCues(
                    _
                ))
            ));
        }
    }

    /// **同一句刻薄话，落在刚认识的人与相处很久的人身上，推动力不一样。**
    ///
    /// 关系此前只有五个数、没有"这些数凭什么"这一层：一条刚加上的好友和相处了
    /// 一年的人，被同一句刻薄话推动的幅度完全一样。底子由 `familiarity` 读出来
    /// （它本身就是按交互次数累积的量），不新增一列。
    #[test]
    fn evidence_moves_a_new_relationship_further_than_an_established_one() {
        let person_id = PersonId::new();
        let fresh_belief = RelationConfidence::of(
            RelationState::new(person_id),
            RelationConfidenceTuning::default(),
        );
        assert_eq!(fresh_belief.push(), 1.0, "刚认识时没有底子，推动力满格");
        assert_eq!(fresh_belief.exposure(), 0.0);

        let mut established_state = RelationState::new(person_id);
        established_state.familiarity = 1.0;
        let established_belief =
            RelationConfidence::of(established_state, RelationConfidenceTuning::default());
        assert!(
            (established_belief.push() - 0.4).abs() < 0.001,
            "处得最久时仍留四成推动力：{}",
            established_belief.push()
        );

        let evidence = relation_evidence_nudge(0.6);
        let (chilled_new, _) = apply_relation_nudge_damped(
            RelationState::new(person_id),
            evidence,
            RelationConfidenceTuning::default(),
        );
        let (chilled_old, belief) = apply_relation_nudge_damped(
            established_state,
            evidence,
            RelationConfidenceTuning::default(),
        );
        assert!(
            chilled_old.tension < chilled_new.tension,
            "同一条证据该更推不动老关系：{} vs {}",
            chilled_old.tension,
            chilled_new.tension
        );
        assert!(
            chilled_old.tension > 0.0,
            "推不动不等于推不动一点——她不是水泥：{}",
            chilled_old.tension
        );
        assert!(
            belief.describe().contains("push=0.40"),
            "{}",
            belief.describe()
        );

        // 三个维度一起按同一个底子打折：好感与信任不会各自算一套。
        assert!(chilled_old.affinity > chilled_new.affinity);
        assert!(chilled_old.trust > chilled_new.trust);

        // 底子坏了（读到一条非法读数）时不放大也不崩：回到零值行，推动力满格。
        let broken = RelationState {
            trust: f32::NAN,
            ..RelationState::new(person_id)
        };
        let (reset, confidence) =
            apply_relation_nudge_damped(broken, evidence, RelationConfidenceTuning::default());
        assert_eq!(reset, RelationState::new(person_id));
        assert_eq!(confidence.push(), 1.0);
    }

    #[test]
    fn sentiment_moves_affect_only_and_never_the_relation() {
        let person_id = PersonId::new();
        let relation = RelationState {
            person_id,
            familiarity: 0.2,
            affinity: 0.3,
            trust: 0.1,
            comfort: 0.0,
            tension: 0.5,
        };
        let affect = AffectState {
            valence: 0.0,
            arousal: 0.0,
            social_energy: 0.5,
            curiosity: 0.5,
        };
        let sad = apply_interaction_cues(
            person_id,
            Some(relation),
            affect,
            InteractionCues {
                sentiment_valence: -0.8,
                sentiment_arousal: 0.4,
                sentiment_confidence: 1.0,
                gratitude_strength: 0.0,
            },
        )
        .expect("bounded sentiment cues");
        let grateful = apply_interaction_cues(
            person_id,
            Some(relation),
            affect,
            InteractionCues {
                sentiment_valence: 0.7,
                sentiment_arousal: 0.3,
                sentiment_confidence: 0.9,
                gratitude_strength: 1.0,
            },
        )
        .expect("bounded gratitude cues");

        assert!(sad.affect.valence < affect.valence);
        assert!(grateful.affect.valence > affect.valence);
        assert!(grateful.affect.social_energy > affect.social_energy);
        // 关系一列都不动：这条通道看到的是"说话人此刻的情绪"，判不出"这句话是不是
        // 冲着她"，更不该在回合收尾用旧快照把它写回去。
        for evolved in [sad.relation, grateful.relation] {
            assert_eq!(evolved, relation, "语义 cues 不得改关系");
        }
        sad.affect.validate().expect("affect stays bounded");
        grateful
            .relation
            .validate()
            .expect("relation stays bounded");
    }

    #[test]
    fn only_the_delta_channel_moves_tension_affinity_and_trust() {
        let person_id = PersonId::new();
        let message = interaction_message(person_id, ConversationKind::Direct, "hello");
        let affect = AffectState::default();
        // 强烈敌意的语义 cues 连续三十条：关系一列都不许动——累积只发生在 delta
        // 通道里，这样回合收尾的整行回写不可能把它抹掉。
        let hostile = InteractionCues {
            sentiment_valence: -0.9,
            sentiment_arousal: 0.6,
            sentiment_confidence: 0.9,
            gratitude_strength: 0.0,
        };
        let mut relation = RelationState::new(person_id);
        for _ in 0..30 {
            relation = apply_interaction_cues(person_id, Some(relation), affect, hostile)
                .expect("bounded cues")
                .relation;
        }
        assert_eq!(
            relation,
            RelationState::new(person_id),
            "语义 cues 连强烈敌意也不得累积成关系变化"
        );
        // 结构演化同样不碰这三列。
        let structural = evolve_interaction_state(&message, Some(relation), affect);
        assert_eq!(structural.relation.tension, relation.tension);
        assert_eq!(structural.relation.affinity, relation.affinity);
        assert_eq!(structural.relation.trust, relation.trust);

        // delta 通道：单条远不到静默阈值，持续才累积，善意能拉回来，且始终有界。
        let once =
            apply_relation_nudge(RelationState::new(person_id), relation_evidence_nudge(0.15));
        assert!(
            once.tension < 0.3,
            "单条证据不该把关系推到静默边缘：{}",
            once.tension
        );
        let mut accumulated = RelationState::new(person_id);
        for _ in 0..30 {
            accumulated = apply_relation_nudge(accumulated, relation_evidence_nudge(0.15));
        }
        assert!(
            accumulated.tension > once.tension,
            "持续证据必须累积：单次 {} vs 三十次 {}",
            once.tension,
            accumulated.tension
        );
        accumulated.validate().expect("relation stays bounded");
        let cooled = apply_relation_nudge(accumulated, relation_evidence_nudge(-0.05));
        assert!(
            cooled.tension < accumulated.tension,
            "善意必须能降温：{} -> {}",
            accumulated.tension,
            cooled.tension
        );
        // 同一条证据同时移动好感与信任：持续善意把它推向 1，一条高置信敌意真的扣分。
        // 符号沿用 tension_delta 的约定：正 = 不友好，负 = 友好。
        let mut warmed = RelationState::new(person_id);
        for _ in 0..23 {
            warmed = apply_relation_nudge(warmed, relation_evidence_nudge(-0.5));
        }
        assert!(
            warmed.affinity > 0.5,
            "23 条中等强度的善意应当把好感推过 0.5：{}",
            warmed.affinity
        );
        assert!(warmed.trust > 0.0);
        let chilled = apply_relation_nudge(
            RelationState {
                affinity: 0.9,
                trust: 0.9,
                ..RelationState::new(person_id)
            },
            relation_evidence_nudge(1.0),
        );
        assert!(
            chilled.affinity > 0.5 && chilled.affinity < 0.9,
            "一条高置信敌意要真的扣好感，但不能一句话毁掉长期关系：{}",
            chilled.affinity
        );
        assert!(chilled.trust < 0.9);
        chilled.validate().expect("relation stays bounded");
        // 无效证据不产生任何更新。
        assert!(relation_evidence_nudge(f32::NAN).is_empty());
        assert!(relation_evidence_nudge(0.0).is_empty());
    }

    #[test]
    fn semantic_sidecar_updates_do_not_count_the_interaction_twice() {
        let person_id = PersonId::new();
        let relation = RelationState {
            person_id,
            familiarity: 0.4,
            affinity: 0.2,
            trust: 0.1,
            comfort: 0.3,
            tension: 0.5,
        };
        let affect = AffectState {
            valence: 0.0,
            arousal: 0.0,
            social_energy: 0.5,
            curiosity: 0.5,
        };
        let evolved = apply_interaction_cues(
            person_id,
            Some(relation),
            affect,
            InteractionCues {
                sentiment_valence: 0.8,
                sentiment_arousal: 0.4,
                sentiment_confidence: 0.9,
                gratitude_strength: 0.75,
            },
        )
        .expect("bounded semantic cues");

        // 语义通道只写情绪：关系那一份由结构演化（familiarity/comfort）与证据
        // delta 通道（tension/affinity/trust）分别负责，同一条互动不会被记两次。
        assert_eq!(evolved.relation, relation);
        assert!(evolved.affect.valence > affect.valence);
        assert!(evolved.affect.arousal > affect.arousal);
        assert!(evolved.affect.social_energy > affect.social_energy);
    }

    /// **所有情绪变化都从同一个入口进。**
    ///
    /// 这条测试守的是"没有第二个 Affect 写入器"：时间漂移、回合结构、语义 cues
    /// 三条老路径现在都是 [`AffectTransition::evolve`] 的薄包装，把同一串动因
    /// 交给它，结果必须逐位相同。
    #[test]
    fn every_affect_writer_goes_through_one_entry_point() {
        let transition = AffectTransition::default();
        let elapsed = Duration::from_secs(3 * 60 * 60);
        let peak = AffectState {
            valence: 0.7,
            arousal: -0.4,
            social_energy: 0.3,
            curiosity: 0.9,
        };
        assert_eq!(
            drift_affect_state(peak, elapsed),
            transition.evolve(peak, &[AffectInfluence::Elapsed(elapsed)])
        );

        let cues = InteractionCues {
            sentiment_valence: -0.8,
            sentiment_arousal: 0.7,
            sentiment_confidence: 0.9,
            gratitude_strength: 0.0,
        };
        let evolution =
            apply_interaction_cues(PersonId::new(), None, peak, cues).expect("valid cues");
        assert_eq!(
            evolution.affect,
            transition.evolve(peak, &[AffectInfluence::Cues(cues)])
        );
    }

    fn expectation_error(
        confidence: f32,
        magnitude: f32,
        direction: f32,
    ) -> crate::PredictionError {
        crate::PredictionError {
            domain: crate::PredictionDomain::Social,
            outcome: if direction < 0.0 {
                crate::ExpectationOutcome::Overdue
            } else {
                crate::ExpectationOutcome::Confirmed
            },
            confidence,
            magnitude,
            direction,
            scope: crate::ExecutiveScope::Global,
            observed: crate::ObservedReality::Unattributed,
            correlation: crate::PredictionCorrelation {
                expectation_id: crate::ExpectationId::new(),
                action_id: crate::ActionId::new(),
                trace_root: None,
            },
            outcome_label: "测试用的预期".to_owned(),
            subject: crate::ExpectationSubject::Event {
                event_type: crate::EventType::MessageReceived,
            },
            observed_at: Utc::now(),
        }
    }

    /// **一记落空有多重，由她此刻的状态决定，不由一个常数决定。**
    #[test]
    fn a_prediction_miss_is_weighed_through_her_current_state() {
        let transition = AffectTransition::default();
        let error = expectation_error(0.8, 0.8, -1.0);
        let neutral = AffectState::default();

        // 关系越要紧，同一记落空越重。
        let stranger = transition.evolve(
            neutral,
            &[AffectInfluence::PredictionMiss {
                error: &error,
                relationship: None,
            }],
        );
        let person = PersonId::new();
        let close = transition.evolve(
            neutral,
            &[AffectInfluence::PredictionMiss {
                error: &error,
                relationship: Some(RelationState {
                    person_id: person,
                    familiarity: 0.9,
                    affinity: 0.9,
                    trust: 0.9,
                    comfort: 0.6,
                    tension: 0.0,
                }),
            }],
        );
        assert!(
            close.valence < stranger.valence,
            "被她在意的人放鸽子该比一条无关的落空更难受：{} vs {}",
            close.valence,
            stranger.valence
        );

        // 同侧饱和：已经很难过时，再一记坏消息只落到剩下的一部分。
        let already_low = AffectState {
            valence: -0.9,
            ..neutral
        };
        let from_low = transition.evolve(
            already_low,
            &[AffectInfluence::PredictionMiss {
                error: &error,
                relationship: None,
            }],
        );
        let from_neutral = transition.evolve(
            neutral,
            &[AffectInfluence::PredictionMiss {
                error: &error,
                relationship: None,
            }],
        );
        let low_step = (from_low.valence - already_low.valence).abs();
        let neutral_step = (from_neutral.valence - neutral.valence).abs();
        assert!(
            low_step < neutral_step * 0.6,
            "已经在负侧时同一记落空该明显更轻：{low_step} vs {neutral_step}"
        );

        // 反向的一记**不打折**：那是转向，不是叠加。
        let good_news = expectation_error(0.8, 0.8, 1.0);
        let turned = transition.evolve(
            already_low,
            &[AffectInfluence::PredictionMiss {
                error: &good_news,
                relationship: None,
            }],
        );
        assert!(turned.valence > already_low.valence);
    }

    /// **把握越小，落空越轻。** 20% 把握与 95% 把握的落空不是同一件事。
    #[test]
    fn a_tentative_prediction_failing_hurts_less_than_a_confident_one() {
        let transition = AffectTransition::default();
        let neutral = AffectState::default();
        let pull = |confidence: f32| {
            // 幅度按 `PredictionError` 的算法随把握走（这里直接用它的读数）。
            let error = expectation_error(confidence, confidence, -1.0);
            transition
                .evolve(
                    neutral,
                    &[AffectInfluence::PredictionMiss {
                        error: &error,
                        relationship: None,
                    }],
                )
                .valence
        };
        let tentative = pull(0.2);
        let confident = pull(0.95);
        assert!(
            confident < tentative,
            "越有把握的事落空，掉得越多：{confident} vs {tentative}"
        );
        assert!(
            tentative > -transition.prediction_miss.valence_gain,
            "两成把握的落空几乎不该动她"
        );
    }

    /// 模型提的是意图，不是"把情绪设成这个值"：它按有界速率靠拢，
    /// 于是和别的动因是相加关系，而不是把刚发生的事整行抹掉。
    #[test]
    fn a_deliberate_update_blends_instead_of_overwriting() {
        let transition = AffectTransition::default();
        let after_a_miss = AffectState {
            valence: -0.6,
            arousal: 0.5,
            social_energy: 0.3,
            curiosity: 0.2,
        };
        // 模型想把情绪"设回"一个完全不同的值。
        let proposed = AffectState {
            valence: 0.9,
            arousal: 0.0,
            social_energy: 1.0,
            curiosity: 1.0,
        };
        let next = transition.evolve(after_a_miss, &[AffectInfluence::Deliberate(proposed)]);
        assert!(next.valence < 0.0, "刚发生的那一记不该被整行抹掉");
        assert!(
            next.valence > after_a_miss.valence,
            "但它确实在往模型那边走"
        );
        assert!(next.social_energy < proposed.social_energy);
    }

    /// 情绪的时间常数现在有名字、可覆盖，而**同一份状态用不同常数会走出
    /// 不同的曲线**——这正是"状态惯性"可被产品调的地方。
    #[test]
    fn affect_half_lives_are_named_and_actually_matter() {
        let peak = AffectState {
            valence: 0.9,
            arousal: 0.9,
            social_energy: 0.2,
            curiosity: 1.0,
        };
        let elapsed = Duration::from_secs(60 * 60);
        let brisk = AffectTuning {
            valence_half_life: Duration::from_secs(60 * 60),
            ..AffectTuning::default()
        };
        let slow = AffectTuning {
            valence_half_life: Duration::from_secs(30 * 24 * 60 * 60),
            ..AffectTuning::default()
        };
        let after_brisk = drift_affect_state_with(peak, elapsed, brisk);
        let after_slow = drift_affect_state_with(peak, elapsed, slow);
        assert!(
            after_slow.valence > after_brisk.valence,
            "半衰期越长，同一段时间之后留得越多"
        );
        assert_eq!(after_brisk.valence, 0.45, "一个半衰期之后正好剩一半");
        assert!(AffectTuning::default().validate().is_ok());
        assert!(
            AffectTuning {
                arousal_half_life: Duration::ZERO,
                ..AffectTuning::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn elapsed_drift_is_deterministic_bounded_and_moves_toward_baselines() {
        let person_id = PersonId::new();
        let affect = AffectState {
            valence: -0.8,
            arousal: 0.9,
            social_energy: 0.2,
            curiosity: 1.0,
        };
        let relation = RelationState {
            person_id,
            familiarity: 0.9,
            affinity: -0.8,
            trust: 0.7,
            comfort: -0.6,
            tension: 1.0,
        };

        assert_eq!(drift_affect_state(affect, Duration::ZERO), affect);
        assert_eq!(drift_relation_state(relation, Duration::ZERO), relation);

        let affect_elapsed = Duration::from_secs(24 * 60 * 60);
        let drifted_affect = drift_affect_state(affect, affect_elapsed);
        assert_eq!(drifted_affect, drift_affect_state(affect, affect_elapsed));
        // 带参数的那条路与不带参数的那条**必须逐位相同**：把半衰期搬进
        // `AffectTuning` 是搬家，不是改行为。默认值一旦与旧常量分叉，这里先红。
        assert_eq!(
            drifted_affect,
            drift_affect_state_with(affect, affect_elapsed, AffectTuning::default())
        );
        assert!(drifted_affect.valence.abs() < affect.valence.abs());
        assert!(drifted_affect.arousal.abs() < affect.arousal.abs());
        assert!(drifted_affect.social_energy > affect.social_energy);
        assert!((drifted_affect.curiosity - 0.5).abs() < (affect.curiosity - 0.5).abs());
        drifted_affect.validate().expect("drifted affect is valid");

        let relation_elapsed = Duration::from_secs(365 * 24 * 60 * 60);
        let drifted_relation = drift_relation_state(relation, relation_elapsed);
        assert_eq!(drifted_relation.person_id, person_id);
        assert!(drifted_relation.familiarity.abs() < relation.familiarity.abs());
        assert!(drifted_relation.affinity.abs() < relation.affinity.abs());
        assert!(drifted_relation.trust.abs() < relation.trust.abs());
        assert!(drifted_relation.comfort.abs() < relation.comfort.abs());
        assert!(drifted_relation.tension.abs() < relation.tension.abs());
        drifted_relation
            .validate()
            .expect("drifted relation is valid");
    }

    #[test]
    fn interaction_evolution_never_reuses_another_persons_relation() {
        let sender = PersonId::new();
        let foreign_person = PersonId::new();
        let message = interaction_message(sender, ConversationKind::Direct, "hello");
        let foreign_relation = RelationState {
            person_id: foreign_person,
            familiarity: 0.8,
            affinity: 0.9,
            trust: 0.7,
            comfort: 0.6,
            tension: -0.5,
        };

        let evolved =
            evolve_interaction_state(&message, Some(foreign_relation), AffectState::default());

        assert_eq!(evolved.relation.person_id, sender);
        assert_eq!(evolved.relation.affinity, 0.0);
        assert_eq!(evolved.relation.trust, 0.0);
    }

    #[test]
    fn repeated_high_intensity_interactions_remain_bounded() {
        let person_id = PersonId::new();
        let mut message = interaction_message(
            person_id,
            ConversationKind::Direct,
            &format!("{}?!", "long message ".repeat(100)),
        );
        message.addressed_to_agent = true;
        message.replies_to_agent = true;
        message.stop_requested = true;
        message.explicit_request = true;
        let mut affect = AffectState {
            valence: -1.0,
            arousal: 1.0,
            social_energy: 0.0,
            curiosity: 1.0,
        };
        let mut relation = RelationState {
            person_id,
            familiarity: 1.0,
            affinity: -1.0,
            trust: 1.0,
            comfort: -1.0,
            tension: 1.0,
        };

        for _ in 0..10_000 {
            let evolved = evolve_interaction_state(&message, Some(relation), affect);
            affect = evolved.affect;
            relation = evolved.relation;
        }

        affect.validate().expect("affect remains valid");
        relation.validate().expect("relation remains valid");
        assert_eq!(relation.person_id, person_id);
    }

    #[test]
    fn planner_input_serialization_keeps_host_capabilities() {
        let input = input().with_capabilities(vec![ActionDescriptor::new(ActionCapability::Speak)]);
        let encoded = serde_json::to_value(&input).expect("planner input should serialize");
        assert_eq!(
            encoded["capabilities"][0]["capability"],
            serde_json::json!("speak")
        );
        let decoded: PlannerInput = serde_json::from_value(encoded).expect("round trip");
        assert_eq!(decoded.capabilities, input.capabilities);
    }

    #[test]
    fn planner_input_carries_platform_neutral_group_membership() {
        let conversation_id = ConversationId::new();
        let member = ConversationMember::new(conversation_id, PersonId::new())
            .with_role(Some("moderator".to_owned()))
            .expect("valid role");
        let event = WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: crate::MessageId::new(),
                conversation_id,
                sender: member.person_id(),
                content: crate::MessageContent::text("hello"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Group,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        let mut working_state =
            crate::WorkingState::new(crate::WorkingStateConfig::default()).expect("working state");
        let attention = crate::AttentionSystem;
        working_state
            .observe(&event, attention.evaluate(&event))
            .expect("event should be observed");
        let state = PlannerStateSnapshot::new(
            working_state.global_version(),
            working_state.conversation(conversation_id),
        );
        let input = PlannerInput::new(event, state).with_participants(vec![member.clone()]);
        let encoded = serde_json::to_value(&input).expect("participant context serializes");
        let decoded: PlannerInput = serde_json::from_value(encoded).expect("round trip");
        assert_eq!(decoded.participants, vec![member]);
        assert!(decoded.validate(8).is_ok());
    }

    #[test]
    fn planner_rejects_membership_from_another_conversation() {
        let conversation_id = ConversationId::new();
        let foreign = ConversationMember::new(ConversationId::new(), PersonId::new());
        let event = WorldEvent::message_received(
            EventPriority::Normal,
            MessageReceivedEvent {
                message_id: crate::MessageId::new(),
                conversation_id,
                sender: foreign.person_id(),
                content: crate::MessageContent::text("hello"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: ConversationKind::Group,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        );
        let mut working_state =
            crate::WorkingState::new(crate::WorkingStateConfig::default()).expect("working state");
        let attention = crate::AttentionSystem;
        working_state
            .observe(&event, attention.evaluate(&event))
            .expect("event should be observed");
        let state = PlannerStateSnapshot::new(
            working_state.global_version(),
            working_state.conversation(conversation_id),
        );
        assert_eq!(
            PlannerInput::new(event, state)
                .with_participants(vec![foreign])
                .validate(8),
            Err(PlannerInputValidationError::ParticipantOutsideConversation)
        );
    }

    #[test]
    fn planner_input_goal_context_is_bounded() {
        let draft = crate::GoalDraft::new(
            crate::Owner::Global,
            crate::GoalKind::Project,
            "bounded planner goal",
        )
        .expect("valid goal draft");
        let goals = (0..=MAX_PLANNER_GOALS)
            .map(|_| {
                crate::Goal::from_draft(crate::GoalId::new(), &draft, Utc::now())
                    .expect("valid goal")
            })
            .collect();

        assert_eq!(
            input().with_goals(goals).validate(8),
            Err(PlannerInputValidationError::TooManyGoals {
                length: MAX_PLANNER_GOALS + 1,
                maximum: MAX_PLANNER_GOALS,
            })
        );
    }

    #[test]
    fn planner_input_goal_context_round_trips_and_defaults_for_older_payloads() {
        let draft = crate::GoalDraft::new(
            crate::Owner::Global,
            crate::GoalKind::Project,
            "serialize planner goal",
        )
        .expect("valid goal draft");
        let goal =
            crate::Goal::from_draft(crate::GoalId::new(), &draft, Utc::now()).expect("valid goal");
        let input = input().with_goals(vec![goal.clone()]);
        let mut encoded = serde_json::to_value(&input).expect("planner input should serialize");

        let decoded: PlannerInput =
            serde_json::from_value(encoded.clone()).expect("goal context should round trip");
        assert_eq!(decoded.goals, vec![goal]);

        encoded
            .as_object_mut()
            .expect("planner input serializes as an object")
            .remove("goals");
        encoded
            .as_object_mut()
            .expect("planner input serializes as an object")
            .remove("mind");
        let legacy: PlannerInput =
            serde_json::from_value(encoded).expect("older planner input should remain readable");
        assert!(legacy.goals.is_empty());
        assert!(legacy.mind.is_empty());
        assert_eq!(
            legacy.mind.influence_mode(),
            crate::MindInfluenceMode::Disabled
        );
    }
}
