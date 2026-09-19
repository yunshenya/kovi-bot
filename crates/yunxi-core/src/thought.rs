//! Thought：**她此刻想起来、放不下、正在琢磨的事**。
//!
//! 不是内心独白，也不是模型每次 tick 写的一段话。它是 Core 从**已有状态**里折出来的
//! 一条认知项：来源明确、有分量、有相关性、有自己的寿命。七类来源就是它的全部出身
//! （[`ThoughtSource`]）——一条说不出自己从哪来的念头不该存在。
//!
//! ## 它通向哪里
//!
//! ```text
//! Thought → WorkingMemory → Attention → （可能）ExpressionDrive → Executive
//! ```
//!
//! ## 它**不是** SelfModel
//!
//! Thought 是"**我此刻在想什么**"（暂时的、有寿命、会死）；`SelfModel` 是"**我是
//! 什么样的人**"（长期的、由经验巩固而来）。两者互为镜像，界线在
//! [`crate::mind`] 顶部那张表里。要表达"她当前的自我感觉"用 Thought，
//! 要表达"她认为自己是怎样的人"改 `SelfBelief`——**不要**再造第二套
//! `thought` / `self_belief` 同义结构。
//!
//! **它永远不会直接变成一条消息。** 这条链路上没有"发送"这个动作：念头最多把
//! attention 抬一档（上限 `Attend`，见 [`escalate_attention_from_thoughts`]）、把
//! 表达冲动抬一点；说不说、怎么说，仍然是 Executive 与模型的事。这不是靠自觉，
//! 是靠结构——`Thought` 这个类型里没有任何通往 `Action` 的字段或方法。
//!
//! ## 模型在这里做什么
//!
//! **什么都不做。** [`think`] 是纯函数：同样的状态进，同样的念头出，一次模型调用
//! 都没有。LLM 只在需要语义联想或抽象时被当作一种能力调用（措辞、归纳那些地方），
//! 而不是"每个 tick 生成一段内心戏"——那既贵又假：真正的念头来自她记得什么、
//! 在等什么、刚被什么打脸，而不是来自一次采样。

use crate::executive::plan::AffectState;
use crate::memory::Memory;
use crate::motivation::goal::Goal;
use crate::motivation::open_loop::OpenLoopActivation;
use crate::perception::attention::{AttentionDisposition, AttentionReason, AttentionResult};
use crate::prediction::PredictionError;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// 一轮上下文里最多带几条念头。
///
/// 8 的口径：够她"一边听着话一边想着几件事"，又不至于把上下文塞满别人的旧事。
pub const MAX_THOUGHTS: usize = 8;

pub const MAX_THOUGHT_SUBJECT_CHARS: usize = 120;

/// 一条念头**从哪来**——封闭的七类，缺一类就意味着有一部分念头说不出出处。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThoughtSource {
    /// 记忆被召回：她想起了过去发生过的某件事。
    MemoryRecall,
    /// 预测与现实对不上：她原本以为会怎样。
    Prediction,
    /// 目标：她想要达到的那个方向。
    Goal,
    /// 未结之事：她手上还没做完的事。
    OpenLoop,
    /// 情绪：她此刻的状态本身把某件事推到了眼前。
    Affect,
    /// 好奇：她想知道更多。
    Curiosity,
    /// 联想：两件本来不相干的事因为同一个词、同一个人撞在一起。
    Association,
}

impl ThoughtSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MemoryRecall => "memory_recall",
            Self::Prediction => "prediction",
            Self::Goal => "goal",
            Self::OpenLoop => "open_loop",
            Self::Affect => "affect",
            Self::Curiosity => "curiosity",
            Self::Association => "association",
        }
    }

    /// 这条念头的来源本身带多少分量。
    ///
    /// 口径：**现实打脸最抓人，想要达到的方向最不抓人**。被现实否掉的预期会自己
    /// 往脑子里钻；目标是她自己选的，安静地在那里，不该每轮都喊。
    #[must_use]
    pub const fn weight(self, tuning: ThoughtTuning) -> f32 {
        match self {
            Self::Prediction => tuning.prediction_weight,
            Self::OpenLoop => tuning.open_loop_weight,
            Self::Association => tuning.association_weight,
            Self::MemoryRecall => tuning.memory_weight,
            Self::Affect => tuning.affect_weight,
            Self::Curiosity => tuning.curiosity_weight,
            Self::Goal => tuning.goal_weight,
        }
    }
}

