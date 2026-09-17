//! Platform-neutral planning boundary.
//!
//! A planner turns a bounded snapshot of the Core world into a validated
//! high-level decision.  It does not execute actions and it does not know
//! which host will eventually deliver an intent.

use crate::arbiter::ActionCapability;
use crate::arbiter::ActionDescriptor;
use crate::event::{MessageReceivedEvent, WorldEvent};
use crate::executive::ExecutiveSnapshot;
use crate::goal::{Goal, GoalDraft};
use crate::identity::Owner;
use crate::identity::{
    ConversationId, ConversationKind, ConversationMember, GoalId, OpenLoopId, PersonId,
};
use crate::intent::{CognitiveIntent, IntentValidationError};
use crate::memory::Memory;
use crate::mind::{MindSnapshot, MindValidationError};
use crate::open_loop::{OpenLoop, OpenLoopDraft};
use crate::working_memory::PlannerWorkingMemory;
use crate::working_state::ConversationSnapshot;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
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

/// Slow, platform-neutral affect values made available to a planner.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AffectState {
    pub valence: f32,
    pub arousal: f32,
    pub social_energy: f32,
    pub curiosity: f32,
}

impl Default for AffectState {
    fn default() -> Self {
        Self {
            valence: 0.0,
            arousal: 0.0,
            social_energy: 1.0,
            curiosity: 0.5,
        }
    }
}

impl AffectState {
    pub fn validate(self) -> Result<(), PlannerInputValidationError> {
        if !self.valence.is_finite()
            || !self.arousal.is_finite()
            || !self.social_energy.is_finite()
            || !self.curiosity.is_finite()
        {
            return Err(PlannerInputValidationError::NonFiniteAffect);
        }
        if !(-1.0..=1.0).contains(&self.valence)
            || !(-1.0..=1.0).contains(&self.arousal)
            || !(0.0..=1.0).contains(&self.social_energy)
            || !(0.0..=1.0).contains(&self.curiosity)
        {
            return Err(PlannerInputValidationError::AffectOutOfRange);
        }
        Ok(())
    }
}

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

/// Optional semantic evidence supplied by a host that already performed
/// message understanding. The values are fixed-size and platform-neutral;
/// Core never calls another model to populate them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InteractionCues {
    /// User sentiment valence in `[-1, 1]`.
    pub sentiment_valence: f32,
    /// User sentiment activation in `[-1, 1]`.
    pub sentiment_arousal: f32,
    /// Confidence for the sentiment fields in `[0, 1]`.
    pub sentiment_confidence: f32,
    /// Strength of explicit gratitude directed at the agent in `[0, 1]`.
    pub gratitude_strength: f32,
}

impl Default for InteractionCues {
    fn default() -> Self {
        Self {
            sentiment_valence: 0.0,
            sentiment_arousal: 0.0,
            sentiment_confidence: 0.0,
            gratitude_strength: 0.0,
        }
    }
}

