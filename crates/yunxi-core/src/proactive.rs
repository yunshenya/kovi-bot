//! Platform-neutral proactive motives and reach-out intent.
//!
//! This module decides whether Yunxi has a grounded reason to reach out. It
//! deliberately knows nothing about delivery channels, platform identifiers,
//! rate-limit storage, or concrete side effects.

use crate::{MessageContent, OpenLoopId, PersonId};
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
    cooldown_active: bool,
    daily_limit_reached: bool,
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
            cooldown_active: false,
            daily_limit_reached: false,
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
    pub const fn with_suppression(
        mut self,
        cooldown_active: bool,
        daily_limit_reached: bool,
    ) -> Self {
        self.cooldown_active = cooldown_active;
        self.daily_limit_reached = daily_limit_reached;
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
            cooldown_active: bool,
            daily_limit_reached: bool,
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
                .with_suppression(wire.cooldown_active, wire.daily_limit_reached)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveSilenceReason {
    GlobalCooldown,
    GlobalDailyLimit,
    LowSocialEnergy,
    HighSystemLoad,
    NoEligibleCandidate,
    BelowSalienceThreshold,
    NoGroundedSignal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveDecision {
    ReachOut(ProactiveOpportunity),
    Silent(ProactiveSilenceReason),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ProactiveSystem;

impl ProactiveSystem {
    /// 用**默认判据表**判定。留着它是因为多数调用方（含测试）只关心"该不该开口"，
    /// 而默认值就是搬进配置之前的那些常量。
    pub fn decide(
        &self,
        context: ProactiveContext,
        candidates: &[ProactiveCandidate],
    ) -> Result<ProactiveDecision, ProactiveValidationError> {
        self.decide_with(context, candidates, ProactiveTuning::default())
    }

    /// 用宿主给定的判据表判定。
    ///
    /// 判据表由宿主从配置折成 [`ProactiveTuning`] 传进来——Core 不读配置文件，
    /// "阈值是多少"因此只有一个答案（配置），而打分仍然可以在没有配置、没有数据库的
    /// 情况下被单测覆盖。
    pub fn decide_with(
        &self,
        context: ProactiveContext,
        candidates: &[ProactiveCandidate],
        tuning: ProactiveTuning,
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
        if context.global_cooldown_active {
            return Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::GlobalCooldown,
            ));
        }
        if context.global_daily_limit_reached {
            return Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::GlobalDailyLimit,
            ));
        }
        if context.social_energy < 30 {
            return Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::LowSocialEnergy,
            ));
        }
        if context.system_load >= 90 {
            return Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::HighSystemLoad,
            ));
        }

        let mut best: Option<ProactiveOpportunity> = None;
        let mut eligible_count = 0;
        for candidate in candidates.iter().filter(|candidate| {
            candidate.delivery_available
                && !candidate.cooldown_active
                && !candidate.daily_limit_reached
        }) {
            eligible_count += 1;
            let Some(opportunity) = score_candidate(context, *candidate, tuning) else {
                continue;
            };
            if best.is_none_or(|current| {
                opportunity.salience > current.salience
                    || (opportunity.salience == current.salience
                        && opportunity.person_id < current.person_id)
            }) {
                best = Some(opportunity);
            }
        }
        let Some(best) = best else {
            return Ok(ProactiveDecision::Silent(if eligible_count == 0 {
                ProactiveSilenceReason::NoEligibleCandidate
            } else {
                ProactiveSilenceReason::NoGroundedSignal
            }));
        };
        if best.salience < context.minimum_salience {
            return Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::BelowSalienceThreshold,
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
    /// 默认值 = 2026-09-16 之前写死在 [`score_candidate`] 里的那几个常量（跟进 80/10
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

fn score_candidate(
    context: ProactiveContext,
    candidate: ProactiveCandidate,
    tuning: ProactiveTuning,
) -> Option<ProactiveOpportunity> {
    let (motive, signal_score, source_open_loop_id) = if let Some(prospective) =
        candidate.prospective
        && (prospective.due || prospective.salience >= tuning.follow_up.salience)
    {
        (
            ProactiveMotive::FollowUp,
            tuning.follow_up_base + u16::from(prospective.salience) / tuning.follow_up.divisor,
            Some(prospective.open_loop_id),
        )
    } else if candidate.wellbeing_salience >= tuning.check_in.salience {
        (
            ProactiveMotive::CheckIn,
            u16::from(candidate.wellbeing_salience) / tuning.check_in.divisor,
            None,
        )
    } else if candidate.recent_event_salience >= tuning.react.salience {
        (
            ProactiveMotive::React,
            u16::from(candidate.recent_event_salience) / tuning.react.divisor,
            None,
        )
    } else if candidate.memory_salience >= tuning.share.salience {
        (
            ProactiveMotive::Share,
            u16::from(candidate.memory_salience) / tuning.share.divisor,
            None,
        )
    } else if candidate.curiosity >= tuning.curiosity.salience
        && (candidate.memory_salience > 0 || candidate.recent_event_salience > 0)
    {
        // 好奇是**最低优先级**：前面任何一条理由成立时都不会走到这里，所以它不会在
        // "选哪个理由"上挤掉跟进/关怀。它唯一可能挤占的是当日总预算，那由宿主侧的
        // 好奇子配额管（见 `proactive_chat`）。
        //
        // 括号里那个条件是**有据可依**前置：光"好奇"不算理由，必须同时有记忆或
        // 近期事件做锚点。别为了让好奇更容易触发把它删掉（2026-09-16 用户口径 3）。
        (
            ProactiveMotive::Curiosity,
            (u16::from(candidate.curiosity) + u16::from(candidate.memory_salience))
                / tuning.curiosity.divisor,
            None,
        )
    } else {
        return None;
    };

    let grounding_score = 20_u16;
    let idle_score = candidate.idle_hours.min(72) * 20 / 72;
    let raw = u16::from(candidate.familiarity) / 4
        + u16::from(context.social_energy) / 10
        + idle_score
        + signal_score
        + grounding_score;
    let load_penalty = u16::from(context.system_load) / 5;
    let salience = raw.saturating_sub(load_penalty).min(100) as u8;
    Some(ProactiveOpportunity {
        person_id: candidate.person_id,
        motive,
        salience,
        source_open_loop_id,
    })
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
    use super::*;

    fn context() -> ProactiveContext {
        ProactiveContext::new(70, 10, 55).expect("valid context")
    }

    fn candidate(person_id: PersonId) -> ProactiveCandidate {
        ProactiveCandidate::new(person_id, 70, 60, 60, 30, 24).expect("valid candidate")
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
        let decision = ProactiveSystem
            .decide(context(), &[other, due])
            .expect("valid decision");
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
            ProactiveSystem.decide(context(), &[unavailable]),
            Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::NoEligibleCandidate
            ))
        );
        assert_eq!(
            ProactiveSystem.decide(
                context().with_global_suppression(true, false),
                &[candidate(person)]
            ),
            Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::GlobalCooldown
            ))
        );
    }

    #[test]
    fn relationship_alone_never_creates_a_groundless_check_in() {
        let person = PersonId::new();
        let relationship_only =
            ProactiveCandidate::new(person, 100, 100, 0, 0, 72).expect("valid candidate");
        assert_eq!(
            ProactiveSystem.decide(context(), &[relationship_only]),
            Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::NoGroundedSignal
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
            ProactiveSystem.decide(context(), &[ungrounded]),
            Ok(ProactiveDecision::Silent(
                ProactiveSilenceReason::NoGroundedSignal
            ))
        );
        // 只给一个最小锚点（记忆显著度 1），好奇这一支就成立。
        let grounded = ProactiveCandidate::new(person, 70, 100, 1, 0, 72).expect("valid candidate");
        let decision = ProactiveSystem
            .decide(context(), &[grounded])
            .expect("valid decision");
        let ProactiveDecision::ReachOut(opportunity) = decision else {
            panic!("有锚点的好奇应当成立：{decision:?}");
        };
        assert_eq!(opportunity.motive(), ProactiveMotive::Curiosity);
    }

    #[test]
    fn motive_priority_prefers_wellbeing_then_recent_event_then_memory() {
        let wellbeing = candidate(PersonId::new())
            .with_wellbeing_salience(90)
            .expect("valid wellbeing score");
        let recent =
            ProactiveCandidate::new(PersonId::new(), 70, 60, 60, 100, 24).expect("valid candidate");
        let decision = ProactiveSystem
            .decide(context(), &[recent, wellbeing])
            .expect("valid decision");
        let ProactiveDecision::ReachOut(opportunity) = decision else {
            panic!("grounded candidates should produce an opportunity");
        };
        assert_eq!(opportunity.motive(), ProactiveMotive::CheckIn);
    }

    #[test]
    fn candidate_input_is_bounded_and_unique() {
        let person = PersonId::new();
        assert!(matches!(
            ProactiveSystem.decide(context(), &[candidate(person), candidate(person)]),
            Err(ProactiveValidationError::DuplicateCandidate { .. })
        ));
        let candidates = (0..=MAX_PROACTIVE_CANDIDATES)
            .map(|_| candidate(PersonId::new()))
            .collect::<Vec<_>>();
        assert!(matches!(
            ProactiveSystem.decide(context(), &candidates),
            Err(ProactiveValidationError::TooManyCandidates { .. })
        ));
    }
}
