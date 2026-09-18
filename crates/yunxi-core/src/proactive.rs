//! Platform-neutral proactive motives and reach-out intent.
//!
//! This module decides whether Yunxi has a grounded reason to reach out. It
//! deliberately knows nothing about delivery channels, platform identifiers,
//! rate-limit storage, or concrete side effects.
//!
//! # 它和 `expression.rs` 的分工
//!
//! 两条路问的是同一个问题——**她现在要不要开口**——而在此之前它们是两套各算
//! 各的实现：本模块有自己的 `raw` 打分公式，`expression.rs` 有 `ExpressionWeights`。
//! 于是"她主动找人的门槛"和"她回话的门槛"可以调出互相矛盾的组合。
//!
//! 现在分工是：
//!
//! - **本模块**保留"她手上有没有**有据可依**的理由"这件事——五条动机的门限与
//!   候选筛选（`ProactiveTuning`，宿主从配置折进来）；以及宿主自己的三道闸门
//!   （全局冷却、当日配额、负载）。
//! - **`expression.rs`** 负责把那些理由折成**同一套** `ExpressionDrive`，用同一张
//!   权重表聚合成冲动，用同一套风险与阈值判定。
//!
//! 所以 [`ProactiveOpportunity::salience`] 现在是冲动本身（`impulse × 100`），
//! 与入站那条路的刻度一致；`ProactiveContext::minimum_salience` 仍然是宿主的那把
//! 尺子，只是它现在量的是同一件东西。

use crate::expression::{InitiativeSignals, PersonalityFactors};
use crate::planner::AffectState;
use crate::{MessageContent, OpenLoopId, PersonId};
use chrono::Utc;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

pub const MAX_PROACTIVE_CANDIDATES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveMotive {
    FollowUp,
    CheckIn,
    Share,
    React,
    Curiosity,
}

impl ProactiveMotive {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowUp => "follow_up",
            Self::CheckIn => "check_in",
            Self::Share => "share",
            Self::React => "react",
            Self::Curiosity => "curiosity",
        }
    }

    /// 限频账本里给这个动机用的稳定序号（键形如 `proactive:motive:<id>`）。
    ///
    /// 从 1 开始（0 留空，免得与"全局作用域"的编号习惯混起来）。宿主用它给某个动机
    /// 记独立配额，比如"因好奇开口不超过当日总量的一半"。
    ///
    /// **改序号等于把历史拆成两段**，所以它和 [`Self::as_str`] 一样是对外契约。
    #[must_use]
    pub const fn ledger_id(self) -> i64 {
        match self {
            Self::FollowUp => 1,
            Self::CheckIn => 2,
            Self::Share => 3,
            Self::React => 4,
            Self::Curiosity => 5,
        }
    }
}