/// 念头怎么生、怎么淡、能推动多少——每一个数都有名字与理由，全部可注入。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ThoughtTuning {
    /// 一条念头的半衰期：过了它，分量减半。
    ///
    /// 3 小时的口径：念头是"此刻在想的"，不是"记得的"——记忆有自己的半衰期，
    /// 比这长得多。她没有反复想起的事就该沉下去。
    pub half_life: Duration,
    pub prediction_weight: f32,
    pub open_loop_weight: f32,
    pub association_weight: f32,
    pub memory_weight: f32,
    pub affect_weight: f32,
    pub curiosity_weight: f32,
    pub goal_weight: f32,
    /// 情绪有多强才算"这件事被情绪推到了眼前"。
    pub affect_floor: f32,
    /// 好奇到多少才算"想多知道一点"。
    pub curiosity_floor: f32,
    /// 压力到多少才配把 attention 抬一档。
    pub attention_pressure: f32,
    /// 压力怎么折进表达冲动（抬多少 `unresolved`）。
    pub expression_gain: f32,
    /// 从两条已有的念头里再联想出第三条时，新念头比它们轻多少。
    ///
    /// 0.8 的口径：二次联想是"顺着想下去"，不是"越想越激动"——每深一层都更轻，
    /// 于是它在深度上限之外还有一条自己的衰减，够不着门槛就自己停。
    pub derivation_gain: f32,
    /// 念头单独能抬到多高——**它必须低于旁听闸门**。
    ///
    /// 0.1 的口径：判定的旁听闸门要求 `unresolved ≥ expectation_pressure_gain`
    /// （0.15）才会把一句没点她名的话当成"值得考虑"。念头单独抬不过这条线，
    /// 于是**"她在想这件事"永远不会自己把一句话变成非理不可**——它只能在她本来
    /// 就该考虑这一轮时（有人点了她、回了她、或未结之事/预期已经把它抬起来）再
    /// 添一份分量。这正是"Thought 不直接发给用户"在数值上的落点：想，不等于说。
    pub expression_ceiling: f32,
}

impl Default for ThoughtTuning {
    fn default() -> Self {
        Self {
            half_life: Duration::hours(3),
            prediction_weight: 1.0,
            open_loop_weight: 0.85,
            association_weight: 0.7,
            memory_weight: 0.6,
            affect_weight: 0.55,
            curiosity_weight: 0.5,
            goal_weight: 0.4,
            affect_floor: 0.55,
            curiosity_floor: 0.6,
            attention_pressure: 0.45,
            expression_gain: 0.5,
            derivation_gain: 0.8,
            expression_ceiling: 0.1,
        }
    }
}

impl ThoughtTuning {
    pub fn validate(self) -> Result<(), ThoughtError> {
        for (field, value) in [
            ("prediction_weight", self.prediction_weight),
            ("open_loop_weight", self.open_loop_weight),
            ("association_weight", self.association_weight),
            ("memory_weight", self.memory_weight),
            ("affect_weight", self.affect_weight),
            ("curiosity_weight", self.curiosity_weight),
            ("goal_weight", self.goal_weight),
            ("affect_floor", self.affect_floor),
            ("curiosity_floor", self.curiosity_floor),
            ("attention_pressure", self.attention_pressure),
            ("expression_gain", self.expression_gain),
            ("derivation_gain", self.derivation_gain),
            ("expression_ceiling", self.expression_ceiling),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(ThoughtError::OutOfRange { field });
            }
        }
        if self.half_life <= Duration::zero() {
            return Err(ThoughtError::ZeroLifetime);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ThoughtError {
    #[error("thought tuning `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
    #[error("thought half-life must be greater than zero")]
    ZeroLifetime,
    #[error("a thought must say what it is about")]
    EmptySubject,
}

/// **一条念头。** 来源 + 分量 + 相关性 + 生灭时间。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thought {
    key: String,
    source: ThoughtSource,
    subject: String,
    salience: f32,
    relevance: f32,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    /// 它是从别的念头里想出来的第几层（自己冒出来的那一批是 0）。
    ///
    /// 这一项是"禁止无限递归思考"的第一道闸门：深度上限一到，链条就断在这里。
    #[serde(default)]
    depth: u8,
}

impl Thought {
    /// 造一条念头。**主题是 Core 写的**——它从已有的记忆、未结之事、预期里抄来，
    /// 不是让模型现编一句话。
    pub fn new(
        source: ThoughtSource,
        subject: impl Into<String>,
        salience: f32,
        relevance: f32,
        created_at: DateTime<Utc>,
        lifetime: Option<Duration>,
    ) -> Result<Self, ThoughtError> {
        let subject = subject.into();
        let subject = subject
            .trim()
            .chars()
            .take(MAX_THOUGHT_SUBJECT_CHARS)
            .collect::<String>();
        if subject.trim().is_empty() {
            return Err(ThoughtError::EmptySubject);
        }
        Ok(Self {
            key: normalized(&subject),
            source,
            subject,
            salience: clamp_unit(salience),
            relevance: clamp_unit(relevance),
            created_at,
            expires_at: lifetime.and_then(|lifetime| created_at.checked_add_signed(lifetime)),
            depth: 0,
        })
    }

