//! 情绪：一个慢变量，以及它随时间与动因怎么走。
//!
//! v2 的认知状态层聚合里的一格（`cognitive_state { affect · relation · … }`）。
//! 它此前住在 `executive/plan.rs`——那是规划器碰巧需要它，不是它属于规划器。
//!
//! 三条边界写在这里：
//! 1. **演化只有一个入口**（[`AffectTransition`]）：动因相加、有界靠拢，谁都不能整行覆盖；
//! 2. **漂移的死区**（[`MINIMUM_DRIFT`]）：流逝时间短于它的一律当作没流逝；
//! 3. **误差不是全局扣分器**：域内解释那一闸在 [`crate::StateInput::PredictionMiss`] 那边。

use crate::executive::plan::PlannerInputValidationError;
use crate::executive::plan::{exponential_retention, structural_message_signals};
use crate::perception::intent::InteractionCues;
use crate::state::relation::{RelationState, blend_bounded};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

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
    /// **账本里积压的未消化误差**（不是某一条落空）。
    ///
    /// 与 [`Self::PredictionMiss`] 的区别是这一格的全部意义：那一条有落点（关于谁）、
    /// 有方向（比预期好还是差）、还要过域内解释的闸门；这一格是账本聚合出来的**总量读数**
    /// （跨域、跨作用域、按时间衰减），既不知道关于谁，也没有方向——所以它只做一件事：
    /// 积压高到门槛之上时，她整体上更不安一点（效价略降、唤醒略升），**关系一个字都不动**。
    ///
    /// 门槛写在 [`UnsettledPressureTuning::onset`]：门槛之下一个字段都不碰，所以
    /// "一条预期落空"那种平常情况不会被这里再改一遍。
    UnsettledPressure { pressure: f32 },
    /// 她自己（模型）提出的更新。
    ///
    /// 它**不是**"把情绪设成这个值"，而是一次有界的靠拢：模型提的是意图，
    /// 落到状态上仍然走同一个混合公式，于是它和别的动因是相加关系，
    /// 而不是"后者盖前者"。
    Deliberate(AffectState),
}

/// 积压未消化误差的参数表（P6 追加的那条规则）。
///
/// 这一格的**重复计口径**写在 `onset` 上：门槛之下一个字段都不动。具体重叠有多少也写清楚：
/// `PredictionMiss` 只对**社交域且有落点**的落空改情绪，而压力账本聚合的是**全部域与作用域**，
/// 所以两者只在"社交域落空"上有交集——门槛就是那层保护，不让平常的一两条落空被算两遍。
///
/// 数值不追求心理学精确，只要求次序说得通：积压越多越不安，但她已经很低落时同样的积压
/// 只落到剩下的那部分（`same_side_saturation`）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UnsettledPressureTuning {
    /// 门槛：账本压力低于它的，一个字段都不动。
    pub onset: f32,
    /// 越过门槛之后，效价往下压多少（越大越明显）。
    pub valence_gain: f32,
    /// 越过门槛之后，唤醒往上抬多少。
    pub arousal_gain: f32,
    /// 同侧饱和：她已经越低落，同样的积压只落到剩下的那部分。
    pub same_side_saturation: f32,
}

impl Default for UnsettledPressureTuning {
    fn default() -> Self {
        Self {
            onset: 0.45,
            valence_gain: 0.05,
            arousal_gain: 0.06,
            same_side_saturation: 0.5,
        }
    }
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
    pub unsettled_pressure: UnsettledPressureTuning,
    /// 模型提议的靠拢速率。
    pub deliberate_rate: f32,
}

impl Default for AffectTransition {
    fn default() -> Self {
        Self {
            equilibrium: AffectTuning::default(),
            prediction_miss: PredictionMissTuning::default(),
            unsettled_pressure: UnsettledPressureTuning::default(),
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
            ("pressure_onset", self.unsettled_pressure.onset),
            (
                "pressure_valence_gain",
                self.unsettled_pressure.valence_gain,
            ),
            (
                "pressure_arousal_gain",
                self.unsettled_pressure.arousal_gain,
            ),
            (
                "pressure_same_side_saturation",
                self.unsettled_pressure.same_side_saturation,
            ),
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
            AffectInfluence::UnsettledPressure { pressure } => {
                self.apply_unsettled_pressure(state, pressure)
            }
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

    /// 积压的未消化误差落到情绪上：越过门槛之后，效价往下、唤醒往上。
    ///
    /// **不改关系**：积压读数没有落点（不知道关于谁），硬塞给某个人就是编。
    fn apply_unsettled_pressure(self, state: AffectState, pressure: f32) -> AffectState {
        let tuning = self.unsettled_pressure;
        if !pressure.is_finite() {
            return state;
        }
        let span = (1.0 - tuning.onset).max(f32::EPSILON);
        let excess = ((pressure.clamp(0.0, 1.0) - tuning.onset) / span).clamp(0.0, 1.0);
        if excess <= 0.0 {
            return state;
        }
        // 同侧饱和：她已经在负侧时，同样的积压只落到剩下的那部分。
        let headroom =
            (1.0 - tuning.same_side_saturation * (-state.valence).max(0.0)).clamp(0.0, 1.0);
        AffectState {
            valence: (state.valence - excess * headroom * tuning.valence_gain).clamp(-1.0, 1.0),
            arousal: (state.arousal + excess * headroom * tuning.arousal_gain).clamp(-1.0, 1.0),
            social_energy: state.social_energy,
            curiosity: state.curiosity,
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

pub(crate) fn decay_toward(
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