impl fmt::Display for ProactiveMotive {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ProactiveMotive {
    type Err = ProactiveValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "follow_up" => Ok(Self::FollowUp),
            "check_in" => Ok(Self::CheckIn),
            "share" => Ok(Self::Share),
            "react" => Ok(Self::React),
            "curiosity" => Ok(Self::Curiosity),
            _ => Err(ProactiveValidationError::UnknownMotive {
                value: value.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProactiveContext {
    social_energy: u8,
    system_load: u8,
    minimum_salience: u8,
    global_cooldown_active: bool,
    global_daily_limit_reached: bool,
}

impl ProactiveContext {
    pub fn new(
        social_energy: u8,
        system_load: u8,
        minimum_salience: u8,
    ) -> Result<Self, ProactiveValidationError> {
        validate_score("social_energy", social_energy)?;
        validate_score("system_load", system_load)?;
        validate_score("minimum_salience", minimum_salience)?;
        Ok(Self {
            social_energy,
            system_load,
            minimum_salience,
            global_cooldown_active: false,
            global_daily_limit_reached: false,
        })
    }

    #[must_use]
    pub const fn with_global_suppression(
        mut self,
        cooldown_active: bool,
        daily_limit_reached: bool,
    ) -> Self {
        self.global_cooldown_active = cooldown_active;
        self.global_daily_limit_reached = daily_limit_reached;
        self
    }

    #[must_use]
    pub const fn social_energy(self) -> u8 {
        self.social_energy
    }

    #[must_use]
    pub const fn system_load(self) -> u8 {
        self.system_load
    }

    #[must_use]
    pub const fn minimum_salience(self) -> u8 {
        self.minimum_salience
    }

    /// 宿主那本**全局**账说"她刚开过口"。它按部署记，不按人记——与 Executive
    /// 按作用域记的那本是两本账，但说的是同一件事，所以在判定里并进同一层裁决。
    #[must_use]
    pub const fn global_cooldown_active(self) -> bool {
        self.global_cooldown_active
    }

    /// 宿主那本全局账说"当天的主动总量已经用完"。
    #[must_use]
    pub const fn global_daily_limit_reached(self) -> bool {
        self.global_daily_limit_reached
    }
}

impl<'de> Deserialize<'de> for ProactiveContext {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            social_energy: u8,
            system_load: u8,
            minimum_salience: u8,
            global_cooldown_active: bool,
            global_daily_limit_reached: bool,
        }
        let wire = Wire::deserialize(deserializer)?;
        ProactiveContext::new(wire.social_energy, wire.system_load, wire.minimum_salience)
            .map(|context| {
                context.with_global_suppression(
                    wire.global_cooldown_active,
                    wire.global_daily_limit_reached,
                )
            })
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProspectiveSignal {
    open_loop_id: OpenLoopId,
    salience: u8,
    due: bool,
}

impl ProspectiveSignal {
    pub fn new(
        open_loop_id: OpenLoopId,
        salience: u8,
        due: bool,
    ) -> Result<Self, ProactiveValidationError> {
        validate_score("open_loop_salience", salience)?;
        Ok(Self {
            open_loop_id,
            salience,
            due,
        })
    }

    #[must_use]
    pub const fn open_loop_id(self) -> OpenLoopId {
        self.open_loop_id
    }

    #[must_use]
    pub const fn salience(self) -> u8 {
        self.salience
    }

    #[must_use]
    pub const fn due(self) -> bool {
        self.due
    }
}

impl<'de> Deserialize<'de> for ProspectiveSignal {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            open_loop_id: OpenLoopId,
            salience: u8,
            due: bool,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::new(wire.open_loop_id, wire.salience, wire.due).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProactiveCandidate {
    person_id: PersonId,
    familiarity: u8,
    curiosity: u8,
    memory_salience: u8,
    recent_event_salience: u8,
    wellbeing_salience: u8,
    idle_hours: u16,
    prospective: Option<ProspectiveSignal>,
    delivery_available: bool,
}

impl ProactiveCandidate {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        person_id: PersonId,
        familiarity: u8,
        curiosity: u8,
        memory_salience: u8,
        recent_event_salience: u8,
        idle_hours: u16,
    ) -> Result<Self, ProactiveValidationError> {
        for (field, value) in [
            ("familiarity", familiarity),
            ("curiosity", curiosity),
            ("memory_salience", memory_salience),
            ("recent_event_salience", recent_event_salience),
        ] {
            validate_score(field, value)?;
        }
        Ok(Self {
            person_id,
            familiarity,
            curiosity,
            memory_salience,
            recent_event_salience,
            wellbeing_salience: 0,
            idle_hours,
            prospective: None,
            delivery_available: true,
        })
    }

    #[must_use]
    pub const fn with_prospective_signal(mut self, signal: Option<ProspectiveSignal>) -> Self {
        self.prospective = signal;
        self
    }

    pub fn with_wellbeing_salience(
        mut self,
        salience: u8,
    ) -> Result<Self, ProactiveValidationError> {
        validate_score("wellbeing_salience", salience)?;
        self.wellbeing_salience = salience;
        Ok(self)
    }

    #[must_use]
    pub const fn with_availability(mut self, delivery_available: bool) -> Self {
        self.delivery_available = delivery_available;
        self
    }

    #[must_use]
    pub const fn person_id(self) -> PersonId {
        self.person_id
    }

    #[must_use]
    pub const fn familiarity(self) -> u8 {
        self.familiarity
    }

    #[must_use]
    pub const fn curiosity(self) -> u8 {
        self.curiosity
    }

    #[must_use]
    pub const fn memory_salience(self) -> u8 {
        self.memory_salience
    }

    #[must_use]
    pub const fn recent_event_salience(self) -> u8 {
        self.recent_event_salience
    }

    #[must_use]
    pub const fn wellbeing_salience(self) -> u8 {
        self.wellbeing_salience
    }

    #[must_use]
    pub const fn idle_hours(self) -> u16 {
        self.idle_hours
    }

    /// 他这个落点此刻可达吗。`false` = 结构上就送不出去（宿主说的），
    /// 不是"她不想送"。
    #[must_use]
    pub const fn delivery_available(self) -> bool {
        self.delivery_available
    }
}

impl<'de> Deserialize<'de> for ProactiveCandidate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            person_id: PersonId,
            familiarity: u8,
            curiosity: u8,
            memory_salience: u8,
            recent_event_salience: u8,
            wellbeing_salience: u8,
            idle_hours: u16,
            prospective: Option<ProspectiveSignal>,
            delivery_available: bool,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::new(
            wire.person_id,
            wire.familiarity,
            wire.curiosity,
            wire.memory_salience,
            wire.recent_event_salience,
            wire.idle_hours,
        )
        .and_then(|candidate| candidate.with_wellbeing_salience(wire.wellbeing_salience))
        .map(|candidate| {
            candidate
                .with_prospective_signal(wire.prospective)
                .with_availability(wire.delivery_available)
        })
        .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProactiveOpportunity {
    person_id: PersonId,
    motive: ProactiveMotive,
    salience: u8,
    source_open_loop_id: Option<OpenLoopId>,
}

impl ProactiveOpportunity {
    pub fn new(
        person_id: PersonId,
        motive: ProactiveMotive,
        salience: u8,
        source_open_loop_id: Option<OpenLoopId>,
    ) -> Result<Self, ProactiveValidationError> {
        validate_score("salience", salience)?;
        Ok(Self {
            person_id,
            motive,
            salience,
            source_open_loop_id,
        })
    }

    #[must_use]
    pub const fn person_id(self) -> PersonId {
        self.person_id
    }

    #[must_use]
    pub const fn motive(self) -> ProactiveMotive {
        self.motive
    }

    #[must_use]
    pub const fn salience(self) -> u8 {
        self.salience
    }

    #[must_use]
    pub const fn source_open_loop_id(self) -> Option<OpenLoopId> {
        self.source_open_loop_id
    }
}

impl<'de> Deserialize<'de> for ProactiveOpportunity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            person_id: PersonId,
            motive: ProactiveMotive,
            salience: u8,
            source_open_loop_id: Option<OpenLoopId>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::new(
            wire.person_id,
            wire.motive,
            wire.salience,
            wire.source_open_loop_id,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// 旧判定的两种结局：开口，或者沉默。
///
/// **沉默的理由用的是表达那套词汇**（[`crate::ExpressionSilenceReason`]）：
/// 两套沉默词汇合并之后，"她为什么没开口"只有一个答案，不再取决于问的是哪条路
/// （映射表见 `ExpressionSilenceReason` 的文档）。
///
/// 它连同 [`ProactiveSystem::decide_with_state`] 一起，只服务于那条**还没并进回合**
/// 的旧判定（宿主侧的最后一个调用者已在 commit 2 消失，只剩测试在问它）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveDecision {
    ReachOut(ProactiveOpportunity),
    Silent(crate::ExpressionSilenceReason),
}

/// 主动开口判定里"她自己那一半"的状态。
///
/// **它和入站那条路读的是同一批东西**：此刻的情绪、稳定的人格倾向、她对这个人的
/// 关系、手上没做完的事、没结算的预期、刚被现实打脸留下的压力、以及她自己的念头。
/// 在此之前，这条路上的后五项在 Core 里恒为空——宿主手里只有候选和它自己的几个
/// 读数，于是"她心里正压着事"对她主不主动开口完全没有影响。
///
/// 这些字段**由 Runtime 填**（见 [`crate::CognitiveRuntime::decide_initiative`]），
/// 宿主只负责把候选端过来。`Default` 是给测试与"没有运行时状态"的宿主用的，
/// 生产路径不再经过它。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct InitiativeContext<'a> {
    /// 她此刻的情绪。默认值是中性的——但没有情绪信息时判定照样成立。
    pub affect: AffectState,
    /// 她稳定的人格倾向；`None` = 没有自模型。
    pub personality: Option<PersonalityFactors>,
    /// 她对自己判断力的把握（由 [`crate::CalibrationLedger`] 算出来）。
    /// 默认"不做判断"，不影响判定。
    pub self_assurance: crate::SelfAssessment,
    /// 她与这个人的关系。
    pub relation: Option<crate::planner::RelationState>,
    /// 这个人名下正被激活的未结之事（见 [`crate::activate_open_loops`]）。
    pub activations: &'a [crate::OpenLoopActivation],
    /// 这个人名下没做完的目标。
    pub goals: &'a [crate::Goal],
    /// 这个人名下没结算的预期条数与具体所指。
    pub pending_expectations: usize,
    pub pending_expectation_ids: &'a [crate::ExpectationId],
    /// 这个作用域里尚未消退的预测误差压力。
    pub prediction_pressure: f32,
    /// 她此刻那些念头折出来的压力（见 [`crate::thought::expression_pressure`]）。
    pub thought_pressure: f32,
}

/// **一次主动开口判定的完整输入**（宿主 → Runtime）。
///
/// 宿主能提供的是"谁值得被找"这件事的宿主侧事实：候选（关系等级、好奇、记忆与
/// 近期事件的显著度、闲了多久）与它自己的三道闸门（全局冷却、当日配额、负载），
/// 加上判据表。**她自己的状态不在这个结构里**——那是 Runtime 的事，由
/// [`crate::CognitiveRuntime::decide_initiative`] 从真实状态里取。
#[derive(Debug, Clone, PartialEq)]
pub struct InitiativeRequest {
    /// 落点。一次判定只针对一个人：动作、关系、未结之事都挂在他名下。
    pub person_id: crate::PersonId,
    /// 宿主的三道闸门与它自己的读数。
    pub context: ProactiveContext,
    /// 这个人的候选信号。
    pub candidate: ProactiveCandidate,
    /// 判据表（宿主从配置折进来）。
    pub tuning: ProactiveTuning,
}

impl InitiativeRequest {
    #[must_use]
    pub const fn new(
        person_id: crate::PersonId,
        context: ProactiveContext,
        candidate: ProactiveCandidate,
        tuning: ProactiveTuning,
    ) -> Self {
        Self {
            person_id,
            context,
            candidate,
            tuning,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ProactiveSystem;

impl ProactiveSystem {
    /// 用宿主给定的判据表**和**她自己的状态判定。
    ///
    /// **这是主动开口唯一的判定入口。** 以前还有两个"用默认状态"的便利版本，
    /// 而生产路径走的正是它们：同一张表达权重表取的是 `with_defaults()`，情绪、
    /// 人格、关系、未结之事、预期压力全是默认值——于是"她主动找人的门槛"与
    /// "她回话的门槛"名义上共用一套判据，实际上量的是两个不同的东西。
    /// 现在 Runtime 拿自己的表达系统与真实状态调这一个入口（见
    /// [`crate::CognitiveRuntime::decide_initiative`]）。
    ///
    /// `expression` 与 `state` 就是入站那条路用的同一套东西：同一个
    /// [`crate::CognitiveParameters`]、同一张 [`crate::ExpressionWeights`]、同一组
    /// 风险与阈值，再加上她此刻的情绪与稳定人格倾向。所以"她主动找人的门槛"和
    /// "她回话的门槛"从今以后是同一个答案。
    pub fn decide_with_state(
        &self,
        context: ProactiveContext,
        candidates: &[ProactiveCandidate],
        tuning: ProactiveTuning,
        expression: &crate::ExpressionSystem,
        state: InitiativeContext<'_>,
        policy: crate::executive::ExpressionPolicy,
    ) -> Result<ProactiveDecision, ProactiveValidationError> {
        tuning.validate()?;
        if candidates.len() > MAX_PROACTIVE_CANDIDATES {
            return Err(ProactiveValidationError::TooManyCandidates {
                length: candidates.len(),
                maximum: MAX_PROACTIVE_CANDIDATES,
            });
        }
        let mut people = HashSet::with_capacity(candidates.len());
        for candidate in candidates {
            if !people.insert(candidate.person_id) {
                return Err(ProactiveValidationError::DuplicateCandidate {
                    person_id: candidate.person_id,
                });
            }
        }

        // ---- 宿主自己的三道闸门。它们是"这一轮由谁处理"，不是"她想不想说"。 ----
        if context.global_cooldown_active {
            return Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::AlreadyExpressed,
            ));
        }
        if context.global_daily_limit_reached {
            return Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::DailyLimitReached,
            ));
        }
        if context.social_energy < 30 {
            return Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::LowSocialEnergy,
            ));
        }
        if context.system_load >= 90 {
            return Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::SystemBusy,
            ));
        }

        // 宿主的 `social_energy` 是"她今天还剩多少社交电量"，表达判定读的是
        // `affect.social_energy`——同一个量，接上它才不会出现"上面按 70 判闸门、
        // 下面按满格 100 算冲动"这种两套账。
        let affect = AffectState {
            social_energy: f32::from(context.social_energy) / 100.0,
            ..state.affect
        };
        let now = Utc::now();
        let mut best: Option<ProactiveOpportunity> = None;
        let mut best_rejection: Option<(u8, crate::ExpressionSilenceReason)> = None;
        let mut eligible_count = 0;
        // **候选只回答"有没有落点"。** 冷却与配额不在这里判：它们是"她最近说过
        // 几次"，而这件事的账本在 Executive（按作用域记）与宿主（全局账）。候选中
        // 曾经有两个这样的字段，但生产的 setter 一次都没被调用过——判断"谁被冷却
        // 挡了"因此永远为假，而真正的闸门发生在更早的宿主调度里。
        for candidate in candidates
            .iter()
            .filter(|candidate| candidate.delivery_available)
        {
            eligible_count += 1;
            let Some((motive, grounding, source_open_loop_id)) = grounding_of(*candidate, tuning)
            else {
                continue;
            };
            let signals = initiative_signals(
                *candidate,
                grounding,
                motive,
                crate::SpeakTarget::Person(candidate.person_id),
                context.minimum_salience(),
            )?;
            // **同一套冲动、同一张权重表、同一组阈值、同一份政策。**
            // **政策先裁，判定后判**：主动开口这条路上，"有没有落点 / 负载高不高"
            // 是政策的事，与"她有多想说"分开。冷却与配额由宿主在更早处挡掉
            // （见 `decide_with_state` 开头那一段闸门）。
            //
            // 政策由调用方给：以前这里是 `ExpressionPolicy::default()`——一份**没被
            // 配置过**的政策，于是 `[executive]` 里调的那些数对主动开口完全无效。
            let verdict = policy.evaluate(&crate::ExpressionRequest {
                addressed: false,
                urgency: 0.0,
                deliverable: candidate.delivery_available,
                system_load: Some(context.system_load()),
            });
            let assessment = expression.assess(
                &crate::ExpressionInput {
                    source: crate::ExpressionSource::Initiative(&signals),
                    affect,
                    personality: state.personality,
                    self_assurance: state.self_assurance,
                    // 这五项现在是**真值**：Runtime 在判定之前把它们从自己的状态
                    // 与端口里取出来（见 [`crate::CognitiveRuntime::decide_initiative`]）。
                    relation: state.relation,
                    activations: state.activations,
                    goals: state.goals,
                    pending_expectations: state.pending_expectations,
                    pending_expectation_ids: state.pending_expectation_ids,
                    // 主动开口这条路上没有"当前会话"：落点是一个人，不是一段对话
                    // （发起之后落在哪个会话由动作自己决定）。
                    conversation: None,
                    prediction_pressure: state.prediction_pressure,
                    thought_pressure: state.thought_pressure,
                    now,
                },
                verdict,
            );
            let impulse = assessment.impulse().strength();
            let salience = (impulse * 100.0).round().clamp(0.0, 100.0) as u8;
            match assessment.decision() {
                crate::ExpressionDecision::Speak => {
                    let opportunity = ProactiveOpportunity {
                        person_id: candidate.person_id,
                        motive,
                        salience,
                        source_open_loop_id,
                    };
                    if best.is_none_or(|current| {
                        opportunity.salience > current.salience
                            || (opportunity.salience == current.salience
                                && opportunity.person_id < current.person_id)
                    }) {
                        best = Some(opportunity);
                    }
                }
                crate::ExpressionDecision::Silence(silence) => {
                    // 判定已经用的是合并后的词汇：这里不再"翻译"，只把
                    // `Wait`（下一支）之外的那些原样带出去。
                    let reason = silence.reason();
                    if best_rejection.is_none_or(|(current, _)| salience > current) {
                        best_rejection = Some((salience, reason));
                    }
                }
                crate::ExpressionDecision::Wait(_) => {
                    if best_rejection.is_none_or(|(current, _)| salience > current) {
                        best_rejection =
                            Some((salience, crate::ExpressionSilenceReason::NotTheRightMoment));
                    }
                }
            }
        }
        let Some(best) = best else {
            return Ok(ProactiveDecision::Silent(best_rejection.map_or_else(
                || {
                    if eligible_count == 0 {
                        crate::ExpressionSilenceReason::NoDeliverableTarget
                    } else {
                        crate::ExpressionSilenceReason::NoGroundedSignal
                    }
                },
                |(_, reason)| reason,
            )));
        };
        if best.salience < context.minimum_salience {
            return Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::NoImpulse,
            ));
        }
        Ok(ProactiveDecision::ReachOut(best))
    }
}