impl InteractionCues {
    pub fn validate(self) -> Result<(), InteractionCueValidationError> {
        for (field, value) in [
            ("sentiment_valence", self.sentiment_valence),
            ("sentiment_arousal", self.sentiment_arousal),
            ("sentiment_confidence", self.sentiment_confidence),
            ("gratitude_strength", self.gratitude_strength),
        ] {
            if !value.is_finite() {
                return Err(InteractionCueValidationError::NonFinite { field });
            }
        }
        for (field, value) in [
            ("sentiment_valence", self.sentiment_valence),
            ("sentiment_arousal", self.sentiment_arousal),
        ] {
            if !(-1.0..=1.0).contains(&value) {
                return Err(InteractionCueValidationError::OutOfRange { field });
            }
        }
        for (field, value) in [
            ("sentiment_confidence", self.sentiment_confidence),
            ("gratitude_strength", self.gratitude_strength),
        ] {
            if !(0.0..=1.0).contains(&value) {
                return Err(InteractionCueValidationError::OutOfRange { field });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InteractionCueValidationError {
    #[error("interaction cue `{field}` must be finite")]
    NonFinite { field: &'static str },
    #[error("interaction cue `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
}

/// A deterministic, platform-neutral state transition for one attended
/// message. These are deliberately slow contextual signals, not sentiment
/// analysis: richer semantic cues can be added by a host without making Core
/// invoke another model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InteractionStateEvolution {
    pub affect: AffectState,
    pub relation: RelationState,
}

/// Evolve the sender-scoped affect and relation state from the message's own
/// structural signals. The transition scans at most a bounded prefix of the
/// message and never accepts a relation belonging to another person.
///
/// This is the structural half of a turn; the semantic half is
/// [`apply_interaction_cues`]. Hosts apply both once per understood message.
#[must_use]
pub fn evolve_interaction_state(
    message: &MessageReceivedEvent,
    relation: Option<RelationState>,
    affect: AffectState,
) -> InteractionStateEvolution {
    evolve_interaction_state_inner(message, relation, affect)
}

/// Apply semantic evidence after the structural message event has already
/// been observed. This lets a host project the result of an existing
/// understanding pass without counting the same interaction twice.
pub fn apply_interaction_cues(
    person_id: PersonId,
    relation: Option<RelationState>,
    affect: AffectState,
    cues: InteractionCues,
) -> Result<InteractionStateEvolution, InteractionCueValidationError> {
    cues.validate()?;
    let relation = relation
        .filter(|state| state.person_id == person_id && state.validate().is_ok())
        .unwrap_or_else(|| RelationState::new(person_id));
    let affect = AffectTransition::default().evolve(affect, &[AffectInfluence::Cues(cues)]);

    // **这条通道只改情绪，不改关系。** `affect` 是小时级的当下状态，由这一轮
    // 语义理解直接写；而 `relation` 的五个维度各自只有一个写者，由宿主的两条
    // 通道负责（见 `relation_evidence_nudge`）：
    //
    // - `familiarity` / `comfort`：回合收尾的整行回写（结构演化，本文件的
    //   `evolve_interaction_state_inner`）。
    // - `tension` / `affinity` / `trust`：相处证据的 delta 通道。
    //
    // 为什么把关系挡在这条通道之外：回合收尾写回的是**回合开始时的快照**。历史上
    // 它同时携带 tension，于是在回合进行中到账的相处证据会被旧快照覆盖
    // （2026-09-14 实测：证据写 0.0256、回合收尾写回 0）。同一个坑对 affinity /
    // trust 一样成立，所以三者一起交给 delta 通道，整行回写不再写它们。
    //
    // 善意因此仍然会让关系变好：`gratitude_strength` 由宿主折算成一条正向
    // evidence 送进 delta 通道（`relation_evidence_nudge`），字段本身留在
    // `InteractionCues` 里没有变，只是换了落库的那条路。

    Ok(InteractionStateEvolution { affect, relation })
}

/// Structural evolution only: it reads the message's own deterministic shape
/// (conversation kind, whether it answers her, length, punctuation) and never
/// the semantic cues. Cue-driven affect lives in [`apply_interaction_cues`],
/// which the host applies once per understanding pass.
fn evolve_interaction_state_inner(
    message: &MessageReceivedEvent,
    relation: Option<RelationState>,
    affect: AffectState,
) -> InteractionStateEvolution {
    let mut relation = relation
        .filter(|state| state.person_id == message.sender && state.validate().is_ok())
        .unwrap_or_else(|| RelationState::new(message.sender));

    let base_familiarity = match message.conversation_kind {
        ConversationKind::Direct => 0.012,
        ConversationKind::Group => 0.005,
        ConversationKind::System => 0.0,
    };
    let familiarity_rate = base_familiarity
        + if message.replies_to_agent { 0.004 } else { 0.0 }
        + if message.addressed_to_agent {
            0.002
        } else {
            0.0
        }
        + if message.explicit_request { 0.002 } else { 0.0 };
    relation.familiarity =
        (relation.familiarity + familiarity_rate * (1.0 - relation.familiarity)).clamp(-1.0, 1.0);

    let comfort_target = if message.stop_requested {
        -0.3
    } else if message.replies_to_agent {
        0.22
    } else if message.conversation_kind == ConversationKind::Direct {
        0.12
    } else if message.addressed_to_agent {
        0.05
    } else {
        relation.comfort
    };
    relation.comfort = blend_bounded(
        relation.comfort,
        comfort_target,
        if message.stop_requested { 0.08 } else { 0.025 },
        -1.0,
        1.0,
    );
    // 结构演化只碰 familiarity（这次互动本身让她更熟悉对方）与 comfort（这次互动
    // 的相处口径）。tension / affinity / trust 由证据 delta 通道独占：回合收尾写回的
    // 是回合开始时的快照，它一旦也写这三列，就会覆盖掉回合进行中到账的证据。

    // 没有语义 cues 时，情绪只被结构信号往基线拉。语义那部分由
    // `apply_interaction_cues` 在同一次理解里补上，两边各写一次，不重复计入。
    let affect = AffectTransition::default().evolve(affect, &[AffectInfluence::Message(message)]);

    InteractionStateEvolution { affect, relation }
}

/// Apply elapsed-time affect drift without consulting a clock. A host chooses
/// the elapsed duration, while Core owns the stable equilibrium and rates.
#[must_use]
pub fn drift_affect_state(state: AffectState, elapsed: Duration) -> AffectState {
    drift_affect_state_with(state, elapsed, AffectTuning::default())
}

/// 情绪时间演化的参数表。
///
/// 它把此前直接写在 [`drift_affect_state`] 函数体里的那几个 `12.0 * 60.0 * 60.0`
/// 搬出来，给了名字与口径——**数值一个都没改**，改的只是它们现在可以被宿主
/// 覆盖、可以被单测直接读到。
///
/// 为什么要按维度分开：价键与唤醒度是分钟/小时级的当下状态，社交电量是半天级的
/// 储备，好奇是接近一天的性格倾向。合用一个半衰期会让"刚被夸"和"今天精神好"
/// 以同样的速度消失。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AffectTuning {
    /// 价键回到平衡点（中性）的半衰期。
    pub valence_half_life: Duration,
    /// 唤醒度回落的半衰期。
    pub arousal_half_life: Duration,
    /// 社交电量恢复的半衰期。
    pub social_energy_half_life: Duration,
    /// 好奇回到基线性格水平的半衰期。
    pub curiosity_half_life: Duration,
    /// 价键的平衡点（中性）。
    pub valence_equilibrium: f32,
    /// 唤醒度的平衡点（平静）。
    pub arousal_equilibrium: f32,
    /// 社交电量的平衡点（休息够了）。
    pub social_energy_equilibrium: f32,
    /// 好奇的平衡点（性格基线）。
    pub curiosity_equilibrium: f32,
}

impl Default for AffectTuning {
    /// 默认值 = 2026-09 之前写在 [`drift_affect_state`] 里的那几个常量。
    /// **改这里等于改行为。**
    fn default() -> Self {
        Self {
            valence_half_life: Duration::from_secs(12 * 60 * 60),
            arousal_half_life: Duration::from_secs(2 * 60 * 60),
            social_energy_half_life: Duration::from_secs(6 * 60 * 60),
            curiosity_half_life: Duration::from_secs(24 * 60 * 60),
            valence_equilibrium: 0.0,
            arousal_equilibrium: 0.0,
            social_energy_equilibrium: 1.0,
            curiosity_equilibrium: 0.5,
        }
    }
}

impl AffectTuning {
    pub fn validate(self) -> Result<(), AffectTuningError> {
        for (field, value) in [
            ("valence_half_life", self.valence_half_life),
            ("arousal_half_life", self.arousal_half_life),
            ("social_energy_half_life", self.social_energy_half_life),
            ("curiosity_half_life", self.curiosity_half_life),
        ] {
            if value.is_zero() {
                return Err(AffectTuningError::ZeroHalfLife { field });
            }
        }
        for (field, value) in [
            ("valence_equilibrium", self.valence_equilibrium),
            ("arousal_equilibrium", self.arousal_equilibrium),
        ] {
            if !value.is_finite() || !(-1.0..=1.0).contains(&value) {
                return Err(AffectTuningError::OutOfRange { field });
            }
        }
        for (field, value) in [
            ("social_energy_equilibrium", self.social_energy_equilibrium),
            ("curiosity_equilibrium", self.curiosity_equilibrium),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(AffectTuningError::OutOfRange { field });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AffectTuningError {
    #[error("affect half-life `{field}` must be greater than zero")]
    ZeroHalfLife { field: &'static str },
    #[error("affect equilibrium `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
}

/// [`drift_affect_state`] 的可配置版本。
#[must_use]
pub fn drift_affect_state_with(
    state: AffectState,
    elapsed: Duration,
    tuning: AffectTuning,
) -> AffectState {
    AffectTransition {
        equilibrium: tuning,
        ..AffectTransition::default()
    }
    .evolve(state, &[AffectInfluence::Elapsed(elapsed)])
}

/// 漂移的**死区**：流逝时间短于它的，一律当作没有流逝。
///
/// 挡的是两样东西：时钟回拨/抖动，以及"刚写过又读一次"造成的无谓漂移。
///
/// 与 [`relation_half_lives`] 同一条原则——**读路径与持久化路径必须是同一个数**。
/// 关系行的那些 SQL 在自己的 UPDATE 里也要落漂移，如果它写死 `INTERVAL '60 seconds'`
/// 而这里改成别的值，两条路的漂移会在这一档上悄悄分叉：库里已经衰减了一点，读出来
/// 又按另一条死区算一次（审计 A11）。所以适配器要么绑定这个常量，要么别在 SQL 里
/// 自己算漂移。
pub const MINIMUM_DRIFT: Duration = Duration::from_secs(60);

/// 一次情绪演化的**动因**。
///
/// **所有会改变她情绪的东西都从这里进，没有第二个写者。** 在这之前有五个地方
/// 各自改 `AffectState`：回合结构、语义 cues、时间漂移、预测误差、模型提议——
/// 于是"她为什么是这个心情"永远要翻五处代码，而且每一处的写法都不一样
/// （有的是混合、有的是增量、有的是整行覆盖）。
///
/// 每一项都是**评价（appraisal）而不是增量**：调用方说"发生了什么"，由
/// [`AffectTransition::evolve`] 说"这让她变成什么样"。所以
/// `PredictionError → valence -= 0.3` 这种写法在类型上就写不出来。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AffectInfluence<'a> {
    /// 时间流逝。
    Elapsed(Duration),
    /// 一条入站消息的结构信号（长短、标点、私聊还是群聊、有没有要求她停）。
    Message(&'a crate::MessageReceivedEvent),
    /// 宿主那一次语义理解的结果。
    Cues(InteractionCues),
    /// 现实与预期的差，以及这件事**关于谁**。
    ///
    /// 关系要一起带进来，因为同一记落空对不同的人不是同一件事——被一个她在意的
    /// 人放鸽子，和一条无关的工具超时，不该产生同样的情绪。
    PredictionMiss {
        error: &'a crate::PredictionError,
        relationship: Option<RelationState>,
    },
    /// 她自己（模型）提出的更新。
    ///
    /// 它**不是**"把情绪设成这个值"，而是一次有界的靠拢：模型提的是意图，
    /// 落到状态上仍然走同一个混合公式，于是它和别的动因是相加关系，
    /// 而不是"后者盖前者"。
    Deliberate(AffectState),
}

/// 预测误差那一支的判据。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PredictionMissTuning {
    /// 落空把她往那个方向推多远（`valence` 的上限）。
    pub valence_gain: f32,
    /// 落空把唤醒度抬高多少。
    pub arousal_gain: f32,
    /// 她**已经**在那一边时，同样的落空还要打多少折。
    ///
    /// 0.7 的口径：已经很难过的时候，再一记坏消息只落到三成——不是因为她不在意，
    /// 而是同一侧的感受会钝。反向的一记（在她难过时来一件好事）**不打折**：
    /// 那是转向，不是叠加。
    pub same_side_saturation: f32,
    /// 关系要紧程度对落空幅度的加权上限。
    ///
    /// 相关的人（熟悉的、在意的、信任的）身上的落空可以放大到
    /// `1 + relationship_gain` 倍；陌生人的落空按原样。
    pub relationship_gain: f32,
}

impl Default for PredictionMissTuning {
    fn default() -> Self {
        Self {
            valence_gain: 0.3,
            arousal_gain: 0.25,
            same_side_saturation: 0.7,
            relationship_gain: 0.5,
        }
    }
}

/// 情绪演化的**唯一入口**。
///
/// ```text
/// Prediction → Reality → PredictionError → StateUpdate → FuturePrediction
/// ```
///
/// 顺序就是 [`AffectTransition::evolve`] 里 influence 的应用顺序；调用方给一串
/// 动因，得到下一个状态。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AffectTransition {
    /// 各维度的平衡点与半衰期（时间这一支用它）。
    pub equilibrium: AffectTuning,
    pub prediction_miss: PredictionMissTuning,
    /// 模型提议的靠拢速率。
    pub deliberate_rate: f32,
}

impl Default for AffectTransition {
    fn default() -> Self {
        Self {
            equilibrium: AffectTuning::default(),
            prediction_miss: PredictionMissTuning::default(),
            deliberate_rate: 0.35,
        }
    }
}

impl AffectTransition {
    pub fn validate(self) -> Result<(), AffectTuningError> {
        self.equilibrium.validate()?;
        for (field, value) in [
            ("prediction_valence_gain", self.prediction_miss.valence_gain),
            ("prediction_arousal_gain", self.prediction_miss.arousal_gain),
            (
                "same_side_saturation",
                self.prediction_miss.same_side_saturation,
            ),
            ("relationship_gain", self.prediction_miss.relationship_gain),
            ("deliberate_rate", self.deliberate_rate),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(AffectTuningError::OutOfRange { field });
            }
        }
        Ok(())
    }

    /// 把一串动因按顺序作用到当前状态上。
    #[must_use]
    pub fn evolve(self, state: AffectState, influences: &[AffectInfluence<'_>]) -> AffectState {
        let mut state = if state.validate().is_ok() {
            state
        } else {
            AffectState::default()
        };
        for influence in influences {
            state = self.apply(state, *influence);
        }
        state
    }

    fn apply(self, state: AffectState, influence: AffectInfluence<'_>) -> AffectState {
        match influence {
            AffectInfluence::Elapsed(elapsed) => self.apply_elapsed(state, elapsed),
            AffectInfluence::Message(message) => self.apply_message(state, message),
            AffectInfluence::Cues(cues) => self.apply_cues(state, cues),
            AffectInfluence::PredictionMiss {
                error,
                relationship,
            } => self.apply_prediction_miss(state, error, relationship),
            AffectInfluence::Deliberate(proposed) => {
                if proposed.validate().is_err() {
                    return state;
                }
                let rate = self.deliberate_rate.clamp(0.0, 1.0);
                AffectState {
                    valence: blend_bounded(state.valence, proposed.valence, rate, -1.0, 1.0),
                    arousal: blend_bounded(state.arousal, proposed.arousal, rate, -1.0, 1.0),
                    social_energy: blend_bounded(
                        state.social_energy,
                        proposed.social_energy,
                        rate,
                        0.0,
                        1.0,
                    ),
                    curiosity: blend_bounded(state.curiosity, proposed.curiosity, rate, 0.0, 1.0),
                }
            }
        }
    }

    /// 现实与预期的那一记差——**大小由当前状态决定，不由一个常数决定**。
    ///
    /// 三件事一起决定它有多重：
    ///
    /// 1. `error.magnitude` 里已经含了她**原本有多确定**（20% 把握与 95% 把握
    ///    的落空不是同一件事）；
    /// 2. 这件事关于谁——她在意的人身上的落空更重；
    /// 3. 她**此刻**在哪一边——已经在负侧时，再一记负向的只落到三成。
    fn apply_prediction_miss(
        self,
        state: AffectState,
        error: &crate::PredictionError,
        relationship: Option<RelationState>,
    ) -> AffectState {
        let tuning = self.prediction_miss;
        let magnitude = error.magnitude.clamp(0.0, 1.0);
        if magnitude <= 0.0 {
            return state;
        }
        let closeness = relationship.map_or(0.0, |relation| {
            ((relation.familiarity.max(0.0) + relation.affinity.max(0.0) + relation.trust.max(0.0))
                / 3.0)
                .clamp(0.0, 1.0)
        });
        let weighted = (magnitude * (1.0 + tuning.relationship_gain * closeness)).min(1.0);
        let direction = error.direction.clamp(-1.0, 1.0);
        // 同侧饱和：她已经在那个方向时，同样的消息只落到剩下的那部分。
        let already_there = (state.valence * direction).max(0.0);
        let headroom = 1.0 - tuning.same_side_saturation * already_there;
        let headroom = headroom.clamp(0.0, 1.0);
        AffectState {
            valence: (state.valence + direction * weighted * headroom * tuning.valence_gain)
                .clamp(-1.0, 1.0),
            arousal: (state.arousal + weighted * headroom * tuning.arousal_gain).clamp(-1.0, 1.0),
            social_energy: state.social_energy,
            curiosity: state.curiosity,
        }
    }

    /// 时间这一支：每一维朝各自的平衡点按各自的半衰期回去。
    fn apply_elapsed(self, mut state: AffectState, elapsed: Duration) -> AffectState {
        let tuning = self.equilibrium;
        state.valence = decay_toward(
            state.valence,
            tuning.valence_equilibrium,
            elapsed,
            tuning.valence_half_life.as_secs_f64(),
            -1.0,
            1.0,
        );
        state.arousal = decay_toward(
            state.arousal,
            tuning.arousal_equilibrium,
            elapsed,
            tuning.arousal_half_life.as_secs_f64(),
            -1.0,
            1.0,
        );
        state.social_energy = decay_toward(
            state.social_energy,
            tuning.social_energy_equilibrium,
            elapsed,
            tuning.social_energy_half_life.as_secs_f64(),
            0.0,
            1.0,
        );
        state.curiosity = decay_toward(
            state.curiosity,
            tuning.curiosity_equilibrium,
            elapsed,
            tuning.curiosity_half_life.as_secs_f64(),
            0.0,
            1.0,
        );
        state
    }

    fn apply_cues(self, mut affect: AffectState, cues: InteractionCues) -> AffectState {
        let gratitude = cues.gratitude_strength;
        if gratitude > 0.0 {
            affect.social_energy = blend_bounded(
                affect.social_energy,
                (affect.social_energy + 0.04 * gratitude).clamp(0.0, 1.0),
                0.04,
                0.0,
                1.0,
            );
        }
        let confidence = cues.sentiment_confidence;
        let valence_rate = 0.075 * confidence + 0.03 * gratitude;
        if valence_rate > 0.0 {
            let target = (cues.sentiment_valence * confidence + 0.25 * gratitude).clamp(-1.0, 1.0);
            affect.valence = blend_bounded(affect.valence, target, valence_rate, -1.0, 1.0);
        }
        if confidence > 0.0 {
            affect.arousal = blend_bounded(
                affect.arousal,
                cues.sentiment_arousal,
                0.12 * confidence,
                -1.0,
                1.0,
            );
        }
        affect
    }

    fn apply_message(
        self,
        mut affect: AffectState,
        message: &crate::MessageReceivedEvent,
    ) -> AffectState {
        let structural = structural_message_signals(message);
        affect.valence = blend_bounded(affect.valence, 0.0, 0.025, -1.0, 1.0);
        affect.arousal = blend_bounded(affect.arousal, structural.arousal_target, 0.12, -1.0, 1.0);
        affect.social_energy = blend_bounded(
            affect.social_energy,
            structural.social_energy_target,
            0.04,
            0.0,
            1.0,
        );
        affect.curiosity = blend_bounded(
            affect.curiosity,
            structural.curiosity_target,
            0.08,
            0.0,
            1.0,
        );
        affect
    }
}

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

impl Default for RelationConfidenceTuning {
    fn default() -> Self {
        Self { max_damping: 0.6 }
    }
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

fn blend_bounded(current: f32, target: f32, rate: f32, minimum: f32, maximum: f32) -> f32 {
    (current + (target - current) * rate).clamp(minimum, maximum)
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

fn decay_toward(
    current: f32,
    target: f32,
    elapsed: Duration,
    half_life_seconds: f64,
    minimum: f32,
    maximum: f32,
) -> f32 {
    let retention = exponential_retention(elapsed, half_life_seconds);
    (f64::from(target) + (f64::from(current) - f64::from(target)) * retention)
        .clamp(f64::from(minimum), f64::from(maximum)) as f32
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
    /// 边界、忌讳、长期要求）。见 [`MemoryQuery::profile`]。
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
    /// Core 已经判过的那件事：**她要开口**，以及开口要满足什么约束。
    ///
    /// 这个字段是"Core 决定是否表达、模型只决定如何表达"的落点。它出现时，
    /// `None` 那一侧已经不存在了——Core 不会带着一个"也许别说"的问题去找模型；
    /// 判 Silence 或 Wait 的那一轮根本不会走到这里（见 [`crate::ExpressionDecision`]）。
    ///
    /// **绑定是单向的**：这个字段缺席等价于"模型不会被调用"，是硬保证；而它
    /// 出现**不**要求模型必须产出表达——模型返回空计划是允许的，只是会被记成
    /// [`crate::ExecutiveReasonTag::ExpressionDropped`]。完整的口径见
    /// [`crate::ExpressionBrief`] 的文档。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<crate::ExpressionBrief>,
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
            expression: None,
            encoding: None,
            activated_open_loops: Vec::new(),
            self_assessment: None,
            tool_reliability: Vec::new(),
            world_confidence: Vec::new(),
            prediction_errors: Vec::new(),
            effect_ceiling: crate::EffectScope::default(),
        }
    }

    /// Attaches the brief Core already decided on (see [`Self::expression`]).
    #[must_use]
    pub fn with_expression(mut self, expression: crate::ExpressionBrief) -> Self {
        self.expression = Some(expression);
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
    CreateOpenLoop {
        draft: OpenLoopDraft,
    },
    /// 起一个目标。
    StartGoal {
        draft: GoalDraft,
    },
    /// 取消一个目标。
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
        for update in &self.state_updates {
            update.validate()?;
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

pub type ModelBackendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<PlannerOutput, ModelBackendError>> + Send + 'a>>;

/// Platform-neutral model boundary.  An implementation may use a local
/// model, a remote service, or a deterministic policy engine.  It receives
/// typed Core data and returns a declarative plan only.
pub trait ModelBackend: Send + Sync {
    /// Produces one declarative plan.  Backends that use a different
    /// vocabulary can implement [`Self::complete`] instead; the default
    /// methods keep both names available without coupling Core to a vendor.
    fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
        Box::pin(async { Err(ModelBackendError::Unavailable) })
    }

    fn complete<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
        self.plan(input)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelBackendError {
    #[error("model backend is unavailable")]
    Unavailable,
    #[error("model backend returned an invalid plan: {reason}")]
    InvalidPlan { reason: String },
    #[error("model backend failed: {message}")]
    Failed { message: String, retryable: bool },
}

impl ModelBackendError {
    #[must_use]
    pub fn failed(message: impl Into<String>, retryable: bool) -> Self {
        Self::Failed {
            message: message.into(),
            retryable,
        }
    }
}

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
        input
            .validate(self.max_trace_depth)
            .map_err(PlannerError::InvalidInput)?;
        let output = self
            .model
            .complete(input)
            .await
            .map_err(PlannerError::Model)?;
        output.validate().map_err(PlannerError::InvalidOutput)?;
        Ok(output)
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
    use crate::event::{EventPriority, EventScope};
    use chrono::Utc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// "该不该给她一句话"这张表归 Core：判据全部来自事件自己的字段。
    ///
    /// 以前它整个写在 QQ 宿主里，于是第二条宿主必须重写一遍——漏掉旁听那一条她会对每条群消息
    /// 都回话；漏掉"点了名要回"，她想了一轮却一句话不说。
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