    /// **从另一条念头里再想出一层。**
    ///
    /// 深度是父节点的 +1，寿命跟着父节点走（父念头过期，链上的一切都不再算数）。
    /// 能不能长出来由调用方那四道闸门决定，见
    /// [`crate::state::tick::may_derive_thought`]。
    pub fn derived_from(
        parent: &Thought,
        subject: impl Into<String>,
        salience: f32,
        relevance: f32,
        now: DateTime<Utc>,
    ) -> Result<Self, ThoughtError> {
        let mut derived = Self::new(parent.source, subject, salience, relevance, now, None)?;
        derived.depth = parent.depth.saturating_add(1);
        // 寿命不重新起算：父念头什么时候不该再被想起，子念头也一样。
        derived.expires_at = parent.expires_at;
        Ok(derived)
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub const fn source(&self) -> ThoughtSource {
        self.source
    }

    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    #[must_use]
    pub const fn salience(&self) -> f32 {
        self.salience
    }

    #[must_use]
    pub const fn relevance(&self) -> f32 {
        self.relevance
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }

    /// 它在联想链上的第几层（0 = 自己冒出来的）。
    #[must_use]
    pub const fn depth(&self) -> u8 {
        self.depth
    }

    /// 它还在她的脑子里吗。过了期限的念头不再参与任何判定——但她也不会"忘掉
    /// 发生过什么"，那是记忆的事。
    #[must_use]
    pub fn is_alive_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|expires_at| expires_at > now)
    }

    /// 此刻它有多抓她：来源分量 × 显著度 × 相关性 × 时间保持率。
    ///
    /// 时间那一项走全 crate 唯一的衰减公式（[`crate::exponential_retention`]），
    /// 与情绪漂移、关系漂移、未结之事的激活、预测误差的余压是同一条半衰期曲线。
    #[must_use]
    pub fn pressure_at(&self, now: DateTime<Utc>, tuning: ThoughtTuning) -> f32 {
        if !self.is_alive_at(now) {
            return 0.0;
        }
        let elapsed = now
            .signed_duration_since(self.created_at)
            .to_std()
            .unwrap_or_default();
        let retention = crate::executive::plan::exponential_retention(
            elapsed,
            tuning.half_life.as_seconds_f64().max(1.0),
        ) as f32;
        (self.source.weight(tuning) * self.salience * self.relevance * retention).clamp(0.0, 1.0)
    }

    /// 一行可读读数，给日志与诊断面用。
    #[must_use]
    pub fn describe(&self, now: DateTime<Utc>, tuning: ThoughtTuning) -> String {
        format!(
            "thought[{}] {:.2} {:?}",
            self.source.as_str(),
            self.pressure_at(now, tuning),
            self.subject
        )
    }
}

/// 她此刻脑子里的一批念头（有界、去重、按压力排序）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThoughtSet {
    thoughts: Vec<Thought>,
}

impl ThoughtSet {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 收下一条念头。
    ///
    /// 同一个主题只留一条（按归一化后的主题去重）：**同一件事反复想起来不该变成
    /// 好几条念头**，那等于给它偷偷加权。新的那条若更抓人，替换旧的。
    pub fn insert(&mut self, thought: Thought, now: DateTime<Utc>, tuning: ThoughtTuning) {
        if let Some(existing) = self
            .thoughts
            .iter_mut()
            .find(|existing| existing.key() == thought.key())
        {
            if thought.pressure_at(now, tuning) <= existing.pressure_at(now, tuning) {
                return;
            }
            *existing = thought;
            return;
        }
        self.thoughts.push(thought);
        self.thoughts.sort_by(|left, right| {
            right
                .pressure_at(now, tuning)
                .total_cmp(&left.pressure_at(now, tuning))
                // 同分时按 key 定序，让结果可复现（与未结之事的激活同一条规矩）。
                .then_with(|| left.key().cmp(right.key()))
        });
        self.thoughts.truncate(MAX_THOUGHTS);
    }