/// 一个动机的判据：信号到 `salience` 才算这条理由成立；成立后按 `divisor` 折成信号分。
///
/// 门限与权重都是**可配置的**（由宿主折进 [`ProactiveTuning`]）——它们决定"什么样的
/// 状态值得主动开口"，是产品判断，不该埋在代码常量里。默认值只是把它们从常量搬到
/// 配置的起点，不是推荐值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotiveCriterion {
    salience: u8,
    divisor: u16,
}

impl MotiveCriterion {
    #[must_use]
    pub const fn new(salience: u8, divisor: u16) -> Self {
        Self { salience, divisor }
    }

    #[must_use]
    pub const fn salience(self) -> u8 {
        self.salience
    }

    #[must_use]
    pub const fn divisor(self) -> u16 {
        self.divisor
    }
}

/// "主动关心一下"（[`ProactiveMotive::CheckIn`]）的判据：**关系多近 × 多久没私下说话**。
///
/// # 为什么它单独一张表
///
/// [`ProactiveTuning::check_in`] 管的是"多少 salience 才算够"（门槛与折算），
/// 这里管的是"salience 从哪来"。两者分开是因为它们回答两个问题：前者是判定口径，
/// 后者是**读数的来源规则**。
///
/// # 为什么规则在 Core、读数在宿主
///
/// "熟人久了没说话就问候一声"是产品口径，换一个宿主不该换一套算法；而"多久没说话"
/// 和"关系多近"是宿主手里的两个读数（`last_private_interaction` 与关系档）。
/// 所以 Core 给规则、宿主给读数——与 [`ProactiveTuning`] 同一条分工。
///
/// # 为什么是**相乘**
///
/// 两个维度各自为 0 时结果必须是 0：对刚认识的人（熟悉度低于门槛）突然问候是骚扰
/// 不是关心；刚聊过（时间低于门槛）也没什么可关心的。相乘天然满足这条，相加不满足
/// ——相加会让"非常亲近但刚聊过"也攒出分数来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckInTuning {
    /// 熟悉度低于它的人**一律不主动关心**（`0..=100`）。
    pub familiarity_floor: u8,
    /// 多久没私下说话才算"有点久了"，单位小时。
    pub idle_floor_hours: u16,
    /// 从 `idle_floor_hours` 起再多久升到满格，单位小时。`0` 视为 1。
    pub idle_span_hours: u16,
}

