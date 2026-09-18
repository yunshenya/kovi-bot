//! 关系：按人的五个维度，以及一次证据推多远。
//!
//! v2 的认知状态层聚合里的一格（`cognitive_state { affect · relation · … }`）。
//! 关系是**按人的**（群聊里常常没有"当前对话对象"，所以聚合里它是 `Option`），
//! 与按会话的工作状态是两件事。
//!
//! 推动永远有界：一次证据能推多远由"证据底子"（相处垫底）决定，见
//! [`RelationConfidence`] 与 [`apply_relation_nudge_damped`]。

use crate::executive::plan::{PlannerInputValidationError, relation_half_lives};
use crate::identity::PersonId;
use crate::state::affect::decay_toward;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Relation context keyed by the Core person identity, never by a host ID.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RelationState {
    pub person_id: PersonId,
    pub familiarity: f32,
    pub affinity: f32,
    pub trust: f32,
    pub comfort: f32,
    pub tension: f32,
}

impl RelationState {
    pub fn new(person_id: PersonId) -> Self {
        Self {
            person_id,
            familiarity: 0.0,
            affinity: 0.0,
            trust: 0.0,
            comfort: 0.0,
            tension: 0.0,
        }
    }

    pub fn validate(self) -> Result<(), PlannerInputValidationError> {
        let values = [
            self.familiarity,
            self.affinity,
            self.trust,
            self.comfort,
            self.tension,
        ];
        if values.iter().any(|value| !value.is_finite()) {
            return Err(PlannerInputValidationError::NonFiniteRelation);
        }
        if values.iter().any(|value| !(-1.0..=1.0).contains(value)) {
            return Err(PlannerInputValidationError::RelationOutOfRange);
        }
        Ok(())
    }
}

/// Apply slow elapsed-time relation drift while preserving the canonical
/// person identity. Durable dimensions decay much more slowly than transient
/// comfort and tension. Every dimension decays multiplicatively toward zero.
#[must_use]
pub fn drift_relation_state(mut state: RelationState, elapsed: Duration) -> RelationState {
    if state.validate().is_err() {
        return RelationState::new(state.person_id);
    }
    state.familiarity = decay_toward(
        state.familiarity,
        0.0,
        elapsed,
        relation_half_lives::FAMILIARITY_SECONDS,
        -1.0,
        1.0,
    );
    state.affinity = decay_toward(
        state.affinity,
        0.0,
        elapsed,
        relation_half_lives::AFFINITY_SECONDS,
        -1.0,
        1.0,
    );
    state.trust = decay_toward(
        state.trust,
        0.0,
        elapsed,
        relation_half_lives::TRUST_SECONDS,
        -1.0,
        1.0,
    );
    state.comfort = decay_toward(
        state.comfort,
        0.0,
        elapsed,
        relation_half_lives::COMFORT_SECONDS,
        -1.0,
        1.0,
    );
    state.tension = decay_toward(
        state.tension,
        0.0,
        elapsed,
        relation_half_lives::TENSION_SECONDS,
        -1.0,
        1.0,
    );
    state
}

/// One dimension's move toward a target by a bounded mixing rate:
/// `current + (target - current) * rate`.
///
/// This is deliberately the *only* shape a relation update can take. Every
/// writer (a turn's structural evolution, a piece of relationship evidence)
/// expresses itself this way, so two writers touching the same row can both be
/// applied — even when they overlap — instead of the later one overwriting the
/// earlier one with a stale absolute value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RelationPull {
    pub target: f32,
    pub rate: f32,
}

impl RelationPull {
    #[must_use]
    pub const fn new(target: f32, rate: f32) -> Self {
        Self { target, rate }
    }

    #[must_use]
    pub fn validate(self) -> bool {
        self.target.is_finite()
            && self.rate.is_finite()
            && (-1.0..=1.0).contains(&self.target)
            && (0.0..=1.0).contains(&self.rate)
    }

    #[must_use]
    pub fn apply(self, current: f32) -> f32 {
        blend_bounded(current, self.target, self.rate, -1.0, 1.0)
    }

    /// **按底子打折之后的一次拉拽。**
    ///
    /// `push` 来自 [`RelationConfidence`]：这套关系值有多少证据垫底。新认识的人
    /// 一句话就能改动印象，相处很久的人不会——但**永远不会到零**（她不是水泥）。
    #[must_use]
    pub fn apply_damped(self, current: f32, push: f32) -> f32 {
        let rate = self.rate * push.clamp(0.0, 1.0);
        blend_bounded(current, self.target, rate, -1.0, 1.0)
    }
}

