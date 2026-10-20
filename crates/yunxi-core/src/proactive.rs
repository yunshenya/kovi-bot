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

use crate::expression::InitiativeSignals;
use crate::{MessageContent, OpenLoopId, PersonId};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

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

/// **这次开口的落点读数**：落点是谁/哪儿，以及它此刻的样子。
///
/// 落点有两种形态，`person_id` 因此可选：
///
/// - `Some(person)`：**对人说**（私聊主动接触）。落点就是他，理由也挂在他名下。
/// - `None`：**对一段会话说**（群里起个话头）。落点由事件作用域给，几条读数
///   （熟悉度、记忆锚点、闲了多久）都是**这个场合的公共事实**——群聊那条本来就没有
///   "落点是一个人"这回事。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ProactiveCandidate {
    person_id: Option<PersonId>,
    familiarity: u8,
    curiosity: u8,
    memory_salience: u8,
    recent_event_salience: u8,
    wellbeing_salience: u8,
    idle_hours: u16,
    prospective: Option<ProspectiveSignal>,
    delivery_available: bool,
    /// 她在这个**公开场合**的自在程度（`0..=100`，与这个类型其余几项同一个刻度；
    /// 宿主从"打扰这个场合要付多少代价"的反面折出来）。
    ///
    /// `None` = 没人给这个读数（私聊那条不涉及公开场合；旧宿主也没有这项）。
    /// 给不出读数时判定按 `0` 算——**保守的那一侧是"这个场合不好插话"**。
    venue_comfort: Option<u8>,
    /// A due own-reply promise is the grounded reason for this reach-out.
    due_promise: bool,
    /// A due unfinished topic is the grounded reason for this reach-out.
    due_open_thread: bool,
    /// A due episode anniversary / callback is the grounded reason.
    due_episode: bool,
}