impl Default for CheckInTuning {
    /// 口径：**熟人（熟悉度 ≥ 30）隔两天起算，最多再攒一周到满格。**
    ///
    /// 配合默认的 `check_in = MotiveCriterion::new(60, 3)`（门槛 60）：一个熟悉度
    /// 满格的人要约 6 天没私下说话才会真的触发一次问候；熟悉度 65 的人要约 9 天。
    /// 两个数字都是"别把人烦到"的方向偏保守——这条入口的代价是不请自来。
    fn default() -> Self {
        Self {
            familiarity_floor: 30,
            idle_floor_hours: 48,
            idle_span_hours: 168,
        }
    }
}

impl CheckInTuning {
    /// 判据表自检：越界的门槛会让这一支**恒不触发或恒触发**，而运行时看不出来。
    pub fn validate(self) -> Result<(), ProactiveValidationError> {
        if self.familiarity_floor > 100 {
            return Err(ProactiveValidationError::ScoreOutOfRange {
                field: "familiarity_floor",
                value: self.familiarity_floor,
            });
        }
        if self.idle_floor_hours > 0
            && self
                .idle_floor_hours
                .checked_add(self.idle_span_hours.max(1))
                .is_none()
        {
            return Err(ProactiveValidationError::TuningTooLarge {
                field: "idle_span_hours",
                value: self.idle_span_hours,
            });
        }
        Ok(())
    }

    /// 折出"该关心一下了"的 salience（`0..=100`）。纯函数、无 I/O。
    ///
    /// 任一维不到门槛就是 `0`；过了门槛之后两维各自线性归一，再相乘折回 `0..=100`。
    #[must_use]
    pub fn salience(self, familiarity: u8, idle_hours: u16) -> u8 {
        if familiarity < self.familiarity_floor
            || familiarity > 100
            || idle_hours < self.idle_floor_hours
        {
            return 0;
        }
        // 时间那一维：从门槛到"门槛 + span"升到满格。
        let overdue = u32::from(idle_hours - self.idle_floor_hours);
        let span = u32::from(self.idle_span_hours.max(1));
        let time = (overdue * 100 / span).min(100);
        // 亲近那一维：从门槛到 100 升到满格。
        let climb = u32::from(familiarity - self.familiarity_floor);
        let room = u32::from(100u8.saturating_sub(self.familiarity_floor)).max(1);
        let closeness = (climb * 100 / room).min(100);
        u8::try_from(time * closeness / 100).unwrap_or(100)
    }
}

/// 主动打分的判据表。
///
/// 抽成纯数据是为了让"阈值只有一个答案（配置）"和"打分可以脱离配置被单测"同时成立：
/// 宿主把配置折成它传进来，Core 自己不读配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProactiveTuning {
    follow_up: MotiveCriterion,
    follow_up_base: u16,
    check_in: MotiveCriterion,
    react: MotiveCriterion,
    share: MotiveCriterion,
    curiosity: MotiveCriterion,
}

impl Default for ProactiveTuning {
    /// 默认值 = 2026-09-16 之前写死在 打分表（本模块的打分实现） 里的那几个常量（跟进 80/10
    /// 基数 35、关怀 60/3、回应 75/4、分享 50/4、好奇 75/10）。所以这只是搬家，
    /// 不是改行为；改这里的默认值等于改行为。
    fn default() -> Self {
        Self {
            follow_up: MotiveCriterion::new(80, 10),
            follow_up_base: 35,
            check_in: MotiveCriterion::new(60, 3),
            react: MotiveCriterion::new(75, 4),
            share: MotiveCriterion::new(50, 4),
            curiosity: MotiveCriterion::new(75, 10),
        }
    }
}

impl ProactiveTuning {
    #[must_use]
    pub const fn new(
        follow_up: MotiveCriterion,
        follow_up_base: u16,
        check_in: MotiveCriterion,
        react: MotiveCriterion,
        share: MotiveCriterion,
        curiosity: MotiveCriterion,
    ) -> Self {
        Self {
            follow_up,
            follow_up_base,
            check_in,
            react,
            share,
            curiosity,
        }
    }

    #[must_use]
    pub const fn follow_up(self) -> MotiveCriterion {
        self.follow_up
    }

    #[must_use]
    pub const fn follow_up_base(self) -> u16 {
        self.follow_up_base
    }

    #[must_use]
    pub const fn check_in(self) -> MotiveCriterion {
        self.check_in
    }

    #[must_use]
    pub const fn react(self) -> MotiveCriterion {
        self.react
    }

    #[must_use]
    pub const fn share(self) -> MotiveCriterion {
        self.share
    }

    #[must_use]
    pub const fn curiosity(self) -> MotiveCriterion {
        self.curiosity
    }

    /// 判据表自检。
    ///
    /// `divisor = 0` 会让打分除零（那是崩溃而不是"不开口"），门限越界会让这一支永远
    /// 或从不成立——两者都是"配错了但运行时看不出来"的那类错误，所以在判定入口就拒。
    pub fn validate(self) -> Result<(), ProactiveValidationError> {
        for (field, criterion) in [
            ("follow_up", self.follow_up),
            ("check_in", self.check_in),
            ("react", self.react),
            ("share", self.share),
            ("curiosity", self.curiosity),
        ] {
            validate_score(field, criterion.salience)?;
            if criterion.divisor == 0 {
                return Err(ProactiveValidationError::ZeroDivisor { field });
            }
        }
        if self.follow_up_base > 100 {
            return Err(ProactiveValidationError::TuningTooLarge {
                field: "follow_up_base",
                value: self.follow_up_base,
            });
        }
        Ok(())
    }
}