/// 关系值的**证据底子**：这套读数有多少相处垫底，以及由此决定的"抗推动"程度。
///
/// `RelationState` 在此之前只有五个数，没有"这些数凭什么"这一层：一条刚加上的
/// 好友和相处了一年的人，被同一句刻薄话推动的幅度完全一样。这里补上那一层。
///
/// **底子不新增一列。** `familiarity` 本身就是一条按交互次数累积的量——每收到一条
/// 消息就朝 1 混 `0.012`（私聊）/ `0.005`（群聊），见
/// [`evolve_interaction_state`]。也就是说"见过多少面"这件事**已经有主**，再存一个
/// 计数就是第二个真相，还要一次数据库迁移。读它一次就够。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RelationConfidence {
    exposure: f32,
    push: f32,
}

/// 底子折算成"抗推动"时的口径。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RelationConfidenceTuning {
    /// 处得最久的那种关系，单条证据最多被打掉多少推动力。
    ///
    /// 0.6 的口径：再熟的关系，一次证据也还能走完四成——**长期关系该稳，但不该
    /// 封死**。证据足够多、方向一致时她仍然会改观。
    pub max_damping: f32,
}

impl RelationConfidence {
    /// 从这套读数里读出底子。
    #[must_use]
    pub fn of(state: RelationState, tuning: RelationConfidenceTuning) -> Self {
        let exposure = state.familiarity.clamp(0.0, 1.0);
        let max_damping = tuning.max_damping.clamp(0.0, 1.0);
        Self {
            exposure,
            push: (1.0 - max_damping * exposure).clamp(0.0, 1.0),
        }
    }

    /// 她跟这个人打过多少交道（`0..=1`）。
    #[must_use]
    pub const fn exposure(&self) -> f32 {
        self.exposure
    }

    /// 单条证据最多能走完剩余距离的多大比例（`1 - max_damping × 底子`）。
    #[must_use]
    pub const fn push(&self) -> f32 {
        self.push
    }

    /// 一行可读的底子读数，给日志与诊断面用。
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "relation exposure={:.2} push={:.2}",
            self.exposure, self.push
        )
    }
}

impl Default for RelationConfidenceTuning {
    fn default() -> Self {
        Self { max_damping: 0.6 }
    }
}

/// The relation dimensions one piece of evidence moves.
///
/// `familiarity` and `comfort` are absent by design: they belong to the turn's
/// structural evolution. The three that are here have exactly one writer — the
/// evidence channel — which is what keeps a turn-end writeback from erasing
/// what arrived while the turn was running.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelationNudge {
    pub tension: Option<RelationPull>,
    pub affinity: Option<RelationPull>,
    pub trust: Option<RelationPull>,
}

impl RelationNudge {
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.tension.is_none() && self.affinity.is_none() && self.trust.is_none()
    }

    #[must_use]
    pub fn validate(self) -> bool {
        [self.tension, self.affinity, self.trust]
            .into_iter()
            .flatten()
            .all(RelationPull::validate)
    }
}

/// How far a piece of evidence moves tension, per unit of normalized strength.
///
/// Anchors (kept where they always were, see
/// `docs/memory-driven-silence-2026-09-14.md`): one high-confidence hostility
/// is `0.15`, so it takes about 31 of them to cross the 0.6 silence threshold;
/// one warm message cools by `0.05`.
const HOSTILE_TENSION_TARGET: f32 = 1.0;
const HOSTILE_TENSION_RATE: f32 = 0.2;
const WARM_TENSION_TARGET: f32 = 0.0;
const WARM_TENSION_RATE: f32 = 0.12;

/// How fast sustained evidence moves the two durable warmth dimensions.
///
/// A warm message at full strength moves affinity by 6% of the remaining
/// distance and trust by 3%; sustained hostility moves affinity by 4% and trust
/// by 3% toward the cold end. At one warm message every other day that puts
/// "clearly likes her" (0.5) about 23 messages away, while a single bad night
/// costs a well-liked person roughly 0.04 of affinity — real, durable, and
/// nothing like a verdict. Affinity's 365-day and trust's 730-day half-lives
/// unwind both directions without a second mechanism.
const WARM_AFFINITY_RATE: f32 = 0.06;
const WARM_TRUST_RATE: f32 = 0.03;
const HOSTILE_AFFINITY_RATE: f32 = 0.04;
const HOSTILE_TRUST_RATE: f32 = 0.03;