    /// 把过期的那几条请出去。
    pub fn retain_alive(&mut self, now: DateTime<Utc>) {
        self.thoughts.retain(|thought| thought.is_alive_at(now));
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.thoughts.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.thoughts.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Thought> {
        self.thoughts.iter()
    }

    /// 此刻最抓她的那一条。
    #[must_use]
    pub fn strongest(&self, now: DateTime<Utc>, tuning: ThoughtTuning) -> Option<&Thought> {
        let _ = (now, tuning);
        self.thoughts.first()
    }

    /// 这一批念头合起来的压力（取最强的那条，不做加法）。
    ///
    /// **不做加法是有意的**：十条各 0.2 的念头加起来 2.0 会比一条 0.9 的还大，
    /// 于是"她今天想得有点多"会变成"她非说不可"——那是噪声，不是冲动。
    #[must_use]
    pub fn pressure(&self, now: DateTime<Utc>, tuning: ThoughtTuning) -> f32 {
        self.thoughts
            .iter()
            .map(|thought| thought.pressure_at(now, tuning))
            .fold(0.0_f32, f32::max)
    }

    /// 一行可读读数（最多前几条），给日志与诊断面用。
    #[must_use]
    pub fn describe(&self, now: DateTime<Utc>, tuning: ThoughtTuning) -> String {
        self.thoughts
            .iter()
            .map(|thought| thought.describe(now, tuning))
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

/// 这一轮她能想到什么——[`think`] 的全部输入。
///
/// 每一项都是 Core 已经装好的状态，没有一个是"为想而想"造出来的。
pub struct ThinkInput<'a> {
    /// 这一轮召回到的记忆。
    pub memories: &'a [Memory],
    /// 这一轮被激活的未结之事（见 [`crate::activate_open_loops`]）。
    pub open_loops: &'a [OpenLoopActivation],
    /// 还没消化的预测误差。
    pub prediction_errors: &'a [PredictionError],
    /// 她名下的目标。
    pub goals: &'a [Goal],
    /// 她此刻的状态。
    pub affect: AffectState,
    pub now: DateTime<Utc>,
}

/// **这一轮她想起来什么。纯函数，一次模型调用都没有。**
///
/// 七类来源各自成条，全部从 [`ThinkInput`] 里读出来：
///
/// - 召回的记忆 → `MemoryRecall`
/// - 被激活的未结之事 → `OpenLoop`
/// - 没消化的预测误差 → `Prediction`（误差越大越抓她）
/// - 未完成的目标 → `Goal`
/// - 情绪够强 → `Affect`（把手上最重的那件事推到眼前）
/// - 好奇够高 → `Curiosity`
/// - 记忆与未结之事在字面上撞上 → `Association`
///
/// **情绪与好奇那两条不凭空造主题**：心里得先有件事，它们才有东西可推。什么都没
/// 想起来的时候，她就不想事——这是对的，不该为了"显得有内心活动"编一条出来。
#[must_use]
pub fn think(input: &ThinkInput<'_>, tuning: ThoughtTuning) -> ThoughtSet {
    let now = input.now;
    let mut set = ThoughtSet::new();

    for memory in input.memories {
        let salience = f32::from(memory.importance()) / 100.0;
        if let Ok(thought) = Thought::new(
            ThoughtSource::MemoryRecall,
            memory.content(),
            salience,
            1.0,
            now,
            Some(tuning.half_life),
        ) {
            set.insert(thought, now, tuning);
        }
    }

    for activation in input.open_loops {
        // 到点的那件更抓人：它已经该被提了。
        let urgency = if activation.due() { 1.0 } else { 0.8 };
        if let Ok(thought) = Thought::new(
            ThoughtSource::OpenLoop,
            activation.summary(),
            activation.activation() * urgency,
            1.0,
            now,
            Some(tuning.half_life),
        ) {
            set.insert(thought, now, tuning);
        }
    }

    for error in input.prediction_errors {
        let label = if error.outcome_label.is_empty() {
            "她原本以为会发生的事".to_owned()
        } else {
            error.outcome_label.clone()
        };
        let subject = format!("{}（{}）", label, error.outcome.as_str());
        if let Ok(thought) = Thought::new(
            ThoughtSource::Prediction,
            subject,
            error.magnitude,
            1.0,
            now,
            Some(tuning.half_life),
        ) {
            set.insert(thought, now, tuning);
        }
    }

    for goal in input
        .goals
        .iter()
        .filter(|goal| !goal.state().is_terminal())
    {
        if let Ok(thought) = Thought::new(
            ThoughtSource::Goal,
            goal.title(),
            0.6,
            1.0,
            now,
            Some(tuning.half_life),
        ) {
            set.insert(thought, now, tuning);
        }
    }

    // 情绪与好奇：借手上最重的那件事当主题，不自己编。
    let subject = input
        .open_loops
        .iter()
        .max_by(|left, right| left.activation().total_cmp(&right.activation()))
        .map(|activation| activation.summary().to_owned())
        .or_else(|| {
            input
                .memories
                .first()
                .map(|memory| memory.content().to_owned())
        });
    let intensity = input.affect.valence.abs().max(input.affect.arousal);
    if let Some(subject) = subject.as_deref() {
        if intensity >= tuning.affect_floor
            && let Ok(thought) = Thought::new(
                ThoughtSource::Affect,
                subject,
                intensity,
                0.7,
                now,
                Some(tuning.half_life),
            )
        {
            set.insert(thought, now, tuning);
        }
        if input.affect.curiosity >= tuning.curiosity_floor
            && let Ok(thought) = Thought::new(
                ThoughtSource::Curiosity,
                subject,
                input.affect.curiosity,
                0.7,
                now,
                Some(tuning.half_life),
            )
        {
            set.insert(thought, now, tuning);
        }
    }

    // 联想：**两件本来各说各的事，因为同一句话撞在一起。** 判据就是字面重合——
    // 真正的语义联想该由模型按需来做，不该在这里假装。
    for activation in input.open_loops {
        for memory in input.memories {
            if crate::mind::lexical_relevance(memory.content(), activation.summary()) > 0.0 {
                let subject = format!("{} ↔ {}", activation.summary(), memory.content());
                if let Ok(thought) = Thought::new(
                    ThoughtSource::Association,
                    subject,
                    activation
                        .activation()
                        .max(f32::from(memory.importance()) / 100.0),
                    1.0,
                    now,
                    Some(tuning.half_life),
                ) {
                    set.insert(thought, now, tuning);
                }
            }
        }
    }

    set.retain_alive(now);
    set
}

/// **从已有念头里再想一层**——把两件正在想的事连起来。
///
/// 这是唯一允许"念头生念头"的地方，也是它必须被拦住的地方。四道闸门一起判
/// （[`crate::state::tick::may_derive_thought`]）：深度没到顶、父念头够抓人、
/// 这一拍还有条数额度、父念头还没过期。额度用尽即刻返回，**不"再想一会儿"**。
///
/// 新念头比父念头轻（[`ThoughtTuning::derivation_gain`]）：顺着想下去该越来越淡，
/// 而不是越想越激动。判据仍是字面重合——真正的语义联想该由模型按需来做。
#[must_use]
pub fn think_deeper(
    thoughts: &ThoughtSet,
    now: DateTime<Utc>,
    tuning: ThoughtTuning,
    budget: crate::state::tick::TickBudget,
    spend: &mut crate::state::tick::TickSpend,
) -> Vec<Thought> {
    let list = thoughts.iter().collect::<Vec<_>>();
    let mut derived = Vec::new();
    for (index, parent) in list.iter().enumerate() {
        for other in list.iter().skip(index + 1) {
            if !crate::state::tick::may_derive_thought(
                parent,
                parent.depth(),
                budget,
                *spend,
                now,
                tuning,
            ) {
                // 深度到顶或额度用尽：链条就断在这里。
                if spend.thoughts_left(budget) == 0 {
                    return derived;
                }
                continue;
            }
            if crate::mind::lexical_relevance(parent.subject(), other.subject()) <= 0.0 {
                continue;
            }
            let salience = parent.salience().min(other.salience()) * tuning.derivation_gain;
            if salience < budget.min_thought_salience {
                continue;
            }
            let subject = format!("{} ↔ {}", parent.subject(), other.subject());
            let Ok(thought) =
                Thought::derived_from(parent, subject, salience, parent.relevance(), now)
            else {
                continue;
            };
            if spend.charge_thoughts(budget, 1).is_err() {
                return derived;
            }
            derived.push(thought);
        }
    }
    derived
}

/// **念头把这一轮的知觉抬一档。**
///
/// 与未结之事那条（[`crate::motivation::open_loop::escalate_attention`]）同一条界线：
///
/// - **只抬不压**：已经在 `Attend` / `MustHandle` 的原样返回；
/// - **最多抬到 `Attend`**：念头永远不产出 `MustHandle`——"她在想这件事"不是
///   "这话是冲她说的"；
/// - **要真的够抓她**（[`ThoughtTuning::attention_pressure`]）：想过一下不算。
#[must_use]
pub fn escalate_attention_from_thoughts(
    base: AttentionResult,
    thoughts: &ThoughtSet,
    now: DateTime<Utc>,
    tuning: ThoughtTuning,
) -> AttentionResult {
    if !matches!(
        base.disposition,
        AttentionDisposition::Ignore | AttentionDisposition::ObserveOnly
    ) {
        return base;
    }
    if thoughts.pressure(now, tuning) < tuning.attention_pressure {
        return base;
    }
    AttentionResult {
        disposition: AttentionDisposition::Attend,
        reason: AttentionReason::RelevantEvent,
        salience: base.salience.max(70),
    }
}

/// 一批念头的合压力（取最强的那条）。
#[must_use]
pub fn thoughts_pressure(thoughts: &[Thought], now: DateTime<Utc>, tuning: ThoughtTuning) -> f32 {
    thoughts
        .iter()
        .map(|thought| thought.pressure_at(now, tuning))
        .fold(0.0_f32, f32::max)
}

/// 同一件事，但从切片算起——运行时手里是 `PlannerInput.thoughts`，不是集合类型。
#[must_use]
pub fn expression_pressure_of(
    thoughts: &[Thought],
    now: DateTime<Utc>,
    tuning: ThoughtTuning,
) -> f32 {
    let raw = thoughts_pressure(thoughts, now, tuning) * tuning.expression_gain;
    raw.clamp(0.0, tuning.expression_ceiling.min(1.0))
}

/// 念头的压力怎么折进表达冲动：抬多少 `unresolved`。
///
/// 这是"念头可能产生 ExpressionDrive"的那一步，也是**唯一**允许念头影响决策的
/// 地方。它改的是一个因子，不是一个决定。
#[must_use]
pub fn expression_pressure(
    thoughts: &ThoughtSet,
    now: DateTime<Utc>,
    tuning: ThoughtTuning,
) -> f32 {
    expression_pressure_of(&thoughts.thoughts, now, tuning)
}

/// 主题归一化：小写 + 去掉所有空白，用于去重与稳定排序。
fn normalized(subject: &str) -> String {
    subject
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("")
}

fn clamp_unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpenLoopId;
    use crate::identity::{ConversationId, GoalId};
    use crate::memory::{MemoryDraft, MemoryKind, MemoryScope};
    use crate::prediction::{ExpectationOutcome, PredictionDomain};
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 17, 12, 0, 0).unwrap()
    }

    fn memory(text: &str, importance: u8) -> Memory {
        let draft = MemoryDraft::new(
            MemoryScope::Conversation(ConversationId::new()),
            MemoryKind::Fact,
            text,
            now(),
        )
        .expect("valid memory")
        .with_importance(importance)
        .expect("bounded importance");
        Memory::from_draft(crate::MemoryId::new(), &draft, now()).expect("memory")
    }

    fn activation(summary: &str, activation: f32, due: bool) -> OpenLoopActivation {
        OpenLoopActivation::new(OpenLoopId::new(), activation, due, None, summary)
            .expect("valid activation")
    }

    fn error(magnitude: f32) -> PredictionError {
        PredictionError {
            domain: PredictionDomain::Social,
            outcome: ExpectationOutcome::Contradicted,
            confidence: 0.8,
            magnitude,
            direction: -1.0,
            scope: crate::executive::ExecutiveScope::Global,
            observed: crate::prediction::ObservedReality::Nothing,
            correlation: crate::prediction::PredictionCorrelation {
                expectation_id: crate::executive::ExpectationId::new(),
                action_id: crate::action::action::ActionId::new(),
                trace_root: None,
            },
            outcome_label: "他会回话".to_owned(),
            subject: crate::ExpectationSubject::Other {
                label: "他会回话".to_owned(),
            },
            observed_at: now(),
        }
    }

    fn input<'a>(
        memories: &'a [Memory],
        open_loops: &'a [OpenLoopActivation],
        errors: &'a [PredictionError],
    ) -> ThinkInput<'a> {
        ThinkInput {
            memories,
            open_loops,
            prediction_errors: errors,
            goals: &[],
            affect: AffectState::default(),
            now: now(),
        }
    }

    /// **记忆被召回就会变成一条念头。**
    #[test]
    fn a_recalled_memory_becomes_a_thought() {
        let memories = vec![memory("她说过那本书很难读", 70)];
        let set = think(&input(&memories, &[], &[]), ThoughtTuning::default());
        assert_eq!(set.len(), 1);
        let thought = set.iter().next().expect("thought");
        assert_eq!(thought.source(), ThoughtSource::MemoryRecall);
        assert!(thought.subject().contains("那本书"));
        assert!(thought.pressure_at(now(), ThoughtTuning::default()) > 0.0);
    }

    /// **七类来源各自成条，而且都说得出来处。**
    #[test]
    fn every_source_produces_its_own_kind_of_thought() {
        // 两件**不同**的事，但有字面重合——联想那条正需要这个形状；主题相同的话
        // 它们会按去重规则合成一条。
        let memories = vec![memory("他上次也答应过今晚回话", 60)];
        let loops = vec![activation("他答应今晚回话", 0.9, true)];
        let errors = vec![error(0.8)];
        let goal = Goal::from_draft(
            GoalId::new(),
            &crate::motivation::goal::GoalDraft::new(
                crate::Owner::Global,
                crate::motivation::goal::GoalKind::Personal,
                "把那本书写完",
            )
            .expect("draft"),
            now(),
        )
        .expect("goal");
        let goals = [goal];
        let mut view = input(&memories, &loops, &errors);
        view.goals = &goals;
        view.affect = AffectState {
            valence: -0.7,
            arousal: 0.8,
            curiosity: 0.9,
            ..AffectState::default()
        };
        let set = think(&view, ThoughtTuning::default());
        let sources = set.iter().map(Thought::source).collect::<Vec<_>>();
        // 情绪与好奇那两条**借最强的那件事当主题**，因此会与它按主题合并成一条
        // ——这是有意的：同一件事反复想起来不该变成好几条念头（那等于偷偷加权）。
        // 所以这里钉的是"结构上各自独立"的那五类。
        for expected in [
            ThoughtSource::MemoryRecall,
            ThoughtSource::OpenLoop,
            ThoughtSource::Prediction,
            ThoughtSource::Goal,
            ThoughtSource::Association,
        ] {
            assert!(
                sources.contains(&expected),
                "少了 {:?} 这一类：{sources:?}",
                expected
            );
        }
        // 联想那条把两件事连在一起说。
        let association = set
            .iter()
            .find(|thought| thought.source() == ThoughtSource::Association)
            .expect("association");
        assert!(association.subject().contains('↔'));
    }

    /// **情绪与好奇不凭空造主题**：心里没有事的时候，她就不想事。
    #[test]
    fn affect_and_curiosity_need_something_to_be_about() {
        let mut view = input(&[], &[], &[]);
        view.affect = AffectState {
            valence: -1.0,
            arousal: 1.0,
            curiosity: 1.0,
            ..AffectState::default()
        };
        let set = think(&view, ThoughtTuning::default());
        assert!(
            set.is_empty(),
            "没有可想的主题时不该编一条念头出来：{:?}",
            set.describe(now(), ThoughtTuning::default())
        );
    }

    /// **同一件事反复想起来不该变成好几条念头。**
    #[test]
    fn the_same_subject_is_kept_once_and_the_set_is_bounded() {
        let tuning = ThoughtTuning::default();
        let mut set = ThoughtSet::new();
        for index in 0..(MAX_THOUGHTS * 3) {
            let thought = Thought::new(
                ThoughtSource::MemoryRecall,
                format!("第 {index} 件事"),
                0.5,
                1.0,
                now(),
                Some(tuning.half_life),
            )
            .expect("thought");
            set.insert(thought, now(), tuning);
        }
        assert_eq!(set.len(), MAX_THOUGHTS, "念头集合必须有界");

        let duplicate = Thought::new(
            ThoughtSource::Curiosity,
            "第 0 件事",
            0.9,
            1.0,
            now(),
            Some(tuning.half_life),
        )
        .expect("thought");
        let before = set.len();
        set.insert(duplicate, now(), tuning);
        assert_eq!(set.len(), before, "同一主题只留一条");
    }

    /// **念头会过期。** 它是"此刻在想的"，不是"记得的"。
    #[test]
    fn a_thought_expires_and_stops_pushing() {
        let tuning = ThoughtTuning::default();
        let thought = Thought::new(
            ThoughtSource::OpenLoop,
            "她还没回我",
            0.9,
            1.0,
            now(),
            Some(Duration::minutes(30)),
        )
        .expect("thought");
        let later = now() + Duration::hours(1);
        assert!(thought.is_alive_at(now()));
        assert!(!thought.is_alive_at(later));
        assert_eq!(thought.pressure_at(later, tuning), 0.0);

        let mut set = ThoughtSet::new();
        set.insert(thought, now(), tuning);
        set.retain_alive(later);
        assert!(set.is_empty());
    }

    /// **压力随时间减半，走的是全 crate 唯一那条衰减曲线。**
    #[test]
    fn pressure_halves_over_the_half_life() {
        let tuning = ThoughtTuning::default();
        let thought = Thought::new(ThoughtSource::Prediction, "他没回话", 1.0, 1.0, now(), None)
            .expect("thought");
        let fresh = thought.pressure_at(now(), tuning);
        let halved = thought.pressure_at(now() + tuning.half_life, tuning);
        assert!(
            (halved - fresh / 2.0).abs() < 0.02,
            "半衰期过后该剩一半：{fresh} -> {halved}"
        );
        assert_eq!(thought.source().weight(tuning), 1.0, "被现实打脸最抓人");
    }

    /// **念头能把知觉抬一档，但永远抬不到"必须处理"。**
    #[test]
    fn thoughts_lift_attention_but_never_to_must_handle() {
        let tuning = ThoughtTuning::default();
        let background = AttentionResult {
            disposition: AttentionDisposition::ObserveOnly,
            reason: AttentionReason::BackgroundObservation,
            salience: 20,
        };
        let mut set = ThoughtSet::new();
        set.insert(
            Thought::new(
                ThoughtSource::Prediction,
                "他没回话",
                0.95,
                1.0,
                now(),
                None,
            )
            .expect("thought"),
            now(),
            tuning,
        );
        let lifted = escalate_attention_from_thoughts(background, &set, now(), tuning);
        assert_eq!(lifted.disposition, AttentionDisposition::Attend);
        assert_ne!(lifted.disposition, AttentionDisposition::MustHandle);

        // 想过一下不算：压力不够时一点都不动。
        let mut faint = ThoughtSet::new();
        faint.insert(
            Thought::new(ThoughtSource::Goal, "写那本书", 0.2, 1.0, now(), None).expect("thought"),
            now(),
            tuning,
        );
        assert_eq!(
            escalate_attention_from_thoughts(background, &faint, now(), tuning).disposition,
            AttentionDisposition::ObserveOnly
        );
        assert_eq!(
            escalate_attention_from_thoughts(background, &ThoughtSet::new(), now(), tuning)
                .disposition,
            AttentionDisposition::ObserveOnly
        );

        // 只抬不压。
        for disposition in [
            AttentionDisposition::Attend,
            AttentionDisposition::MustHandle,
        ] {
            let base = AttentionResult {
                disposition,
                reason: AttentionReason::DirectConversation,
                salience: 100,
            };
            assert_eq!(
                escalate_attention_from_thoughts(base, &set, now(), tuning),
                base
            );
        }
    }

    /// **念头只推动一个因子，不做一个决定。**
    ///
    /// 它给的是一份压力（折进 `unresolved`），不是一个"要不要说"的答案——
    /// 说与不说仍然在 Executive 与表达判定手里。
    #[test]
    fn thoughts_only_push_a_factor() {
        let tuning = ThoughtTuning::default();
        let mut set = ThoughtSet::new();
        set.insert(
            Thought::new(ThoughtSource::Prediction, "他没回话", 1.0, 1.0, now(), None)
                .expect("thought"),
            now(),
            tuning,
        );
        let pressure = expression_pressure(&set, now(), tuning);
        assert!(pressure > 0.0 && pressure <= 1.0, "压力={pressure}");
        assert!(
            pressure <= tuning.expression_ceiling,
            "念头单独抬不过旁听闸门：{pressure} > {}",
            tuning.expression_ceiling
        );
        assert_eq!(
            expression_pressure(&ThoughtSet::new(), now(), tuning),
            0.0,
            "没有念头就没有这一份压力"
        );
    }

    /// **念头是算出来的，不是模型生成的。**
    ///
    /// 同一份状态跑两次必须一模一样——这条测试守着"不许每个 tick 让 LLM 写一段
    /// 内心戏"那条规矩：`think` 的签名里根本没有模型，输出只由输入决定。
    #[test]
    fn thinking_is_pure_and_never_calls_a_model() {
        let memories = vec![memory("她说她喜欢猫", 80)];
        let loops = vec![activation("她还欠我一个答复", 0.7, false)];
        let errors = vec![error(0.6)];
        let view = input(&memories, &loops, &errors);
        let first = think(&view, ThoughtTuning::default());
        let second = think(&view, ThoughtTuning::default());
        assert_eq!(first, second, "同样的状态必须想出同样的念头");
    }

    /// **念头可以从念头里长出来，但不会无限长下去。**
    ///
    /// 这是"禁止 Thought → Thought → Thought → …"那条要求的落点：深度上限一到，
    /// 链条断在那里；就算深度没到，条数预算也会把这一拍封顶。
    #[test]
    fn derived_thoughts_stop_at_the_depth_limit_and_the_budget() {
        use crate::state::tick::{TickBudget, TickKind, TickSpend};
        let tuning = ThoughtTuning::default();
        let now = now();
        let mut set = ThoughtSet::new();
        for subject in [
            "他答应今晚回话",
            "今晚回话这件事他忘了",
            "今晚的约定还算不算",
        ] {
            set.insert(
                Thought::new(ThoughtSource::OpenLoop, subject, 0.9, 1.0, now, None)
                    .expect("thought"),
                now,
                tuning,
            );
        }

        let budget = TickBudget::for_kind(TickKind::Reflection);
        let mut spend = TickSpend::default();
        let first = think_deeper(&set, now, tuning, budget, &mut spend);
        assert!(!first.is_empty(), "字面重合的两条念头该能连起来");
        assert!(first.iter().all(|thought| thought.depth() == 1));
        assert!(
            first.iter().all(|thought| thought.salience() < 0.9),
            "顺着想下去该越来越轻"
        );

        // 把派生出来的也放进心里，再想一层——深度到顶就必须停下。
        for thought in &first {
            set.insert(thought.clone(), now, tuning);
        }
        let mut deeper = Vec::new();
        for _ in 0..8 {
            let next = think_deeper(&set, now, tuning, budget, &mut spend);
            if next.is_empty() {
                break;
            }
            for thought in &next {
                set.insert(thought.clone(), now, tuning);
                deeper.push(thought.depth());
            }
        }
        assert!(
            deeper
                .iter()
                .all(|depth| *depth <= budget.max_thought_depth),
            "深度不该越过上限：{deeper:?}"
        );
        assert!(
            spend.thoughts <= budget.thoughts,
            "这一拍想出来的念头数不该超预算：{} > {}",
            spend.thoughts,
            budget.thoughts
        );

        // 预算归零的那一刻，再想一层什么都长不出来。
        let exhausted = TickBudget {
            thoughts: 0,
            ..TickBudget::for_kind(TickKind::Reflection)
        };
        assert!(
            think_deeper(&set, now, tuning, exhausted, &mut TickSpend::default()).is_empty(),
            "没有额度就不该再想"
        );
    }

    /// **够不着门槛、或已经过期的念头都不会再往外长。**
    #[test]
    fn faint_or_expired_thoughts_do_not_spawn_more() {
        use crate::state::tick::{TickBudget, TickKind, TickSpend};
        let tuning = ThoughtTuning::default();
        let now = now();
        let mut set = ThoughtSet::new();
        for (subject, salience) in [("那件小事", 0.05), ("小事一桩", 0.05)] {
            set.insert(
                Thought::new(ThoughtSource::Goal, subject, salience, 1.0, now, None)
                    .expect("thought"),
                now,
                tuning,
            );
        }
        let budget = TickBudget::for_kind(TickKind::Reflection);
        assert!(
            think_deeper(&set, now, tuning, budget, &mut TickSpend::default()).is_empty(),
            "太轻的念头不该再长出新的"
        );

        // 过期之后连父念头自己都不算了。
        let expired = Thought::new(
            ThoughtSource::OpenLoop,
            "早该结束的事",
            0.95,
            1.0,
            now - Duration::hours(4),
            Some(Duration::minutes(1)),
        )
        .expect("thought");
        let mut stale = ThoughtSet::new();
        stale.insert(expired, now - Duration::hours(4), tuning);
        assert!(
            think_deeper(&stale, now, tuning, budget, &mut TickSpend::default()).is_empty(),
            "过期念头不再派生"
        );
    }

    /// 规则表本身要过关。
    #[test]
    fn the_tuning_validates() {
        let tuning = ThoughtTuning::default();
        assert!(tuning.validate().is_ok());
        assert_eq!(
            ThoughtTuning {
                half_life: Duration::zero(),
                ..tuning
            }
            .validate(),
            Err(ThoughtError::ZeroLifetime)
        );
        assert_eq!(
            ThoughtTuning {
                expression_gain: 1.5,
                ..tuning
            }
            .validate(),
            Err(ThoughtError::OutOfRange {
                field: "expression_gain"
            })
        );
        assert!(
            tuning.expression_ceiling < 0.15,
            "念头单独能抬到的高度必须低于旁听闸门（expectation_pressure_gain）"
        );
        // 主题空的念头不是念头。
        assert_eq!(
            Thought::new(ThoughtSource::Goal, "   ", 0.5, 1.0, now(), None),
            Err(ThoughtError::EmptySubject)
        );
    }
}