/// "有**任何一条**成立的理由"本身值多少分量（0..=100 刻度）。
///
/// 它对应旧 `score_candidate` 里那个 `grounding_score = 20`，数值原样保留——
/// 没有它，"闲了很久的熟人 + 一条刚够门槛的理由"会整体落到宿主那把尺子之下，
/// 主动接触会明显变少。搬过来时它从"加 20 分"变成"相关性里的一截"，
/// 但表达的是同一件事：**有据可依是有价值的，哪怕理由本身很轻。**
const GROUNDING_BASE: u16 = 20;

/// 从候选里找出**理由**：哪一条动机成立、它有多强、挂着哪件未结之事。
///
/// "有据可依"是这里的判断——光"好奇"不算理由，必须同时有记忆或近期事件做锚点
/// （2026-09-16 用户口径 3）。**不要为了让好奇更容易触发把那个前置删掉。**
fn grounding_of(
    candidate: ProactiveCandidate,
    tuning: ProactiveTuning,
) -> Option<(ProactiveMotive, f32, Option<OpenLoopId>)> {
    // 每条动机的"分量"都是它自己那个信号归一化到 0..=1——base 与 divisor 仍然
    // 来自宿主的配置（`bot.conf.toml`），语义没变：跟进分 = base + 显著度/divisor。
    if let Some(prospective) = candidate.prospective
        && (prospective.due || prospective.salience >= tuning.follow_up.salience)
    {
        let score =
            tuning.follow_up_base + u16::from(prospective.salience) / tuning.follow_up.divisor;
        return Some((
            ProactiveMotive::FollowUp,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
            Some(prospective.open_loop_id),
        ));
    }
    if candidate.wellbeing_salience >= tuning.check_in.salience {
        let score = u16::from(candidate.wellbeing_salience) / tuning.check_in.divisor;
        return Some((
            ProactiveMotive::CheckIn,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
            None,
        ));
    }
    if candidate.recent_event_salience >= tuning.react.salience {
        let score = u16::from(candidate.recent_event_salience) / tuning.react.divisor;
        return Some((
            ProactiveMotive::React,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
            None,
        ));
    }
    if candidate.memory_salience >= tuning.share.salience {
        let score = u16::from(candidate.memory_salience) / tuning.share.divisor;
        return Some((
            ProactiveMotive::Share,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
            None,
        ));
    }
    if candidate.curiosity >= tuning.curiosity.salience
        && (candidate.memory_salience > 0 || candidate.recent_event_salience > 0)
    {
        // 好奇是**最低优先级**：前面任何一条理由成立时都不会走到这里，所以它不会在
        // "选哪个理由"上挤掉跟进/关怀。它唯一可能挤占的是当日总预算，那由宿主侧的
        // 好奇子配额管（见 `proactive_chat`）。
        let score = (u16::from(candidate.curiosity) + u16::from(candidate.memory_salience))
            / tuning.curiosity.divisor;
        return Some((
            ProactiveMotive::Curiosity,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
            None,
        ));
    }
    None
}

/// 把一个候选折成 [`InitiativeSignals`]，交给 `expression.rs` 用**同一套**冲动判。
///
/// 映射的原则是**每个候选信号只用一次、且各得其所**：
///
/// | 候选 / 上下文 | 冲动因子 |
/// |---|---|
/// | `social_energy`、`familiarity` | `social_need` |
/// | `idle_hours` | `social_need`（闲得越久越需要一次连接）|
/// | `curiosity` | `curiosity` |
/// | 动机分（base + 显著度 / divisor）| `relevance`（"有据可依"）|
/// | `prospective`、`wellbeing`、`memory`、`recent_event` 取最大 | `unresolved` |
/// | `familiarity` | 社交风险里的陌生感（反过来）|
///
/// 这正是新旧刻度能对齐的原因：候选里的每一个信号都进了六个因子里的某一个，
/// 于是冲动落在与 `ProactiveContext::minimum_salience` 相同的量级上。
fn initiative_signals(
    candidate: ProactiveCandidate,
    grounding: f32,
    motive: ProactiveMotive,
    target: crate::SpeakTarget,
    minimum_salience: u8,
) -> Result<InitiativeSignals, ProactiveValidationError> {
    let initiative_motive = match motive {
        ProactiveMotive::FollowUp => crate::ExpressionMotive::FollowUp,
        ProactiveMotive::CheckIn => crate::ExpressionMotive::CheckIn,
        ProactiveMotive::Share => crate::ExpressionMotive::Share,
        ProactiveMotive::React => crate::ExpressionMotive::React,
        ProactiveMotive::Curiosity => crate::ExpressionMotive::Curiosity,
    };
    let unit = |value: u8| f32::from(value) / 100.0;
    // "还有下文的事"取最强的那个来源：一件到点的未结之事、一个放不下的人、
    // 一条记得住的锚点、一件刚发生的事——它们是同一种东西的四种形态。
    let unresolved = unit(candidate.prospective.map_or(0, |signal| signal.salience))
        .max(unit(candidate.wellbeing_salience))
        .max(unit(candidate.memory_salience))
        .max(unit(candidate.recent_event_salience))
        .clamp(0.0, 1.0);
    InitiativeSignals::new(
        grounding,
        unresolved,
        unit(candidate.curiosity),
        unit(candidate.familiarity),
        (f32::from(candidate.idle_hours) / 72.0).clamp(0.0, 1.0),
        // 候选本身不带会话类型：宿主那边的"公开场合"由它自己的投递面决定，
        // 所以这里按私聊算（保守的那一侧是"更不容易开口"，不是反过来）。
        false,
        target,
        initiative_motive,
        // 宿主那把尺子由调用方给（见 `project_initiative`）：判定拿它跟冲动比，
        // 宿主自己不再拿它做第二次判定。
        minimum_salience,
        // 主动开口那条路上"想说的那句话"由拿到机会之后那一步组织；这里给一句
        // 能落进未结之事的最小描述，而不是替它编内容。
        initiative_motive.as_str(),
    )
    .map_err(|_| ProactiveValidationError::ScoreOutOfRange {
        field: "grounding",
        value: 0,
    })
}

/// **这个候选有没有有据可依的理由，是哪一条。**
///
/// 纯投影：只回答"哪条动机成立"，**不判定要不要开口**（那是表达判定的事）。
/// 宿主用它做两件事，两件都只跟"理由"有关：被自己的闸门拦下时补算归属
/// （`proactive_blocked_*` 那几个指标键要按动机分），以及"因好奇开口"的子配额
/// （配额是按动机分的，而动机只有算完才知道）。
#[must_use]
pub fn project_motive(
    candidate: ProactiveCandidate,
    tuning: ProactiveTuning,
) -> Option<ProactiveMotive> {
    grounding_of(candidate, tuning).map(|(motive, _, _)| motive)
}

/// **主动开口那一轮的表达判定输入。**
///
/// 宿主把候选端过来，这一步把它折成表达判定认得的信号——"她有没有理由"是这一步的
/// 判断（五条动机的门限，见 [`grounding_of`]），"要不要开口"不是。
///
/// `target` 是这次开口的落点：会话里的续聊落在会话上，主动找某个人落在人上。
/// `minimum_salience` 是宿主那把尺子（见 [`crate::InitiativeSignals`]）。
///
/// 返回 `Ok(None)` = 这个候选名下**没有任何一条动机成立**，调用方据此报
/// [`crate::ExpressionSilenceReason::NoGroundedSignal`]，而不是编一份冲动出来。
pub fn project_initiative(
    candidate: ProactiveCandidate,
    tuning: ProactiveTuning,
    target: crate::SpeakTarget,
    minimum_salience: u8,
) -> Result<Option<InitiativeSignals>, ProactiveValidationError> {
    tuning.validate()?;
    let Some((motive, grounding, _open_loop)) = grounding_of(candidate, tuning) else {
        return Ok(None);
    };
    initiative_signals(candidate, grounding, motive, target, minimum_salience).map(Some)
}