/// Map one signed piece of relationship evidence into the relation dimensions
/// it moves.
///
/// **Sign convention (kept from the host's `tension_delta`): positive is
/// hostility, negative is warmth.** One number must not mean opposite things
/// on either side of the boundary.
///
/// The judgement of *what a message was* belongs to the host (today: one
/// bounded model call). The anchors, targets and rates that turn it into a
/// relationship change belong here, so a literal hit and a model-classified
/// hit move the relationship along the same scale.
#[must_use]
pub fn relation_evidence_nudge(signed_hostility: f32) -> RelationNudge {
    if !signed_hostility.is_finite() || signed_hostility == 0.0 {
        return RelationNudge::default();
    }
    let strength = signed_hostility.clamp(-1.0, 1.0);
    if strength > 0.0 {
        // 不友好：张力上升，好感与信任被压低。
        RelationNudge {
            tension: Some(RelationPull::new(
                HOSTILE_TENSION_TARGET,
                HOSTILE_TENSION_RATE * strength,
            )),
            affinity: Some(RelationPull::new(-1.0, HOSTILE_AFFINITY_RATE * strength)),
            trust: Some(RelationPull::new(-1.0, HOSTILE_TRUST_RATE * strength)),
        }
    } else {
        // 友好：张力回落，好感与信任被抬高。
        let magnitude = -strength;
        RelationNudge {
            tension: Some(RelationPull::new(
                WARM_TENSION_TARGET,
                WARM_TENSION_RATE * magnitude,
            )),
            affinity: Some(RelationPull::new(1.0, WARM_AFFINITY_RATE * magnitude)),
            trust: Some(RelationPull::new(1.0, WARM_TRUST_RATE * magnitude)),
        }
    }
}

/// Apply a [`RelationNudge`] to an in-memory relation state.
///
/// Hosts that keep relations in memory (the offline CLI harness, tests) use
/// this; the PostgreSQL adapter applies the same pulls inside one UPDATE
/// instead, so that overlapping writers compose.
#[must_use]
pub fn apply_relation_nudge(state: RelationState, nudge: RelationNudge) -> RelationState {
    apply_relation_nudge_damped(state, nudge, RelationConfidenceTuning::default()).0
}

/// 同一次推动，但按给定的底子口径打折，并把**实际用掉的推动力**交回调用方。
///
/// 分开成两个入口是为了让持久化适配器说得出它该绑定什么：它在自己的 UPDATE 里
/// 复现的是同一个 `push`，不是另一套规则。宿主那条 SQL 路径因此需要把
/// [`RelationConfidence::of`] 算出的 `push` 绑进语句（`familiarity` 已在行里，
/// 不需要迁移）。
#[must_use]
pub fn apply_relation_nudge_damped(
    mut state: RelationState,
    nudge: RelationNudge,
    tuning: RelationConfidenceTuning,
) -> (RelationState, RelationConfidence) {
    if state.validate().is_err() || !nudge.validate() {
        return (
            RelationState::new(state.person_id),
            RelationConfidence::of(state, tuning),
        );
    }
    let confidence = RelationConfidence::of(state, tuning);
    let push = confidence.push();
    if let Some(pull) = nudge.tension {
        state.tension = pull.apply_damped(state.tension, push);
    }
    if let Some(pull) = nudge.affinity {
        state.affinity = pull.apply_damped(state.affinity, push);
    }
    if let Some(pull) = nudge.trust {
        state.trust = pull.apply_damped(state.trust, push);
    }
    (state, confidence)
}

/// Adjust only the tension dimension of a relation by an explicit signed
/// strength. Kept as the narrow entry point for hosts that hold a literal
/// piece of evidence; it is exactly the tension half of
/// [`relation_evidence_nudge`], so both callers move tension along one scale.
#[must_use]
pub fn adjust_relation_tension(state: RelationState, signed_strength: f32) -> RelationState {
    let nudge = relation_evidence_nudge(signed_strength);
    apply_relation_nudge(
        state,
        RelationNudge {
            tension: nudge.tension,
            ..RelationNudge::default()
        },
    )
}

/// Prediction outcomes move tension, never affinity or trust. Return the
/// already-damped pull so in-memory and atomic store writes share one rule.
pub(crate) fn prediction_tension_nudge(
    error: &crate::PredictionError,
    relation: RelationState,
) -> RelationNudge {
    if !error.domain.moves_relation() {
        return RelationNudge::default();
    }
    let push = RelationConfidence::of(relation, RelationConfidenceTuning::default()).push();
    let tension = relation_evidence_nudge(-(error.direction * error.magnitude))
        .tension
        .map(|pull| RelationPull::new(pull.target, pull.rate * push));
    RelationNudge {
        tension,
        ..RelationNudge::default()
    }
}

pub(crate) fn blend_bounded(
    current: f32,
    target: f32,
    rate: f32,
    minimum: f32,
    maximum: f32,
) -> f32 {
    (current + (target - current) * rate).clamp(minimum, maximum)
}