impl ProactiveCandidate {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        person_id: Option<PersonId>,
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
            venue_comfort: None,
            due_promise: false,
            due_open_thread: false,
            due_episode: false,
        })
    }

    /// Mark this candidate as a due own-reply promise follow-up.
    #[must_use]
    pub const fn with_due_promise(mut self, due: bool) -> Self {
        self.due_promise = due;
        self
    }

    #[must_use]
    pub const fn due_promise(self) -> bool {
        self.due_promise
    }

    /// Mark this candidate as a due open-thread follow-up.
    #[must_use]
    pub const fn with_due_open_thread(mut self, due: bool) -> Self {
        self.due_open_thread = due;
        self
    }

    #[must_use]
    pub const fn due_open_thread(self) -> bool {
        self.due_open_thread
    }

    /// Mark this candidate as a due episode anniversary / callback.
    #[must_use]
    pub const fn with_due_episode(mut self, due: bool) -> Self {
        self.due_episode = due;
        self
    }

    #[must_use]
    pub const fn due_episode(self) -> bool {
        self.due_episode
    }

    /// 她在**这个公开场合**有多自在（`0..=1`）。
    ///
    /// 判错的方向很具体：给高了，她会在不好插话的群里贸然开口；给低了，她永远不
    /// 在公开场合起话头。所以读数缺失时判定按 `0.0`（不好插话）算。
    pub fn with_venue_comfort(mut self, comfort: u8) -> Result<Self, ProactiveValidationError> {
        validate_score("venue_comfort", comfort)?;
        self.venue_comfort = Some(comfort);
        Ok(self)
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

    /// 落点（对人说的那条）；`None` = 落点是一段会话，由事件作用域给。
    #[must_use]
    pub const fn person_id(self) -> Option<PersonId> {
        self.person_id
    }

    /// 她在这个公开场合有多自在（`0..=100`）；没有读数时 `None`。
    #[must_use]
    pub const fn venue_comfort(self) -> Option<u8> {
        self.venue_comfort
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
            /// 旧载荷总有这一项；群聊那条（落点是会话）没有。
            #[serde(default)]
            person_id: Option<PersonId>,
            familiarity: u8,
            curiosity: u8,
            memory_salience: u8,
            recent_event_salience: u8,
            wellbeing_salience: u8,
            idle_hours: u16,
            prospective: Option<ProspectiveSignal>,
            delivery_available: bool,
            #[serde(default)]
            venue_comfort: Option<u8>,
            #[serde(default)]
            due_promise: bool,
            #[serde(default)]
            due_open_thread: bool,
            #[serde(default)]
            due_episode: bool,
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
        .and_then(|candidate| {
            wire.venue_comfort.map_or(Ok(candidate), |comfort| {
                candidate.with_venue_comfort(comfort)
            })
        })
        .map(|candidate| {
            candidate
                .with_prospective_signal(wire.prospective)
                .with_availability(wire.delivery_available)
                .with_due_promise(wire.due_promise)
                .with_due_open_thread(wire.due_open_thread)
                .with_due_episode(wire.due_episode)
        })
        .map_err(serde::de::Error::custom)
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
) -> Option<(ProactiveMotive, f32)> {
    // 每条动机的"分量"都是它自己那个信号归一化到 0..=1——base 与 divisor 仍然
    // 来自宿主的配置（`bot.conf.toml`），语义没变：跟进分 = base + 显著度/divisor。
    if candidate.due_promise {
        let score = tuning.follow_up_base + 90 / tuning.follow_up.divisor.max(1);
        return Some((
            ProactiveMotive::FollowUp,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
        ));
    }
    if candidate.due_open_thread {
        let score = tuning.follow_up_base + 70 / tuning.follow_up.divisor.max(1);
        return Some((
            ProactiveMotive::FollowUp,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
        ));
    }
    if candidate.due_episode {
        let score = tuning.follow_up_base + 40 / tuning.follow_up.divisor.max(1);
        return Some((
            ProactiveMotive::FollowUp,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
        ));
    }
    if let Some(prospective) = candidate.prospective
        && (prospective.due || prospective.salience >= tuning.follow_up.salience)
    {
        let score =
            tuning.follow_up_base + u16::from(prospective.salience) / tuning.follow_up.divisor;
        return Some((
            ProactiveMotive::FollowUp,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
        ));
    }
    if candidate.wellbeing_salience >= tuning.check_in.salience {
        let score = u16::from(candidate.wellbeing_salience) / tuning.check_in.divisor;
        return Some((
            ProactiveMotive::CheckIn,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
        ));
    }
    if candidate.recent_event_salience >= tuning.react.salience {
        let score = u16::from(candidate.recent_event_salience) / tuning.react.divisor;
        return Some((
            ProactiveMotive::React,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
        ));
    }
    if candidate.memory_salience >= tuning.share.salience {
        let score = u16::from(candidate.memory_salience) / tuning.share.divisor;
        return Some((
            ProactiveMotive::Share,
            f32::from((GROUNDING_BASE + score).min(100)) / 100.0,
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
fn is_motive_label(text: &str) -> bool {
    matches!(
        text,
        "follow_up" | "check_in" | "share" | "react" | "curiosity" | "reply"
    )
}

/// 主动这一轮要记住的事：宿主带来的承诺/线索/唤醒正文，其次是未闭合事项，
/// 最后才是动机名。动机名不是她正在做的事。
fn current_activity_summary(
    host_activity: Option<&str>,
    open_loop_summary: Option<&str>,
    motive_label: &str,
) -> String {
    fn usable(text: &str) -> Option<&str> {
        let text = text.trim();
        if text.is_empty() || is_motive_label(text) {
            None
        } else {
            Some(text)
        }
    }
    usable(host_activity.unwrap_or(""))
        .or_else(|| usable(open_loop_summary.unwrap_or("")))
        .unwrap_or(motive_label)
        .to_owned()
}

fn initiative_signals(
    candidate: ProactiveCandidate,
    grounding: f32,
    motive: ProactiveMotive,
    target: crate::SpeakTarget,
    minimum_salience: u8,
    host_activity: Option<&str>,
    open_loop_summary: Option<&str>,
) -> Result<InitiativeSignals, ProactiveValidationError> {
    // 落点是**公开场合**（一段会话）时，公开性由落点本身决定，不需要宿主声明；
    // 她在那儿自不自在则只有宿主知道（世界模型里"打扰这个场合要付多少代价"）。
    let public_audience = matches!(target, crate::SpeakTarget::Conversation(_));
    let comfort = candidate
        .venue_comfort()
        .map_or(0.0, |comfort| f32::from(comfort) / 100.0);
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
        public_audience,
        comfort,
        target,
        initiative_motive,
        // 宿主那把尺子由调用方给（见 `project_initiative`）：判定拿它跟冲动比，
        // 宿主自己不再拿它做第二次判定。
        minimum_salience,
        // 当前活动用线索正文。动机名只在没有任何线索时才留下，账本序号不动。
        &current_activity_summary(host_activity, open_loop_summary, initiative_motive.as_str()),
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
    grounding_of(candidate, tuning).map(|(motive, _)| motive)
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
    host_activity: Option<&str>,
    open_loop_summary: Option<&str>,
) -> Result<Option<InitiativeSignals>, ProactiveValidationError> {
    tuning.validate()?;
    let Some((motive, grounding)) = grounding_of(candidate, tuning) else {
        return Ok(None);
    };
    initiative_signals(
        candidate,
        grounding,
        motive,
        target,
        minimum_salience,
        host_activity,
        open_loop_summary,
    )
    .map(Some)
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
    use crate::executive::plan::AffectState;
    use chrono::Utc;

    /// 用例走**与生产同一个入口**：回合里那两步投影——先问"哪条理由成立"
    /// （[`project_motive`]），再折成表达判定认得的信号（[`project_initiative`]）。
    ///
    /// 判据表与表达系统用默认值、她自己的状态留空——这一组用例问的是**理由**本身
    /// （门槛、优先级、宿主闸门），不是"她的状态怎么进来"：后者由
    /// `runtime::tests` 里那几条端到端用例回答。
    fn motive_of(candidate: ProactiveCandidate) -> Option<ProactiveMotive> {
        project_motive(candidate, ProactiveTuning::default())
    }

    /// 一个"有理由"的候选：记忆锚点刚够门槛那一档。
    fn candidate(person_id: PersonId) -> ProactiveCandidate {
        ProactiveCandidate::new(Some(person_id), 70, 60, 60, 30, 24).expect("valid candidate")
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
            ProactiveCandidate::new(Some(PersonId::new()), 70, 60, 60, 30, 24).expect("valid");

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

        // 主动那条路：**理由由 `project_initiative` 给，冲动由同一套表达判定算**。
        let target =
            crate::SpeakTarget::Person(candidate.person_id().expect("对人说的那条总有落点"));
        let initiative_impulse = |weights| -> f32 {
            let expression =
                crate::ExpressionSystem::new(parameters(weights)).expect("valid parameters");
            let signals = project_initiative(candidate, tuning, target, 0, None, None)
                .expect("valid tuning")
                .expect("这个候选有理由");
            expression
                .assess(
                    &crate::ExpressionInput {
                        source: crate::ExpressionSource::Initiative(&signals),
                        affect: AffectState {
                            social_energy: 1.0,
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
                .strength()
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
            initiative_impulse(unresolved_heavy) > initiative_impulse(balanced),
            "调高 `unresolved` 的权重必须让她更想**主动**开口"
        );
        assert!(
            inbound_impulse(unresolved_heavy) > inbound_impulse(balanced),
            "同一处改动必须让**入站**那条路朝同一个方向动——否则还是两张表"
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
    fn a_due_own_promise_is_a_follow_up() {
        let person = PersonId::new();
        let due = candidate(person).with_due_promise(true);
        assert_eq!(motive_of(due), Some(ProactiveMotive::FollowUp));
        assert!(due.due_promise());
    }

    /// 当前活动记的是线索正文。动机名只在没有线索时留下，账本序号不变。
    #[test]
    fn initiative_summary_is_the_clue_not_the_motive_name() {
        let person = PersonId::new();
        let due = candidate(person).with_due_promise(true);
        let target = crate::SpeakTarget::Person(person);
        let tuning = ProactiveTuning::default();
        let project = |host, open_loop| {
            project_initiative(due, tuning, target, 0, host, open_loop)
                .expect("valid tuning")
                .expect("到期承诺有理由")
        };
        let clue = project(Some("回头把那张图找给你"), None);
        assert_eq!(clue.summary, "回头把那张图找给你");
        assert_eq!(clue.motive.as_str(), "follow_up");
        assert_eq!(ProactiveMotive::FollowUp.as_str(), "follow_up");
        assert_eq!(
            project(None, Some("他还没说周末去不去")).summary,
            "他还没说周末去不去"
        );
        assert_eq!(
            project(Some("follow_up"), Some("follow_up")).summary,
            "follow_up",
            "动机名不是线索，没有别的正文时才留这个名字"
        );
        assert_eq!(project(None, None).summary, "follow_up");
        assert_eq!(
            project(Some("  "), Some("回头把那张图找给你")).summary,
            "回头把那张图找给你"
        );
    }

    #[test]
    fn a_due_open_thread_is_a_follow_up() {
        let person = PersonId::new();
        let due = candidate(person).with_due_open_thread(true);
        assert_eq!(motive_of(due), Some(ProactiveMotive::FollowUp));
        assert!(due.due_open_thread());
        assert!(!due.due_promise());
    }

    #[test]
    fn a_due_episode_is_a_low_priority_follow_up() {
        let person = PersonId::new();
        let due = candidate(person).with_due_episode(true);
        assert_eq!(motive_of(due), Some(ProactiveMotive::FollowUp));
        assert!(due.due_episode());
        assert!(!due.due_promise());
        assert!(!due.due_open_thread());
    }

    #[test]
    fn a_due_open_loop_is_the_strongest_reason() {
        let person = PersonId::new();
        let due = candidate(person).with_prospective_signal(Some(
            ProspectiveSignal::new(OpenLoopId::new(), 80, true).expect("valid signal"),
        ));
        assert_eq!(motive_of(due), Some(ProactiveMotive::FollowUp));
        // 未到点但显著度够高，同样算跟进。
        let not_due_but_strong = candidate(person).with_prospective_signal(Some(
            ProspectiveSignal::new(OpenLoopId::new(), 80, false).expect("valid signal"),
        ));
        assert_eq!(
            motive_of(not_due_but_strong),
            Some(ProactiveMotive::FollowUp)
        );
    }

    #[test]
    fn relationship_alone_never_creates_a_groundless_check_in() {
        let person = PersonId::new();
        let relationship_only =
            ProactiveCandidate::new(Some(person), 100, 100, 0, 0, 72).expect("valid candidate");
        assert_eq!(
            motive_of(relationship_only),
            None,
            "认得这个人、也想说话，都不构成理由——理由得有锚点"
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
            ProactiveCandidate::new(Some(person), 70, 100, 0, 0, 72).expect("valid candidate");
        assert_eq!(motive_of(ungrounded), None);
        // 只给一个最小锚点（记忆显著度 1），好奇这一支就成立。
        let grounded =
            ProactiveCandidate::new(Some(person), 70, 100, 1, 0, 72).expect("valid candidate");
        assert_eq!(motive_of(grounded), Some(ProactiveMotive::Curiosity));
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
        // 三条理由同时成立（wellbeing 90 + recent 100 + memory 60）。
        let everything = candidate(PersonId::new())
            .with_wellbeing_salience(90)
            .expect("valid wellbeing score");
        assert_eq!(motive_of(everything), Some(ProactiveMotive::CheckIn));

        // 去掉关怀，回应与分享同时成立。
        let recent_and_memory =
            ProactiveCandidate::new(Some(PersonId::new()), 70, 60, 100, 100, 24).expect("valid");
        assert_eq!(motive_of(recent_and_memory), Some(ProactiveMotive::React));

        // 只剩分享。
        let memory_only =
            ProactiveCandidate::new(Some(PersonId::new()), 70, 60, 100, 0, 24).expect("valid");
        assert_eq!(motive_of(memory_only), Some(ProactiveMotive::Share));
    }
}