impl ProactiveValidationError {
    /// 出错的那个字段（判据表以外的错误没有字段可指，给 `"tuning"`）。
    ///
    /// 存在的理由：有的调用方只能放 `&'static str`（事件的校验错误是 `Copy` 的，
    /// 不能带 `String`），而"哪个字段配错了"恰恰是排查时唯一要看的东西。
    #[must_use]
    pub const fn tuning_field(&self) -> &'static str {
        match self {
            Self::ScoreOutOfRange { field, .. }
            | Self::ZeroDivisor { field }
            | Self::TuningTooLarge { field, .. } => field,
            _ => "tuning",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProactiveValidationError {
    #[error("unknown proactive motive `{value}`")]
    UnknownMotive { value: String },
    #[error("proactive score `{field}` is {value}, above maximum 100")]
    ScoreOutOfRange { field: &'static str, value: u8 },
    #[error("proactive tuning `{field}` divisor must be positive")]
    ZeroDivisor { field: &'static str },
    #[error("proactive tuning `{field}` is {value}, above maximum 100")]
    TuningTooLarge { field: &'static str, value: u16 },
    #[error("proactive candidate count {length} is above maximum {maximum}")]
    TooManyCandidates { length: usize, maximum: usize },
    #[error("proactive candidate for {person_id} is duplicated")]
    DuplicateCandidate { person_id: PersonId },
    #[error("a speech-only medium cannot carry this content")]
    SpeechOnlyMediumRequiresSpeech,
}

/// 只能承载说话的媒介不许带"说不出来"的内容。
///
/// 抽成共享函数是因为它有两道门要守：`SpeakAction::validate`（Core 自己构造时）
/// 和动作反序列化（宿主收到的就是动作）。各写一份的话，从动作那头进来的非语音内容
/// 会绕过检查，"打电话顺便发表情"就变成一通沉默的电话。
///
/// 判据全部来自**宿主声明的属性**，Core 不认识任何具体媒介或具体内容形态：
///
/// - 媒介侧："这个媒介只能出声"（[`crate::SpeakMedium::is_speech_only`]）；
/// - 内容侧：这条内容带的形态有没有声明自己**也说得出来**
///   （[`crate::HostForm::speech_compatible`]）。
///
/// 所以宿主新增一个只能出声的媒介、或一个新的内容形态时，这条规则自动覆盖它，不必改
/// Core（台账 §1.2）。附件是平台无关的形状，照旧按"有没有带图"判。
pub fn validate_speak_medium(
    medium: &crate::SpeakMedium,
    message: &MessageContent,
) -> Result<(), ProactiveValidationError> {
    let carries_unspeakable_form = message.form().is_some_and(|form| !form.speech_compatible());
    if medium.is_speech_only() && (!message.attachments().is_empty() || carries_unspeakable_form) {
        return Err(ProactiveValidationError::SpeechOnlyMediumRequiresSpeech);
    }
    Ok(())
}

fn validate_score(field: &'static str, value: u8) -> Result<(), ProactiveValidationError> {
    if value > 100 {
        return Err(ProactiveValidationError::ScoreOutOfRange { field, value });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// **"关心一下"的读数只有两个维度都过门槛才攒得出来。**
    ///
    /// 它相乘而不是相加，正是为了这一条：相加会让"非常亲近但刚聊过"也攒出分数，
    /// 而对刚认识的人突然问候是骚扰不是关心。
    #[test]
    fn check_in_salience_needs_both_closeness_and_time() {
        let tuning = CheckInTuning::default();
        assert_eq!(
            tuning.salience(tuning.familiarity_floor - 1, u16::MAX),
            0,
            "不熟的人再久没聊也不主动关心"
        );
        assert_eq!(
            tuning.salience(100, tuning.idle_floor_hours - 1),
            0,
            "刚聊过就没什么可关心的"
        );
        assert_eq!(
            tuning.salience(100, tuning.idle_floor_hours),
            0,
            "恰好到门槛算是刚开始计时"
        );

        // 单调：同一份亲近度下，越久没聊越大（直到封顶）。
        let mut previous = 0;
        for hour in (tuning.idle_floor_hours..=(tuning.idle_floor_hours + 400)).step_by(24) {
            let current = tuning.salience(100, hour);
            assert!(current >= previous, "越久没聊不该反而更低：{hour}h");
            previous = current;
        }
        assert_eq!(
            tuning.salience(100, tuning.idle_floor_hours + tuning.idle_span_hours),
            100,
            "最亲近的人攒满一周就该满格"
        );
        // 同一份时间下，越亲近越大。
        let hour = tuning.idle_floor_hours + tuning.idle_span_hours;
        assert!(tuning.salience(100, hour) > tuning.salience(60, hour));

        // 与判定口径接上：满格读数必须真的够得着 `check_in` 的门槛，
        // 否则这套折算是自说自话。
        let criterion = ProactiveTuning::default().check_in();
        assert!(
            tuning.salience(100, hour) >= criterion.salience(),
            "最该问候的情形必须真的触发 CheckIn"
        );
    }

    #[test]
    fn check_in_tuning_rejects_an_impossible_floor() {
        assert!(
            CheckInTuning {
                familiarity_floor: 101,
                ..CheckInTuning::default()
            }
            .validate()
            .is_err()
        );
        assert!(CheckInTuning::default().validate().is_ok());
    }

    use super::*;

    /// 用例走**与生产同一个入口**：`decide_with_state`。
    ///
    /// 判据表与表达系统用默认值、她自己的状态留空——这几个用例问的是策略本身
    /// （候选筛选、宿主闸门、门槛），不是"她的状态怎么进来"。后者由
    /// `runtime::tests` 里那条端到端用例回答。
    fn decide(
        context: ProactiveContext,
        candidates: &[ProactiveCandidate],
    ) -> Result<ProactiveDecision, ProactiveValidationError> {
        ProactiveSystem.decide_with_state(
            context,
            candidates,
            ProactiveTuning::default(),
            &crate::ExpressionSystem::with_defaults(),
            InitiativeContext::default(),
            crate::executive::ExpressionPolicy::standard(),
        )
    }

    /// 这一轮她为什么没开口（开口时为 `None`）。
    fn silence_reason(
        context: ProactiveContext,
        candidates: &[ProactiveCandidate],
    ) -> Option<crate::ExpressionSilenceReason> {
        match decide(context, candidates).expect("valid decision") {
            ProactiveDecision::Silent(reason) => Some(reason),
            ProactiveDecision::ReachOut(opportunity) => {
                panic!("这一组用例都该是沉默的，却给出了机会：{opportunity:?}")
            }
        }
    }

    /// **两套沉默词汇合并了，而且每一行都落在对的那个词上。**
    ///
    /// 合并的判据是"同一个意思只允许有一个变体"（映射表写在
    /// [`crate::ExpressionSilenceReason`] 的文档里）。这条把需要"翻译"的那几行逐行
    /// 钉住：翻译写错不会报错、也不会让任何东西崩，只会让"她为什么没开口"换一种
    /// 说法——而那种漂移正是这次合并要消除的东西。合并之前它们各自有一套词汇，
    /// 所以这一格此前**没有网可挂**。
    #[test]
    fn proactive_silences_all_land_on_the_expression_vocabulary() {
        use crate::ExpressionSilenceReason as Reason;
        let person = PersonId::new();

        // 宿主那本全局账说的"她刚开过口 / 今天的量用完了"，与 Executive 按作用域
        // 说的同一件事共用同一个词。
        assert_eq!(
            silence_reason(
                context().with_global_suppression(true, false),
                &[candidate(person)]
            ),
            Some(Reason::AlreadyExpressed)
        );
        assert_eq!(
            silence_reason(
                context().with_global_suppression(false, true),
                &[candidate(person)]
            ),
            Some(Reason::DailyLimitReached)
        );
        // "机器忙"与"她累"是两条不同的话，不许共用一个词。
        assert_eq!(
            silence_reason(
                ProactiveContext::new(100, 95, 0).expect("valid context"),
                &[candidate(person)]
            ),
            Some(Reason::SystemBusy)
        );
        assert_eq!(
            silence_reason(
                ProactiveContext::new(10, 0, 0).expect("valid context"),
                &[candidate(person)]
            ),
            Some(Reason::LowSocialEnergy)
        );
        // 不可达的落点 ⇒ "没有可投递的落点"（不是"她不想说"）。
        assert_eq!(
            silence_reason(context(), &[candidate(person).with_availability(false)]),
            Some(Reason::NoDeliverableTarget)
        );
        // 有人可找、但没有一条理由成立 ⇒ 与"冲动不够"分开的那一个词。
        assert_eq!(
            silence_reason(
                context(),
                &[ProactiveCandidate::new(person, 100, 100, 0, 0, 72).expect("valid candidate")]
            ),
            Some(Reason::NoGroundedSignal)
        );
    }

    /// 门槛用**宿主线上真正用的那个数**（`plugins/model` 的 `MINIMUM_SALIENCE`），
    /// 否则这一组测试量的是一把不存在的尺子。
    fn context() -> ProactiveContext {
        ProactiveContext::new(70, 10, 38).expect("valid context")
    }

    fn candidate(person_id: PersonId) -> ProactiveCandidate {
        ProactiveCandidate::new(person_id, 70, 60, 60, 30, 24).expect("valid candidate")
    }

    /// **两条表达路径共用一套冲动、一张权重表、一组阈值。**
    ///
    /// 这条测试就是 #1 那个架构问题的度量：在这之前它们是两套各算各的实现
    /// （本文件的 `raw` 公式 vs `expression.rs` 的 `ExpressionWeights`），
    /// 所以"调一处权重同时影响两条路"这件事根本写不出来。
    #[test]
    fn both_expression_paths_read_the_same_drive_weights() {
        let tuning = ProactiveTuning::default();
        let candidate =
            ProactiveCandidate::new(PersonId::new(), 70, 60, 60, 30, 24).expect("valid");

        // 把"未闭合"那一项加重（其余等量减掉，保持归一）。
        let unresolved_heavy = crate::ExpressionWeights {
            social_need: 0.14,
            curiosity: 0.08,
            emotional_pressure: 0.12,
            relevance: 0.20,
            unresolved: 0.40,
            expected_value: 0.06,
        };
        let parameters = |weights| crate::CognitiveParameters {
            drive_weights: weights,
            ..crate::CognitiveParameters::default()
        };

        let initiative_salience = |weights| -> u8 {
            let expression =
                crate::ExpressionSystem::new(parameters(weights)).expect("valid parameters");
            match ProactiveSystem
                .decide_with_state(
                    context(),
                    &[candidate],
                    tuning,
                    &expression,
                    InitiativeContext::default(),
                    crate::executive::ExpressionPolicy::standard(),
                )
                .expect("valid decision")
            {
                ProactiveDecision::ReachOut(opportunity) => opportunity.salience(),
                ProactiveDecision::Silent(_) => 0,
            }
        };
        let inbound_impulse = |weights| -> f32 {
            let expression =
                crate::ExpressionSystem::new(parameters(weights)).expect("valid parameters");
            let event = crate::WorldEvent::message_received(
                crate::EventPriority::High,
                crate::MessageReceivedEvent {
                    message_id: crate::MessageId::new(),
                    conversation_id: crate::ConversationId::new(),
                    sender: PersonId::new(),
                    content: crate::MessageContent::text("在吗"),
                    reply_to: None,
                    timestamp: Utc::now(),
                    conversation_kind: crate::ConversationKind::Group,
                    addressed_to_agent: true,
                    replies_to_agent: false,
                    continuation_to_agent: false,
                    stop_requested: false,
                    explicit_request: false,
                    visible_reply_allowed: true,
                },
            );
            let activations = vec![
                crate::OpenLoopActivation::new(
                    OpenLoopId::new(),
                    0.8,
                    false,
                    None,
                    "那件还没说完的事",
                )
                .expect("valid activation"),
            ];
            expression
                .assess(
                    &crate::ExpressionInput {
                        source: crate::ExpressionSource::Inbound {
                            event: &event,
                            attention: crate::AttentionSystem.evaluate(&event),
                        },
                        affect: AffectState::default(),
                        personality: None,
                        self_assurance: crate::SelfAssessment::steady(),
                        relation: None,
                        activations: &activations,
                        goals: &[],
                        pending_expectations: 0,
                        pending_expectation_ids: &[],
                        conversation: None,
                        prediction_pressure: 0.0,
                        thought_pressure: 0.0,
                        now: Utc::now(),
                    },
                    crate::ExpressionVerdict::Approve,
                )
                .impulse()
                .strength()
        };

        let balanced = crate::ExpressionWeights::default();
        assert!(
            initiative_salience(unresolved_heavy) > initiative_salience(balanced),
            "调高 `unresolved` 的权重必须让她更想**主动**开口"
        );
        assert!(
            inbound_impulse(unresolved_heavy) > inbound_impulse(balanced),
            "同一处改动必须让**入站**那条路朝同一个方向动——否则还是两张表"
        );
    }

    /// 报出去的显著度就是那套冲动的读数，不是另算的一个分。
    #[test]
    fn the_reported_salience_is_the_shared_impulse() {
        let tuning = ProactiveTuning::default();
        let expression = crate::ExpressionSystem::with_defaults();
        let candidate = ProactiveCandidate::new(PersonId::new(), 70, 60, 60, 30, 24)
            .expect("valid")
            .with_prospective_signal(Some(
                ProspectiveSignal::new(OpenLoopId::new(), 80, true).expect("valid"),
            ));
        let (motive, grounding, _) = grounding_of(candidate, tuning).expect("有理由");
        let signals = initiative_signals(
            candidate,
            grounding,
            motive,
            crate::SpeakTarget::Person(candidate.person_id()),
            0,
        )
        .expect("valid");
        let impulse = expression
            .assess(
                &crate::ExpressionInput {
                    source: crate::ExpressionSource::Initiative(&signals),
                    affect: AffectState {
                        social_energy: 0.7,
                        ..AffectState::default()
                    },
                    personality: None,
                    self_assurance: crate::SelfAssessment::steady(),
                    relation: None,
                    activations: &[],
                    goals: &[],
                    pending_expectations: 0,
                    pending_expectation_ids: &[],
                    conversation: None,
                    prediction_pressure: 0.0,
                    thought_pressure: 0.0,
                    now: Utc::now(),
                },
                crate::ExpressionVerdict::Approve,
            )
            .impulse()
            .strength();

        let ProactiveDecision::ReachOut(opportunity) = ProactiveSystem
            .decide_with_state(
                context(),
                &[candidate],
                tuning,
                &expression,
                InitiativeContext::default(),
                crate::executive::ExpressionPolicy::standard(),
            )
            .expect("valid decision")
        else {
            panic!("这个候选应当过线");
        };
        assert_eq!(
            opportunity.salience(),
            (impulse * 100.0).round().clamp(0.0, 100.0) as u8
        );
    }

    #[test]
    fn motives_have_stable_storage_names() {
        for motive in [
            ProactiveMotive::FollowUp,
            ProactiveMotive::CheckIn,
            ProactiveMotive::Share,
            ProactiveMotive::React,
            ProactiveMotive::Curiosity,
        ] {
            assert_eq!(motive.to_string().parse(), Ok(motive));
            let encoded = serde_json::to_string(&motive).expect("serialize motive");
            assert_eq!(
                serde_json::from_str::<ProactiveMotive>(&encoded).expect("deserialize motive"),
                motive
            );
        }
        assert!("unknown".parse::<ProactiveMotive>().is_err());
    }

    /// 账本序号要互不相同、且不含 0：宿主拿它当限频账本的 `scope_id`，撞号就等于把两个
    /// 动机的配额记在一起。取值本身也是契约（改了会把历史拆成两段），所以一并钉住。
    #[test]
    fn motive_ledger_ids_are_stable_and_distinct() {
        let motives = [
            ProactiveMotive::FollowUp,
            ProactiveMotive::CheckIn,
            ProactiveMotive::Share,
            ProactiveMotive::React,
            ProactiveMotive::Curiosity,
        ];
        let mut ids = Vec::new();
        for motive in motives {
            let id = motive.ledger_id();
            assert!(id > 0, "{motive:?} 的账本序号必须为正，实际 {id}");
            assert!(
                !ids.contains(&id),
                "{motive:?} 的账本序号 {id} 与别的动机撞号"
            );
            ids.push(id);
        }
        assert_eq!(ProactiveMotive::Curiosity.ledger_id(), 5);
    }

    #[test]
    fn due_open_loop_wins_and_keeps_its_reference() {
        let person = PersonId::new();
        let open_loop = OpenLoopId::new();
        let due = candidate(person).with_prospective_signal(Some(
            ProspectiveSignal::new(open_loop, 80, true).expect("valid signal"),
        ));
        let other = candidate(PersonId::new());
        let decision = decide(context(), &[other, due]).expect("valid decision");
        let ProactiveDecision::ReachOut(opportunity) = decision else {
            panic!("due open loop should produce an opportunity");
        };
        assert_eq!(opportunity.person_id(), person);
        assert_eq!(opportunity.motive(), ProactiveMotive::FollowUp);
        assert_eq!(opportunity.source_open_loop_id(), Some(open_loop));
    }

    #[test]
    fn suppression_and_unavailable_delivery_stay_silent() {
        let person = PersonId::new();
        let unavailable = candidate(person).with_availability(false);
        assert_eq!(
            decide(context(), &[unavailable]),
            Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::NoDeliverableTarget
            ))
        );
        assert_eq!(
            decide(
                context().with_global_suppression(true, false),
                &[candidate(person)]
            ),
            Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::AlreadyExpressed
            ))
        );
    }

    #[test]
    fn relationship_alone_never_creates_a_groundless_check_in() {
        let person = PersonId::new();
        let relationship_only =
            ProactiveCandidate::new(person, 100, 100, 0, 0, 72).expect("valid candidate");
        assert_eq!(
            decide(context(), &[relationship_only]),
            Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::NoGroundedSignal
            ))
        );
    }

    /// 好奇**必须**有据可依：光"好奇"不算理由，得同时有记忆或近期事件做锚点。
    ///
    /// 这条前置是 2026-09-16 的用户口径之一，原话是"不许为了让好奇更容易触发而删除
    /// 它"。所以它不只写在 `score_candidate` 的括号里，也钉在这里：把好奇拉满、锚点清零
    /// 时必须仍然不开口。
    #[test]
    fn curiosity_without_a_grounded_anchor_never_opens() {
        let person = PersonId::new();
        let ungrounded =
            ProactiveCandidate::new(person, 70, 100, 0, 0, 72).expect("valid candidate");
        assert_eq!(
            decide(context(), &[ungrounded]),
            Ok(ProactiveDecision::Silent(
                crate::ExpressionSilenceReason::NoGroundedSignal
            ))
        );
        // 只给一个最小锚点（记忆显著度 1），好奇这一支就成立。
        let grounded = ProactiveCandidate::new(person, 70, 100, 1, 0, 72).expect("valid candidate");
        let decision = decide(context(), &[grounded]).expect("valid decision");
        let ProactiveDecision::ReachOut(opportunity) = decision else {
            panic!("有锚点的好奇应当成立：{decision:?}");
        };
        assert_eq!(opportunity.motive(), ProactiveMotive::Curiosity);
    }

    /// **动机优先级：关怀 > 回应 > 分享记忆 > 好奇。**
    ///
    /// 判据写在 [`grounding_of`] 的检查顺序里，所以这里直接问它——同一个候选人
    /// 身上同时成立三条理由时，选中的必须是优先级最高的那一条。
    ///
    /// 这比"拿两个候选人比谁赢"更贴口径：后者比出来的是**冲动**高低，
    /// 而冲动里还混着熟悉度、闲置时长、好奇等一堆与动机无关的东西。
    /// 跨候选人的选择另有 [`the_candidate_she_wants_most_wins`] 守着。
    #[test]
    fn motive_priority_prefers_wellbeing_then_recent_event_then_memory() {
        let tuning = ProactiveTuning::default();
        let motive_of = |candidate| grounding_of(candidate, tuning).expect("有理由").0;

        // 三条理由同时成立（wellbeing 90 + recent 100 + memory 60）。
        let everything = candidate(PersonId::new())
            .with_wellbeing_salience(90)
            .expect("valid wellbeing score");
        assert_eq!(motive_of(everything), ProactiveMotive::CheckIn);

        // 去掉关怀，回应与分享同时成立。
        let recent_and_memory =
            ProactiveCandidate::new(PersonId::new(), 70, 60, 100, 100, 24).expect("valid");
        assert_eq!(motive_of(recent_and_memory), ProactiveMotive::React);

        // 只剩分享。
        let memory_only =
            ProactiveCandidate::new(PersonId::new(), 70, 60, 100, 0, 24).expect("valid");
        assert_eq!(motive_of(memory_only), ProactiveMotive::Share);
    }

    /// 两个候选都有理由时，选**她更想说**的那一个——合流之后就是冲动高的那个。
    #[test]
    fn the_candidate_she_wants_most_wins() {
        let strongly_grounded = candidate(PersonId::new())
            .with_wellbeing_salience(95)
            .expect("valid wellbeing score");
        // 同一个形状，但记忆锚点只刚够门槛——冲动明显更低。
        let barely_grounded =
            ProactiveCandidate::new(PersonId::new(), 70, 60, 50, 0, 4).expect("valid candidate");
        let decision =
            decide(context(), &[barely_grounded, strongly_grounded]).expect("valid decision");
        let ProactiveDecision::ReachOut(opportunity) = decision else {
            panic!("至少那条强的候选应当成立");
        };
        assert_eq!(opportunity.person_id(), strongly_grounded.person_id());
        assert_eq!(opportunity.motive(), ProactiveMotive::CheckIn);
    }

    #[test]
    fn candidate_input_is_bounded_and_unique() {
        let person = PersonId::new();
        assert!(matches!(
            decide(context(), &[candidate(person), candidate(person)]),
            Err(ProactiveValidationError::DuplicateCandidate { .. })
        ));
        let candidates = (0..=MAX_PROACTIVE_CANDIDATES)
            .map(|_| candidate(PersonId::new()))
            .collect::<Vec<_>>();
        assert!(matches!(
            decide(context(), &candidates),
            Err(ProactiveValidationError::TooManyCandidates { .. })
        ));
    }
}
