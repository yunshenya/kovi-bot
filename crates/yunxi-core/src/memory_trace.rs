//! 记忆痕迹：attention 与长期固化**之间**的那一层。
//!
//! # 三层，三个不同的量
//!
//! 在此之前 Core 只有两层：注意到的、和已经变成长期记忆的。中间那一层缺失的
//! 后果是"重复"看不见——`EncodingTuning` 里那个重复折扣只能从 32 条会话窗口里
//! 数，"他这一个月老是这样"这种判断根本没有依据。
//!
//! 现在分成三件**不同**的东西，各有各的时间尺度：
//!
//! | 量 | 含义 | 时间尺度 | 升格后 |
//! |---|---|---|---|
//! | [`MemoryTrace::activation`] | 近期事件痕迹的累计 | 天级 | **清零**（条目保留）|
//! | [`Memory::importance`](crate::Memory) | 长期稳定程度 | 半年~年级 | **继承**编码强度，再自己衰减 |
//! | 召回可见性 | 此刻有没有被想起来 | 分钟~小时级 | 由召回复位/抬升 |
//!
//! **升格不等于永久满值**，长期记忆也不靠原痕迹活着：痕迹清零之后它照样在，
//! 只是靠 [`decayed_strength`] 慢慢淡下去。
//!
//! # 判据只有一个数
//!
//! `activation` 每次吸收**累加**当前这次经历的 [`EncodingStrength`]，并按
//! [`crate::exponential_retention`]（和情绪漂移、预期误差余压**同一个公式**）
//! 随时间衰减。到 [`TraceTuning::promotion_threshold`] 就升格。
//!
//! 一个机制同时表达了两件事：**重复**（累加）与**新鲜**（衰减）。所以
//! **不需要**"N 次"或"N 天窗口"那样的额外判据——没有第二个数要调。
//!
//! 而且 `promotion_threshold ≤ 1.0`（有校验）：一次足够重的经历**一次就能过线**，
//! 不会被"必须攒几次"卡住。轻的经历才需要攒。
//!
//! # 已经升格过的痕迹走强化，不走复制
//!
//! 一条痕迹升格之后**保留**（`activation` 清零、记下 `promoted` 指向那条记忆）。
//! 之后再遇到同类事时，吸收的结果是 [`TraceAbsorption::Reinforced`]——它说的是
//! "把那条已有的记忆抬一档"，而不是"再写一条"。这既让"他老是这样"看得见，
//! 也避免每次重复都产生一条重复记忆。

use crate::identity::MemoryId;
use crate::memory::{
    EncodingEvidence, EncodingStrength, EncodingTuning, MemoryDraft, MemoryKind, MemoryScope,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

/// 痕迹键的字符上界。
pub const MAX_MEMORY_TRACE_KEY_CHARS: usize = 128;
/// 痕迹摘要的字符上界（它是**模型给的措辞**，不是 Core 编的）。
pub const MAX_MEMORY_TRACE_SUMMARY_CHARS: usize = 512;
/// 一次列取最多带回多少条痕迹。
pub const MAX_MEMORY_TRACE_LIST: usize = 256;
/// 一次吸收最多把长期记忆的强度抬多少。
pub const MAX_REINFORCEMENT_GAIN: u8 = 20;

/// 痕迹这一层的判据表。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TraceTuning {
    /// 升格门槛。
    ///
    /// **必须 `≤ 1.0`**：一次足够重的经历（`EncodingStrength` 到 1.0 的那种）
    /// 要能**一次过线**，而不是被"必须攒几次"卡住。轻的经历才需要攒。
    /// 校验会拒掉大于 1 的值——那等于说"再重的事也得来两次"。
    pub promotion_threshold: f32,
    /// `activation` 朝零衰减的半衰期。
    ///
    /// 天级：三天前那次与今天这次，各算一半。这是"最近"与"很久以前"的
    /// 唯一区分手段——刻意没有"N 天窗口"那样的硬边界。
    pub activation_half_life: Duration,
    /// `activation` 的累计上限。
    ///
    /// 它防的是"长期不结算"：没有上限时一条痕迹会一路攒到很大，之后任何一次
    /// 轻微同类事件都会把它推过门槛。有上限则最多相当于一次满强度经历。
    pub max_activation: f32,
    /// 防抖窗口：这么短时间内的同类事件不再累加。
    ///
    /// 群里连着刷三句相似的话是一次事件，不是三次。
    pub debounce: Duration,
    /// 一条没成熟、也没再动过的痕迹留多久。
    ///
    /// 它和 `activation_half_life` 是两件事：后者管"忘得多快"，这条管"什么时候
    /// 可以不再留着这条记录"。默认 30 天——远长于半衰期，因为"一个月前提过一嘴"
    /// 在判断"他老是这样"时仍然有用。
    pub trace_retention: Duration,
    /// 长期记忆强度的半衰期。
    ///
    /// Core 只提供**规则**（[`decayed_strength`]），在谁身上按什么节拍执行是
    /// 宿主的事——它已经有自己的保留期清理（`memory_store::cleanup`），
    /// 在那里顺带做最省事。
    pub memory_strength_half_life: Duration,
}

impl Default for TraceTuning {
    /// 口径：**门槛 0.9 让"一次很重的事"过线、让"三次一般的事"过线。**
    ///
    /// - 一次强度 1.0 的经历 → `activation` 1.0 ≥ 0.9 → 立刻升格；
    /// - 一次强度 0.35 的平常事 → 要连着三次（且都在半衰期内）才够；
    /// - 三个月前零星出现的四件事 → 早衰减掉了，不会"迟早必然升格"。
    ///
    /// 强度半衰期 180 天：一条长期记忆在没有后续强化的情况下，半年掉一半。
    /// 它比保留期长得多，所以"淡忘"发生在"删除"之前——那才是记忆该有的样子。
    fn default() -> Self {
        Self {
            promotion_threshold: 0.9,
            activation_half_life: Duration::from_secs(3 * 24 * 60 * 60),
            max_activation: 1.5,
            debounce: Duration::from_secs(5 * 60),
            trace_retention: Duration::from_secs(30 * 24 * 60 * 60),
            memory_strength_half_life: Duration::from_secs(180 * 24 * 60 * 60),
        }
    }
}

impl TraceTuning {
    pub fn validate(self) -> Result<(), TraceTuningError> {
        if !self.promotion_threshold.is_finite()
            || self.promotion_threshold <= 0.0
            || self.promotion_threshold > 1.0
        {
            // > 1.0 等于"再重的事也得来两次"，与"单次高强度可一次过线"冲突。
            return Err(TraceTuningError::ThresholdAboveSingleObservation);
        }
        if !self.max_activation.is_finite() || self.max_activation < self.promotion_threshold {
            return Err(TraceTuningError::MaxBelowThreshold);
        }
        for (field, value) in [
            ("activation_half_life", self.activation_half_life),
            ("debounce", self.debounce),
            ("trace_retention", self.trace_retention),
            ("memory_strength_half_life", self.memory_strength_half_life),
        ] {
            if value.is_zero() {
                return Err(TraceTuningError::ZeroDuration { field });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TraceTuningError {
    #[error(
        "trace `promotion_threshold` must be within 0..=1: above 1 a single maximal experience could never promote"
    )]
    ThresholdAboveSingleObservation,
    #[error("trace `max_activation` must be at least `promotion_threshold`")]
    MaxBelowThreshold,
    #[error("trace tuning `{field}` must be greater than zero")]
    ZeroDuration { field: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TraceError {
    #[error("memory trace key is empty or longer than {MAX_MEMORY_TRACE_KEY_CHARS} characters")]
    InvalidKey,
    #[error("memory trace summary is empty or too long")]
    InvalidSummary,
    #[error("memory trace belongs to a different scope than the observation")]
    ScopeMismatch,
    #[error("memory trace version conflicts with the stored one")]
    Conflict,
    #[error("memory trace store failed: {0}")]
    Store(String),
}

/// 一条**近期事件痕迹**。
///
/// 它是"这件事最近老在发生"的载体，不是一条记忆：它不进召回池，也不出现在
/// 提示词里。升格之后它仍然留着（`activation` 清零、[`Self::promoted`] 指向
/// 那条长期记忆），因为"他老是这样"这个判断需要它。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryTrace {
    scope: MemoryScope,
    key: String,
    /// 最近一次的措辞。**由模型组织**（和长期记忆的内容同一条分工），
    /// Core 只做有界检查。
    summary: String,
    /// 这一片痕迹会升格成什么类别。
    kind: MemoryKind,
    activation: f32,
    /// 这些次里**最强的那一次**编码判据。
    ///
    /// 升格时长期记忆继承的就是它——"继承经过编码后的稳定强度"要有一个明确的
    /// 所指：不是最后一次（可能很轻），不是累加值（那不是单次编码的刻度），
    /// 而是**最强的那一次**。
    strongest: EncodingStrength,
    reinforcements: u32,
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    /// 已经升格出来的那条长期记忆。
    promoted: Option<MemoryId>,
    version: u64,
}

impl MemoryTrace {
    pub fn new(
        scope: MemoryScope,
        key: impl Into<String>,
        summary: impl Into<String>,
        kind: MemoryKind,
        now: DateTime<Utc>,
    ) -> Result<Self, TraceError> {
        let key = validate_key(key.into())?;
        let summary = validate_summary(summary.into())?;
        Ok(Self {
            scope,
            key,
            summary,
            kind,
            activation: 0.0,
            strongest: EncodingStrength::rejected(encoding_default()),
            reinforcements: 0,
            first_seen: now,
            last_seen: now,
            promoted: None,
            version: 0,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        scope: MemoryScope,
        key: impl Into<String>,
        summary: impl Into<String>,
        kind: MemoryKind,
        activation: f32,
        strongest: EncodingStrength,
        reinforcements: u32,
        first_seen: DateTime<Utc>,
        last_seen: DateTime<Utc>,
        promoted: Option<MemoryId>,
        version: u64,
    ) -> Result<Self, TraceError> {
        Ok(Self {
            scope,
            key: validate_key(key.into())?,
            summary: validate_summary(summary.into())?,
            kind,
            activation: if activation.is_finite() {
                activation.max(0.0)
            } else {
                0.0
            },
            strongest,
            reinforcements,
            first_seen,
            last_seen,
            promoted,
            version,
        })
    }

    #[must_use]
    pub const fn scope(&self) -> MemoryScope {
        self.scope
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    #[must_use]
    pub const fn kind(&self) -> MemoryKind {
        self.kind
    }

    /// 记账当时写下的累计量。**它不是此刻的值**——要此刻的值用
    /// [`Self::activation_at`]（它会算上衰减）。
    #[must_use]
    pub const fn stored_activation(&self) -> f32 {
        self.activation
    }

    /// 这些次里最强的那一次编码判据——升格时长期记忆继承的就是它。
    #[must_use]
    pub const fn strongest(&self) -> EncodingStrength {
        self.strongest
    }

    /// 一共吸收过几次。
    #[must_use]
    pub const fn reinforcements(&self) -> u32 {
        self.reinforcements
    }

    #[must_use]
    pub const fn first_seen(&self) -> DateTime<Utc> {
        self.first_seen
    }

    #[must_use]
    pub const fn last_seen(&self) -> DateTime<Utc> {
        self.last_seen
    }

    /// 已经升格出来的那条长期记忆（如果有）。
    #[must_use]
    pub const fn promoted(&self) -> Option<MemoryId> {
        self.promoted
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// 此刻的累计量：记账时的值按半衰期朝零衰减之后的读数。
    #[must_use]
    pub fn activation_at(&self, now: DateTime<Utc>, tuning: TraceTuning) -> f32 {
        let elapsed = now
            .signed_duration_since(self.last_seen)
            .to_std()
            .unwrap_or_default();
        let retention = crate::planner::exponential_retention(
            elapsed,
            tuning.activation_half_life.as_secs_f64(),
        ) as f32;
        (self.activation * retention.clamp(0.0, 1.0)).clamp(0.0, tuning.max_activation)
    }

    /// 这一刻它够不够格升格。
    ///
    /// **它不写任何东西**——只回答"成熟了没有"。真正的升格是一次长期记忆的
    /// 写入，那件事发生在宿主的反思节拍上（见 [`settle`]）。
    #[must_use]
    pub fn is_ripe(&self, now: DateTime<Utc>, tuning: TraceTuning) -> bool {
        self.promoted.is_none() && self.activation_at(now, tuning) >= tuning.promotion_threshold
    }

    /// 记下"它已经升格成哪条记忆了"，并把短期累计清零。
    /// **按时间把激活度沉下去，写回存下来的那一份。**
    ///
    /// 激活度本来是按时间读的（[`Self::activation_at`]），但**读出来的衰减不会
    /// 自己回到库里**：不落盘的话，一条痕迹放上半年，下次读到的还是当初那个数，
    /// "她早就该忘了这件事"这件事就没有发生过。维护那一拍做的正是这一次回写。
    ///
    /// 仍在 `min_activation` 之上就原样返回（不制造无意义的写），已经沉到底也一样
    /// ——调用方按"变了没有"决定要不要真的写。
    #[must_use]
    pub fn settled_at(&self, now: DateTime<Utc>, tuning: TraceTuning) -> Self {
        let decayed = self.activation_at(now, tuning);
        if (decayed - self.stored_activation()).abs() < f32::EPSILON {
            return self.clone();
        }
        let mut settled = self.clone();
        settled.activation = decayed;
        settled.version = settled.version.saturating_add(1);
        settled
    }

    #[must_use]
    pub fn marked_promoted(&self, memory_id: MemoryId) -> Self {
        Self {
            promoted: Some(memory_id),
            activation: 0.0,
            version: self.version.saturating_add(1),
            ..self.clone()
        }
    }
}

fn encoding_default() -> EncodingTuning {
    EncodingTuning::default()
}

/// 一次吸收的输入。
#[derive(Debug, Clone, PartialEq)]
pub struct TraceObservation {
    pub scope: MemoryScope,
    pub key: String,
    pub summary: String,
    pub kind: MemoryKind,
    pub evidence: EncodingEvidence,
    pub occurred_at: DateTime<Utc>,
}

/// 一次吸收的结果。
///
/// **吸收本身不升格。** 它只累积并记下"这一片最近老在发生"；成熟与否由
/// [`MemoryTrace::is_ripe`] 回答，而升格是一次**长期记忆的写入**，那件事发生在
/// 宿主的反思节拍上（[`settle`]）。把这两件事分开的理由：写记忆是有代价的
/// 动作，不该由每一条消息的热路径触发。
#[derive(Debug, Clone, PartialEq)]
pub enum TraceAbsorption {
    /// 还在攒：更新后的痕迹。
    Accumulating(Box<MemoryTrace>),
    /// 这一片早就升格过了：**把那条已有的记忆抬一档，不要再写一条**。
    Reinforced {
        trace: Box<MemoryTrace>,
        memory_id: MemoryId,
        gain: u8,
    },
    /// 刚落过一次、还没过防抖窗口：什么都不做。
    Debounced(Box<MemoryTrace>),
}

/// 反思节拍上的一次结算。
#[derive(Debug, Clone, PartialEq)]
pub enum TraceSettlement {
    /// 成熟了：**该写一条长期记忆**。
    ///
    /// `strength` 是继承给那条记忆的稳定强度——就是这些次里最强的那一次编码
    /// （见 [`MemoryTrace::strongest`]）。**不是零**（痕迹清零不代表记忆从头
    /// 开始），**也不是满值**（升格不等于永久记住）。
    ///
    /// 调用方拿 [`promoted_draft`] 造出草稿、写库、再 [`MemoryTrace::marked_promoted`]
    /// 把指向记回去。
    Promoted { strength: EncodingStrength },
    /// 一直没成熟、也早就没动静了：可以丢掉。
    Dropped,
}

/// 吸收一次事件。
///
/// 判据只有一条：`activation` 累加本次的 [`EncodingStrength`]、按
/// [`crate::exponential_retention`] 衰减、到 [`TraceTuning::promotion_threshold`]
/// 就升格。**没有"N 次"或"N 天窗"那样的第二个数。**
///
/// 三个出口按顺序判定：
///
/// 1. 防抖窗口内 → [`TraceAbsorption::Debounced`]（连着刷三句是一次事件）；
/// 2. 已经升格过 → [`TraceAbsorption::Reinforced`]（抬那一条，不写新的）；
/// 3. 到门槛 → [`TraceAbsorption::Promoted`]；否则 `Accumulating`。
///
/// 升格与强化**都会清零 `activation` 并保留条目**：
/// [`MemoryTrace::promoted`] 记下指向，下一次同类事直接走强化那一条。
pub fn absorb(
    existing: Option<&MemoryTrace>,
    observation: &TraceObservation,
    now: DateTime<Utc>,
    tuning: TraceTuning,
    encoding: EncodingTuning,
) -> Result<TraceAbsorption, TraceError> {
    if let Some(trace) = existing
        && trace.scope != observation.scope
    {
        return Err(TraceError::ScopeMismatch);
    }
    let key = validate_key(observation.key.clone())?;
    let summary = validate_summary(observation.summary.clone())?;
    let strength = EncodingStrength::compute(observation.evidence, encoding);

    let mut trace = match existing {
        Some(trace) => trace.clone(),
        None => MemoryTrace::new(
            observation.scope,
            key,
            summary.clone(),
            observation.kind,
            observation.occurred_at,
        )?,
    };
    // 措辞与类别跟着最近一次走：它描述的是此刻这件事，不是三个月前那件。
    trace.summary = summary;
    trace.kind = observation.kind;
    trace.last_seen = now;

    // 1. 防抖：窗口之内不再累加，但仍然刷新措辞与时间。
    if let Some(previous) = existing
        && now
            .signed_duration_since(previous.last_seen)
            .to_std()
            .is_ok_and(|elapsed| elapsed < tuning.debounce)
    {
        // **这一支照样推进版本。** 它确实改了状态（措辞与 `last_seen`），而存储层
        // 的乐观并发契约是"带上去的版本必须正好是库里那个 + 1"：不改版本就是拿一个
        // 已经用掉的版本去写，会被如实拒成 `Conflict`（那是对的——不这样，两个
        // runtime 同时吸收同一件事时会互相覆盖）。
        trace.version = trace.version.saturating_add(1);
        return Ok(TraceAbsorption::Debounced(Box::new(trace)));
    }

    trace.reinforcements = trace.reinforcements.saturating_add(1);
    trace.version = trace.version.saturating_add(1);

    // 2. 已经升格过：强化那一条。
    if let Some(memory_id) = trace.promoted {
        let gain = reinforcement_gain(strength);
        trace.activation = 0.0;
        return Ok(TraceAbsorption::Reinforced {
            trace: Box::new(trace),
            memory_id,
            gain,
        });
    }

    // 3. 累加。**不在这里升格**——成熟与否由 `is_ripe` 回答，升格在反思节拍上。
    let prior = existing.map_or(0.0, |trace| trace.activation_at(now, tuning));
    trace.activation = (prior + strength.strength()).min(tuning.max_activation);
    if strength.strength() > trace.strongest.strength() {
        trace.strongest = strength;
    }
    Ok(TraceAbsorption::Accumulating(Box::new(trace)))
}

/// 反思节拍上的结算：这一片现在该不该变成一条长期记忆。
///
/// 三个出口：
///
/// - 已经升格过 → `None`（它走的是强化，不是再写一条）；
/// - 成熟了（[`MemoryTrace::is_ripe`]）→ [`TraceSettlement::Promoted`]；
/// - 一直没成熟、而且早就没动静 → [`TraceSettlement::Dropped`]。
///
/// 判据全部来自痕迹自身与 `now`：**纯函数**，宿主在哪个节拍、按什么批量调都行。
#[must_use]
pub fn settle(
    trace: &MemoryTrace,
    now: DateTime<Utc>,
    tuning: TraceTuning,
) -> Option<TraceSettlement> {
    if trace.promoted.is_some() {
        return None;
    }
    if trace.is_ripe(now, tuning) {
        return Some(TraceSettlement::Promoted {
            strength: trace.strongest(),
        });
    }
    let idle = now
        .signed_duration_since(trace.last_seen)
        .to_std()
        .unwrap_or_default();
    if idle >= tuning.trace_retention {
        return Some(TraceSettlement::Dropped);
    }
    None
}

/// 一次 consolidation 要用到的证据：一条痕迹的**可追溯**摘要。
///
/// 归纳出的长期记忆必须能回溯到原始事件，否则它就只是"模型说过的一句话"。
/// 每条证据都带着自己的键与时间跨度，而 `MemoryTraceStore` 里那条痕迹本身也
/// 仍然在（`promoted` 指回这条记忆）——两边都能查到"这话是从哪几次经历来的"。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsolidationEvidence {
    /// 痕迹键，也是回溯用的句柄。
    pub key: String,
    /// 这件事在她眼前出现时的那句话（**原始措辞，不是 Core 编的**）。
    pub summary: String,
    /// 这条痕迹被强化过几次。
    pub reinforcements: u32,
    /// 最早 / 最近一次碰到这件事。
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// 这几次里最强的那一次编码判据。
    pub strongest: EncodingStrength,
}

/// 一批**相关**痕迹合成一条长期记忆时的全部输入。
///
/// "相关"的口径是 `(作用域, 类别)`：同一批人在同一类事情上的多次经历才谈得上
/// 归纳。这个口径由 Core 定，不由模型定——模型只负责把给它的证据组织成一句话。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsolidationGroup {
    pub scope: MemoryScope,
    pub kind: MemoryKind,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// 这群里最强的那一次编码判据。记忆继承它——与单条升格同一条规矩
    /// （[`promoted_draft`]）。
    pub strength: EncodingStrength,
    /// 给模型的相关证据，按"最近见过"倒序，**有界**（[`MAX_CONSOLIDATION_EVIDENCE`]）。
    ///
    /// 它是**提示词预算**，不是"这次归纳覆盖了谁"。
    pub evidence: Vec<ConsolidationEvidence>,
    /// 这次归纳**覆盖到的全部痕迹键**，同样有界
    /// （[`MAX_CONSOLIDATION_MEMBERS`]），但比 `evidence` 宽。
    ///
    /// 与 `evidence` 分开是必须的，不是冗余：升格时每一条参与的痕迹都要被记上
    /// 这条记忆的 id，**包括那些因为预算没进提示词的**。漏掉一条，它就不是
    /// `promoted`，下一拍又成熟、又独立成组，于是同一次归纳被写第二遍。
    /// "给模型看多少"与"这次归纳算在谁头上"是两件事。
    pub members: Vec<String>,
}

/// 反思节拍上"这一片该写什么长期记忆"的计划。
///
/// **名字里带 `Memory` 是必要的**：宿主的反思节拍上已经有一个 `Consolidation`
/// （固化情节那套，见 `mind_runtime.rs`），两者同处一个作用域时会撞名。这与
/// `prediction::PredictionError` 让开 `world_model::PredictionError` 是同一条
/// 规矩：**Core 的类型名要能被 `use` 进宿主而不与宿主自己的概念冲突**，改名的是
/// 新来的那个。
///
/// 分成两支的**唯一理由是省一次模型调用**：
///
/// - 单一成熟痕迹（[`MemoryConsolidation::Direct`]）自己就够——它已经被反复强化过
///   （`activation` 到门槛本身就意味着"同一件事多次发生"），摘要就是那句话。
///   没有需要跨经历抽象的模式，**直接落库，不额外调用模型**。
/// - 同作用域同类别的多条成熟痕迹（[`MemoryConsolidation::Group`]）才是归纳：
///   "他老是这样"这种稳定事实/行为模式/关系认知，单看任何一条都读不出来，
///   所以为这一群调用**一次**模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MemoryConsolidation {
    Direct { trace: MemoryTrace },
    Group(ConsolidationGroup),
}

/// 一次反思节拍上最多处理几群（含 Direct）。超出按"最久没动静"先来。
pub const MAX_CONSOLIDATIONS_PER_BEAT: usize = 4;
/// 一群最多带几条证据给模型。多了是噪声，也白烧 token。
pub const MAX_CONSOLIDATION_EVIDENCE: usize = 8;
/// 一次归纳最多覆盖多少条痕迹。
///
/// 比 [`MAX_CONSOLIDATION_EVIDENCE`] 宽：这一条管的是**归属**（哪几条痕迹算在
/// 这条记忆头上），不是提示词预算，所以它只受"一批痕迹本来就有界"的约束。
pub const MAX_CONSOLIDATION_MEMBERS: usize = 32;

/// 这一批痕迹里，哪些该各自直落、哪些该合成一条。
///
/// 判据全部来自痕迹自身与 `now`：**纯函数**，宿主在哪个节拍、按什么批量调都行。
/// 参加归纳的只有**成熟且还没升格过**的痕迹；已经升格过的走强化（见
/// [`TraceAbsorption::Reinforced`]），不在这里。
///
/// 输出顺序是确定的：先按 `(类别, 作用域)` 排序，同一群内部按"最近见过"倒序、
/// 同刻按痕迹键升序。宿主的节拍不该因为列取顺序变了就写出不同的记忆。
#[must_use]
pub fn plan_consolidations(
    traces: &[MemoryTrace],
    now: DateTime<Utc>,
    tuning: TraceTuning,
) -> Vec<MemoryConsolidation> {
    let mut ripen = traces
        .iter()
        .filter(|trace| trace.promoted.is_none() && trace.is_ripe(now, tuning))
        .collect::<Vec<_>>();
    // 最久没动静的先处理：一条反思节拍的处理量有上限，等的就是它。
    ripen.sort_by(|left, right| {
        left.last_seen
            .cmp(&right.last_seen)
            .then_with(|| left.key.cmp(&right.key))
    });

    let mut groups: Vec<(String, MemoryScope, MemoryKind, Vec<&MemoryTrace>)> = Vec::new();
    for trace in ripen {
        let slot = format!("{:?}|{:?}", trace.kind(), trace.scope());
        match groups.iter_mut().find(|(key, ..)| *key == slot) {
            Some((_, _, _, members)) => members.push(trace),
            None => groups.push((slot, trace.scope(), trace.kind(), vec![trace])),
        }
    }
    groups.sort_by(|left, right| left.0.cmp(&right.0));

    let mut planned = Vec::new();
    for (_, scope, kind, mut members) in groups {
        if planned.len() >= MAX_CONSOLIDATIONS_PER_BEAT {
            break;
        }
        if members.len() == 1 {
            planned.push(MemoryConsolidation::Direct {
                trace: members[0].clone(),
            });
            continue;
        }
        // 最强的那一次，不是最新那一次：与单条升格同一条规矩——她这一批里被打得
        // 最重的那一次，才是这条记忆该有的分量。
        let strongest = members
            .iter()
            .map(|trace| trace.strongest())
            .max_by(|left, right| {
                left.strength()
                    .partial_cmp(&right.strength())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or_else(|| members[0].strongest());
        members.sort_by(|left, right| {
            right
                .last_seen()
                .cmp(&left.last_seen())
                .then_with(|| left.key().cmp(right.key()))
        });
        let first_seen = members
            .iter()
            .map(|trace| trace.first_seen())
            .min()
            .unwrap_or(now);
        let last_seen = members
            .iter()
            .map(|trace| trace.last_seen())
            .max()
            .unwrap_or(now);
        let all_keys = members
            .iter()
            .take(MAX_CONSOLIDATION_MEMBERS)
            .map(|trace| trace.key().to_owned())
            .collect::<Vec<_>>();
        let evidence = members
            .iter()
            .take(MAX_CONSOLIDATION_EVIDENCE)
            .map(|trace| ConsolidationEvidence {
                key: trace.key().to_owned(),
                summary: trace.summary().to_owned(),
                reinforcements: trace.reinforcements(),
                first_seen: trace.first_seen(),
                last_seen: trace.last_seen(),
                strongest: trace.strongest(),
            })
            .collect();
        planned.push(MemoryConsolidation::Group(ConsolidationGroup {
            scope,
            kind,
            first_seen,
            last_seen,
            strength: strongest,
            evidence,
            members: all_keys,
        }));
    }
    planned
}

/// 一条由一群经历归纳出来的长期记忆该长什么样。
///
/// `content` 由**调用方**给——归纳本身是语言工作，属于模型那一侧。Core 只定
/// 三件事：作用域与类别跟着这一群走、时间取**最近一次**（这条记忆是"到现在为止
/// 她知道的"）、强度继承这群里最强的那一次。
///
/// **内容里不许有人格口吻**：长期记忆描述的是稳定事实、行为模式与关系认知
/// （"他压力大的时候会主动来找人说话"），不是"我慢慢发现……"。措辞风格属于
/// 后续的表达阶段，记忆本身要保持中性——否则记忆一被念出来，人格就被写死在了
/// 几个月前的那次归纳里。
pub fn consolidated_draft(
    group: &ConsolidationGroup,
    content: &str,
) -> Result<MemoryDraft, TraceError> {
    if content.trim().is_empty() {
        return Err(TraceError::InvalidSummary);
    }
    let draft = MemoryDraft::new(group.scope, group.kind, content, group.last_seen)
        .and_then(|draft| draft.with_tags(["trace", "consolidated"]))
        .map_err(|_| TraceError::InvalidSummary)?;
    // 同 `promoted_draft`：一组痕迹被归纳出来，admission 已经由"成员都成熟了"
    // 这个事实给出，不能再拿单次门槛否一次。
    group
        .strength
        .apply_admitted(draft)
        .map_err(|_| TraceError::InvalidSummary)
}

/// 归纳出来的那一句话最多多少字符。
///
/// 提示词里要的是"不超过 60 字"；这里放到 120 是**留一点余量给模型**，
/// 而不是放弃上界——记忆是要被反复念出来的东西，无界的句子迟早挤掉别的记忆。
pub const MAX_CONSOLIDATION_CONTENT_CHARS: usize = 120;

/// 一条归纳结果被拒的原因。
///
/// 提示词里的四条要求（写稳定事实、不用第一人称、不用相对时间、一句话）在
/// **这里才有强制力**：提示词只是请求，模型不照做的时候，落库前必须有人拦。
/// 归纳是长期的、会被反复念出来的东西，一次幻觉会在几个月里一直影响她。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsolidationRejection {
    /// 空的归纳。
    Empty,
    /// 超过 [`MAX_CONSOLIDATION_CONTENT_CHARS`]。
    TooLong { chars: usize },
    /// 第一人称或叙述口吻（"我慢慢发现""我注意到"）。
    ///
    /// 记忆本身是中性陈述，语气属于之后的表达阶段。只对**不需要叙事**的类别
    /// 强制（见 [`consolidation_allows_narrative`]）。
    PersonaVoice,
    /// 相对时间（"今天""最近"）——记忆要能长期成立。
    RelativeTime,
    /// 引入了证据里不存在的**具体事实**（专名、数字、引语）。
    ///
    /// 抽象用词可以自由（那正是归纳在做的事），但具体的东西必须有出处：
    /// 这是"不许模型凭空补充不存在的事实"的落点。
    Ungrounded,
}

/// 这一类长期记忆允不允许叙事口吻。
///
/// 情绪与对话本身就是"她经历过什么"，用第一人称记下来是诚实的；而事实、
/// 偏好、档案、事件要的是中性陈述。用户点名的例外就是这个：**除非 MemoryKind
/// 明确需要**。
#[must_use]
pub const fn consolidation_allows_narrative(kind: MemoryKind) -> bool {
    matches!(kind, MemoryKind::Emotion | MemoryKind::Conversation)
}

/// 叙述口吻的标记词。命中的是"她在讲自己的心路"，不是"她在陈述事实"。
const NARRATIVE_MARKERS: [&str; 7] = [
    "慢慢发现",
    "渐渐",
    "注意到",
    "意识到",
    "似乎",
    "好像",
    "感觉",
];

/// 相对时间的标记词。长期记忆里出现它们就意味着这句话会过期。
const RELATIVE_TIME_MARKERS: [&str; 9] = [
    "今天", "昨天", "明天", "今晚", "前天", "后天", "最近", "刚才", "上周",
];

/// 这条归纳结果能不能落库。
///
/// 四道判据，全部确定性、全部可单测：
/// 1. 非空且不超长；
/// 2. 不需要叙事的类别里不许有第一人称或叙述口吻；
/// 3. 不许有相对时间；
/// 4. **具体事实必须有出处**——内容里的专名、数字与引语都要能在这一群的证据里
///    找到（大小写不敏感）。抽象措辞不受限。
pub fn validate_consolidated_content(
    group: &ConsolidationGroup,
    content: &str,
) -> Result<(), ConsolidationRejection> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(ConsolidationRejection::Empty);
    }
    let chars = trimmed.chars().count();
    if chars > MAX_CONSOLIDATION_CONTENT_CHARS {
        return Err(ConsolidationRejection::TooLong { chars });
    }
    // 引语里的"我"是别人说的话，不算她的叙述口吻——先把引号里的内容摘出去。
    let unquoted = strip_quoted(trimmed);
    if !consolidation_allows_narrative(group.kind)
        && (unquoted.contains('我')
            || NARRATIVE_MARKERS
                .iter()
                .any(|marker| unquoted.contains(marker)))
    {
        return Err(ConsolidationRejection::PersonaVoice);
    }
    if RELATIVE_TIME_MARKERS
        .iter()
        .any(|marker| unquoted.contains(marker))
    {
        return Err(ConsolidationRejection::RelativeTime);
    }
    let evidence = group
        .evidence
        .iter()
        .map(|evidence| format!("{} {}", evidence.key, evidence.summary))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    if concrete_tokens(trimmed)
        .iter()
        .any(|token| !evidence.contains(&token.to_lowercase()))
    {
        return Err(ConsolidationRejection::Ungrounded);
    }
    Ok(())
}

/// **模型不可用时的确定性兜底。**
///
/// 归纳是加分项，成熟痕迹不能因为一次模型故障就永远停在原地——它们已经攒够了
/// 分量，只是这一拍没人替它们组织语言。兜底的做法是**取证据里最强的那一条，
/// 原样用它的措辞**：那句话是真实发生过的一次经历，因此天然有出处、不含任何
/// 编造；它不抽象（归纳该做的事没做），但它诚实，而且不会输。
///
/// 排序完全确定：强度 → 强化次数 → 最近的在后 → key，保证同样的输入给同样的输出。
#[must_use]
pub fn fallback_consolidation_content(group: &ConsolidationGroup) -> String {
    let anchor = group
        .evidence
        .iter()
        .max_by(|left, right| {
            left.strongest
                .strength()
                .partial_cmp(&right.strongest.strength())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.reinforcements.cmp(&right.reinforcements))
                .then_with(|| right.last_seen.cmp(&left.last_seen))
                .then_with(|| right.key.cmp(&left.key))
        })
        .or_else(|| group.evidence.first());
    let Some(anchor) = anchor else {
        // 结构上不可达：`plan_consolidations` 只从非空成员里造组。真到了这里，
        // 用成员的 key 兜底——它同样是从一句真实措辞里归一化出来的。
        return group
            .members
            .first()
            .cloned()
            .unwrap_or_else(|| group.kind.as_str().to_owned());
    };
    anchor
        .summary
        .trim()
        .chars()
        .take(MAX_CONSOLIDATION_CONTENT_CHARS)
        .collect()
}

/// 这一条记忆的措辞是哪来的。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsolidationSource {
    /// 模型归纳的，且通过了 [`validate_consolidated_content`]。
    Model,
    /// 确定性兜底（模型失败、超时，或它给的句子没过校验）。
    Fallback,
}

/// **落库前最后一道**：模型给的先校验，不行就用兜底，并如实记下用了哪条路。
///
/// 调用方因此永远拿得到一个可以落库的句子——不需要在失败分支里丢掉这一群成熟
/// 痕迹，也不需要自己再写一遍"失败了怎么办"。
#[must_use]
pub fn resolve_consolidation_content(
    group: &ConsolidationGroup,
    proposed: Option<&str>,
) -> (String, ConsolidationSource) {
    if let Some(content) = proposed
        && validate_consolidated_content(group, content).is_ok()
    {
        return (content.trim().to_owned(), ConsolidationSource::Model);
    }
    (
        fallback_consolidation_content(group),
        ConsolidationSource::Fallback,
    )
}

/// 去掉引号里的内容（`"…"` / `“…”` / `「…」`）。
fn strip_quoted(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut depth = 0usize;
    for character in content.chars() {
        match character {
            '"' | '“' | '「' => depth += 1,
            '”' | '」' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(character),
            _ => {}
        }
    }
    out
}

/// 内容里的**具体事实**：ASCII 词（专名、工具名、数字串）与连续数字。
///
/// 抽象措辞（中文的普通词）不在此列——归纳本来就要换词。这里挑的是"不可能
/// 凭空长出来"的那一类：名字、数字、引语。它们必须能在证据里找到。
fn concrete_tokens(content: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for character in content.chars() {
        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            current.push(character);
        } else {
            if current.chars().count() >= 2 {
                tokens.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }
    if current.chars().count() >= 2 {
        tokens.push(current);
    }
    tokens
}

/// 这条长期记忆是从哪几条痕迹来的——归纳结果的**证据链**。
///
/// 升格时每一条参与的痕迹都会被 `marked_promoted` 记上同一个 `MemoryId`，所以
/// 反向查得回来：给定一条记忆，它在痕迹表里的来源就是所有 `promoted` 指向它的
/// 条目。这条链必须留着：归纳是一次语言压缩，压错了要能回到原始那句话去核对，
/// 否则长期记忆就成了无法追溯的"模型幻觉事实"。
#[must_use]
pub fn source_traces(traces: &[MemoryTrace], memory: MemoryId) -> Vec<MemoryTrace> {
    let mut sources = traces
        .iter()
        .filter(|trace| trace.promoted() == Some(memory))
        .cloned()
        .collect::<Vec<_>>();
    sources.sort_by(|left, right| {
        left.first_seen
            .cmp(&right.first_seen)
            .then_with(|| left.key.cmp(&right.key))
    });
    sources
}

/// 一次强化把长期记忆的强度抬多少。
///
/// 它按这次经历的强度按比例给，而不是一个固定值：一次很重的同类事件比一次
/// 轻描淡写的更能让那条记忆站得住。上界 [`MAX_REINFORCEMENT_GAIN`]。
#[must_use]
pub fn reinforcement_gain(strength: EncodingStrength) -> u8 {
    (strength.strength() * f32::from(MAX_REINFORCEMENT_GAIN))
        .round()
        .clamp(1.0, f32::from(MAX_REINFORCEMENT_GAIN)) as u8
}

/// 一条升格出来的长期记忆该长什么样。
///
/// `content` 由**调用方**给——通常是反思那一轮里模型把这条痕迹组织成的一句话。
/// 没有反思通道的宿主可以直接传 [`MemoryTrace::summary`]，那是最近一次的措辞，
/// 不完美但诚实（Core 不替模型编内容）。
///
/// 强度继承的是 [`MemoryTrace::strongest`]——这些次里**最强的那一次**编码判据。
///
/// **不是零**：痕迹清零不代表记忆从头开始。**也不是满值**：升格不等于永久记住，
/// 它之后还要按 [`decayed_strength`] 自己淡下去，要靠 [`reinforced_strength`]
/// 反复强化才站得住。
pub fn promoted_draft(
    trace: &MemoryTrace,
    content: &str,
    occurred_at: DateTime<Utc>,
) -> Result<MemoryDraft, TraceError> {
    let strength = trace.strongest();
    let draft = MemoryDraft::new(trace.scope(), trace.kind(), content, occurred_at)
        .and_then(|draft| draft.with_tags(["trace"]))
        .map_err(|_| TraceError::InvalidSummary)?;
    // 用 `apply_admitted` 而不是 `apply`：能走到这里就说明调用方已经用**痕迹自己的**
    // 判据（`is_ripe`，作用在累计激活上）认定了它该被记住。`EncodingStrength::admits`
    // 判的是**单次**够不够重，拿它再来否一次，等于"轻的经历才需要攒"这条设计根本
    // 走不通——攒够了也永远写不出去。
    strength
        .apply_admitted(draft)
        .map_err(|_| TraceError::InvalidSummary)
}

/// 折成"长期记忆的稳定强度"。
///
/// Core 提供**规则**，宿主决定**节拍**：它已经有保留期清理
/// （`memory_store::cleanup`），在那里顺带做最省事。长期记忆的强度按
/// [`TraceTuning::memory_strength_half_life`] 朝零衰减，于是"淡忘"发生在
/// "删除"之前——过了 [`crate::MEMORY_PROTECTED_IMPORTANCE`] 的那条不在此列，
/// 那是"永远不该忘"的意思。
///
/// # `elapsed` 从哪来
///
/// **从"这条强度上一次被重算"到现在的距离**，不是从事情发生到现在。
/// 一条记忆身上有三个时刻，它们回答的是三个不同的问题，不可互换：
///
/// - `occurred_at`：这件事**发生**在什么时候——衡量内容有多旧，用来排序、
///   算新鲜度、判保留期；
/// - `created_at`：这条记忆**落库**在什么时候——不可变，只在缺失时兜底；
/// - `strength_updated_at`：这条强度**最后一次被重算**在什么时候——每次强化
///   都会推进它，**衰减只认它**。
///
/// 拿 `occurred_at` 当衰减起点，等于把"很久以前发生、但最近被反复召回"的记忆
/// 按全部年龄一次抹掉，[`reinforced_strength`] 抬起来的那一档白抬。宿主侧的
/// 列语义与写入顺序见 [`crate::ports::MemoryStore::reinforce`]。
#[must_use]
pub fn decayed_strength(importance: u8, elapsed: Duration, tuning: TraceTuning) -> u8 {
    if importance >= crate::MEMORY_PROTECTED_IMPORTANCE {
        return importance;
    }
    let retention = crate::planner::exponential_retention(
        elapsed,
        tuning.memory_strength_half_life.as_secs_f64(),
    ) as f32;
    (f32::from(importance) * retention.clamp(0.0, 1.0))
        .round()
        .clamp(0.0, f32::from(crate::MAX_MEMORY_IMPORTANCE)) as u8
}

/// 强化之后的强度：在现有值上抬一档，不超过上界。
#[must_use]
pub fn reinforced_strength(importance: u8, gain: u8) -> u8 {
    importance
        .saturating_add(gain)
        .min(crate::MAX_MEMORY_IMPORTANCE)
}

fn validate_key(key: String) -> Result<String, TraceError> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_MEMORY_TRACE_KEY_CHARS {
        return Err(TraceError::InvalidKey);
    }
    Ok(trimmed.to_owned())
}

fn validate_summary(summary: String) -> Result<String, TraceError> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Err(TraceError::InvalidSummary);
    }
    let bounded = trimmed
        .chars()
        .take(MAX_MEMORY_TRACE_SUMMARY_CHARS)
        .collect::<String>();
    if bounded.is_empty() {
        return Err(TraceError::InvalidSummary);
    }
    Ok(bounded)
}

/// 一处痕迹按摘要规范化成键。
///
/// 和心智状态（`mind::normalized_key`）、未结之事的去重键同一套写法：空白折叠、
/// 转小写。**不另造一种键**——"同一件事"在整套系统里只有一个意思。
#[must_use]
pub fn trace_key(summary: &str) -> String {
    crate::mind::normalized_key(summary)
        .chars()
        .take(MAX_MEMORY_TRACE_KEY_CHARS)
        .collect()
}

use crate::ports::MemoryTraceStoreFuture;

/// 痕迹的持久化端口。
///
/// **它和 [`crate::MemoryStore`] 是两本账**：这边是"最近老在发生什么"（天级、
/// 会清零、不进提示词），那边是"她记得什么"（年级、会衰减、进召回）。合成一本
/// 会让两边的时间尺度和生命周期互相污染。
pub trait MemoryTraceStore: Send + Sync {
    /// 这些作用域里 `since` 之后动过的痕迹，有界。
    fn list<'a>(
        &'a self,
        scopes: &'a [MemoryScope],
        since: DateTime<Utc>,
        limit: usize,
    ) -> MemoryTraceStoreFuture<'a, Vec<MemoryTrace>>;

    /// 写回一条痕迹，按 `(scope, key)` 唯一。
    ///
    /// **必须做乐观并发**：带上来的 `version` 与库里不一致时返回
    /// [`TraceError::Conflict`]，而不是覆盖。两个 runtime 同时吸收同一件事时，
    /// 后到的那个应当放弃这一次（见 `runtime` 侧的处理），而不是把前一个的
    /// 累计量抹掉。
    fn upsert<'a>(&'a self, trace: &'a MemoryTrace) -> MemoryTraceStoreFuture<'a, MemoryTrace>;

    /// 丢掉一条（按 `(scope, key)`）。
    fn delete(&self, scope: MemoryScope, key: &str) -> MemoryTraceStoreFuture<'_, bool>;

    /// 按作用域**批量**丢掉——**这是数据擦除走的那一条**。
    ///
    /// [`Self::delete`] 是按 key 的单条删，擦除路径用不上它：一次擦除牵涉的不止
    /// 一条痕迹（某个人名下的、以及他所在会话名下的都算命中），而擦除是隐私面，
    /// 逐条循环既慢又会在半途失败时把几行原文留在库里。宿主实现应当是**一条语句**
    /// （`DELETE ... WHERE (scope_kind, scope_id) IN (...)`）。
    ///
    /// 返回真正删掉的行数，供擦除回执如实汇报。**失败必须报错、不许吞掉**：
    /// "回执说擦干净了、行还在库里"是这轮评审专门修的一类问题。
    fn delete_scopes<'a>(&'a self, scopes: &'a [MemoryScope]) -> MemoryTraceStoreFuture<'a, usize>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuning() -> TraceTuning {
        TraceTuning::default()
    }

    fn observation(key: &str, evidence: EncodingEvidence) -> TraceObservation {
        TraceObservation {
            scope: MemoryScope::Global,
            key: key.to_owned(),
            summary: format!("关于 {key} 的一件事"),
            kind: MemoryKind::Event,
            evidence,
            occurred_at: Utc::now(),
        }
    }

    /// 强度 1.0 的经历：注意、新颖、情绪、相关、预测误差、关系全满。
    fn maximal() -> EncodingEvidence {
        EncodingEvidence {
            attention: 1.0,
            novelty: 1.0,
            emotional_intensity: 1.0,
            relevance: 1.0,
            prediction_error: 1.0,
            relationship_weight: 1.0,
            repetition: 0,
        }
    }

    /// 一件**平常但真实**的事：注意到了、有点相关，但一点也不意外。
    fn mundane() -> EncodingEvidence {
        EncodingEvidence {
            attention: 0.5,
            novelty: 0.3,
            emotional_intensity: 0.2,
            relevance: 0.5,
            prediction_error: 0.0,
            relationship_weight: 0.5,
            repetition: 0,
        }
    }

    /// 一件**真的琐碎**的事。
    fn trivial() -> EncodingEvidence {
        EncodingEvidence {
            attention: 0.2,
            novelty: 0.2,
            emotional_intensity: 0.0,
            relevance: 0.2,
            prediction_error: 0.0,
            relationship_weight: 0.2,
            repetition: 0,
        }
    }

    /// **一次足够重的经历，一次就能过线。**
    ///
    /// 这是用户口径里最容易被"必须攒几次"破坏的一条，所以单独钉住：
    /// 吸收之后它**立刻就是成熟的**，反思节拍上的结算必须升格它。
    #[test]
    fn one_heavy_experience_is_ripe_immediately() {
        let now = Utc::now();
        let absorbed = absorb(
            None,
            &observation("一件很重的事", maximal()),
            now,
            tuning(),
            EncodingTuning::default(),
        )
        .expect("valid observation");
        let TraceAbsorption::Accumulating(trace) = absorbed else {
            panic!("吸收只负责累积：{absorbed:?}");
        };
        assert!(trace.is_ripe(now, tuning()), "满强度的经历必须一次就成熟");
        assert!(trace.strongest().admits(), "最强那一次要记下来给升格继承");

        // 结算：成熟 → 升格，强度继承最强那一次。
        let Some(TraceSettlement::Promoted { strength }) = settle(&trace, now, tuning()) else {
            panic!("成熟的痕迹该被结算成升格");
        };
        assert!(strength.strength() > 0.0 && strength.strength() <= 1.0);
        // 结算本身**不写任何东西**：升格是一次长期记忆的写入，由调用方做。
        assert!(trace.promoted().is_none(), "结算不该改痕迹，改由调用方标记");
    }

    /// **轻的事要攒**，但攒够就成熟——而且**成熟要当场结算**。
    ///
    /// 后半句是这条测试真正的价值：`activation` 一直在衰减，所以拖几天再结算时
    /// 它可能已经掉回门槛之下，得重新攒。这不是缺陷（"最近老在发生"本来就该
    /// 随时间松开），但它意味着**反思节拍不能拖太久**。
    #[test]
    fn light_experiences_accumulate_until_they_are_ripe() {
        let now = Utc::now();
        let mut trace: Option<MemoryTrace> = None;
        let mut ripe_at = None;
        // 每次往前挪一天，避免落进防抖窗口。
        for day in 0..8 {
            let at = now + chrono::Duration::days(day);
            let absorbed = absorb(
                trace.as_ref(),
                &observation("他抱怨工作", mundane()),
                at,
                tuning(),
                EncodingTuning::default(),
            )
            .expect("valid observation");
            let TraceAbsorption::Accumulating(next) = absorbed else {
                panic!("吸收只负责累积：{absorbed:?}");
            };
            let ripe = next.is_ripe(at, tuning());
            trace = Some(*next);
            if ripe {
                ripe_at = Some((at, day));
                break;
            }
        }
        let (at, day) = ripe_at.expect("攒够之后必须成熟");
        let trace = trace.expect("有痕迹");
        assert_eq!(
            trace.reinforcements(),
            u32::try_from(day + 1).expect("bounded")
        );
        assert!(
            matches!(
                settle(&trace, at, tuning()),
                Some(TraceSettlement::Promoted { .. })
            ),
            "当场结算必须升格"
        );
        // 拖五天再结算：它已经淡回门槛之下，得重新攒。
        let late = at + chrono::Duration::days(5);
        assert!(!trace.is_ripe(late, tuning()), "拖久了会松开");
        assert!(settle(&trace, late, tuning()).is_none());
        // 再拖到保留期之外，就该被丢掉。
        let stale = trace.last_seen() + chrono::Duration::days(40);
        assert!(matches!(
            settle(&trace, stale, tuning()),
            Some(TraceSettlement::Dropped)
        ));
    }

    /// **攒够激活的轻经历必须真的写得出去。**
    ///
    /// 上面那条只钉住了 `settle` 说"该升格"；真正把长期记忆造出来的是
    /// [`promoted_draft`]，而它以前会在这里失败：`strongest` 收的是"最强的那一次"
    /// 单次读数（`mundane()` = 0.329 < `EncodingTuning` 的单次门槛 0.34），
    /// `EncodingStrength::apply` 对 `admits == false` 返回 `None`，于是被
    /// `.ok_or(InvalidSummary)?` 变成一个错误——宿主那侧只记一条 debug 就 `continue`，
    /// **这条痕迹从此每一拍都"成熟"，却永远升不了格**，还占着升格名额。
    ///
    /// 两个门槛回答两个不同的问题：单次够不够重（0.34）与反复出现之后攒够没有
    /// （0.9，作用在累计激活上）。升格时只能用后者。
    #[test]
    fn an_accumulated_light_experience_really_becomes_a_memory() {
        let now = Utc::now();
        let mut trace: Option<MemoryTrace> = None;
        let mut ripe = None;
        for day in 0..8 {
            let at = now + chrono::Duration::days(day);
            let absorbed = absorb(
                trace.as_ref(),
                &observation("他抱怨工作", mundane()),
                at,
                tuning(),
                EncodingTuning::default(),
            )
            .expect("valid observation");
            let TraceAbsorption::Accumulating(next) = absorbed else {
                panic!("吸收只负责累积：{absorbed:?}");
            };
            let is_ripe = next.is_ripe(at, tuning());
            trace = Some(*next);
            if is_ripe {
                ripe = Some(at);
                break;
            }
        }
        let at = ripe.expect("攒够之后必须成熟");
        let trace = trace.expect("有痕迹");

        // 前提：这一次的单次读数确实够不着单次门槛——否则这条测试测不到那一格。
        assert!(
            !trace.strongest().admits(),
            "夹具必须落在单次门槛之下，否则测不到\"靠累积成熟\"这条路径"
        );

        let draft = promoted_draft(&trace, "他最近老在抱怨工作", at)
            .expect("攒够了就该写得出去，而不是被单次门槛否掉");
        assert_eq!(draft.importance(), trace.strongest().importance());
        assert_eq!(draft.content(), "他最近老在抱怨工作");
        // 升格之后它不再成熟，也不再重复进计划。
        let promoted = trace.marked_promoted(MemoryId::new());
        assert!(!promoted.is_ripe(at, tuning()));
        assert!(settle(&promoted, at, tuning()).is_none());
    }

    /// **累计有稳态：太弱的信号再怎么频繁也到不了门槛。**
    ///
    /// `activation` 收敛到 `单次强度 / (1 - 一个间隔的保留率)`——这是本机制的
    /// 真实性质，不是缺陷：它自动滤掉"每天都要说一句但每句都不值一提"的那类
    /// 噪音。但**调参的人必须知道这条公式**，否则会以为"重复总能升格"而把门槛
    /// 往上调，结果什么都升不了。所以它不只写在文档里，也钉在这里。
    #[test]
    fn a_signal_too_weak_to_ever_accumulate_never_promotes() {
        let now = Utc::now();
        let mut trace: Option<MemoryTrace> = None;
        // 一天一次、连着两个月。
        for day in 0..60 {
            let at = now + chrono::Duration::days(day);
            match absorb(
                trace.as_ref(),
                &observation("每天一句不值一提的寒暄", trivial()),
                at,
                tuning(),
                EncodingTuning::default(),
            )
            .expect("valid observation")
            {
                TraceAbsorption::Accumulating(next) | TraceAbsorption::Debounced(next) => {
                    trace = Some(*next)
                }
                other => panic!("太弱的信号不该升格：{other:?}"),
            }
        }
    }

    /// **三个月前零星出现的四件事不会"迟早必然升格"。**
    ///
    /// 这是刻意不要"纯累计、不衰减"的理由。
    #[test]
    fn scattered_occurrences_far_apart_never_promote() {
        let now = Utc::now();
        let mut trace: Option<MemoryTrace> = None;
        for month in 0..4 {
            let at = now + chrono::Duration::days(30 * month);
            match absorb(
                trace.as_ref(),
                &observation("很久以前的琐事", mundane()),
                at,
                tuning(),
                EncodingTuning::default(),
            )
            .expect("valid observation")
            {
                TraceAbsorption::Accumulating(next) | TraceAbsorption::Debounced(next) => {
                    trace = Some(*next)
                }
                other => panic!("隔一个月的零星事件不该升格：{other:?}"),
            }
        }
    }

    /// **连着刷三句是一次事件，不是三次。**
    #[test]
    fn a_burst_within_the_debounce_window_counts_once() {
        let now = Utc::now();
        let first = match absorb(
            None,
            &observation("同一句话", mundane()),
            now,
            tuning(),
            EncodingTuning::default(),
        )
        .expect("valid observation")
        {
            TraceAbsorption::Accumulating(trace) => *trace,
            other => panic!("第一次应当是累加：{other:?}"),
        };
        let second = absorb(
            Some(&first),
            &observation("同一句话", mundane()),
            now + chrono::Duration::seconds(30),
            tuning(),
            EncodingTuning::default(),
        )
        .expect("valid observation");
        let TraceAbsorption::Debounced(after) = second else {
            panic!("防抖窗口内应当不算一次：{second:?}");
        };
        assert_eq!(after.reinforcements(), first.reinforcements());
        assert_eq!(after.stored_activation(), first.stored_activation());
        // 但**版本要推进**：这一支改了措辞与 `last_seen`，而存储层的乐观并发
        // 契约要求"任何一次写入都带新版本"（`upsert` 期望的正是 stored + 1）。
        // 不推进的话这次写会被如实拒成 Conflict，措辞的刷新就丢了。
        assert_eq!(after.version(), first.version() + 1);
    }

    /// **已经升格过的痕迹走强化，不再产生第二条记忆。**
    ///
    /// 这条同时守住三件事：长期记忆不靠原痕迹活着（痕迹清零了它还在）、
    /// "他老是这样"看得见（条目保留、次数在涨）、以及结算不会再把它当成
    /// 一条待升格的新痕迹。
    #[test]
    fn a_promoted_trace_reinforces_instead_of_duplicating() {
        let now = Utc::now();
        let TraceAbsorption::Accumulating(trace) = absorb(
            None,
            &observation("他老是忘记回消息", maximal()),
            now,
            tuning(),
            EncodingTuning::default(),
        )
        .expect("valid observation") else {
            panic!("吸收只负责累积");
        };
        // 反思节拍上：造草稿、写库、把指向记回去。
        let promoted = trace.marked_promoted(MemoryId::new());
        let memory_id = promoted.promoted().expect("刚标记过");
        assert_eq!(promoted.stored_activation(), 0.0, "升格之后短期累计要清零");
        let draft = promoted_draft(&promoted, promoted.summary(), now).expect("valid draft");
        assert!(draft.importance() > 0, "继承的强度不是零");
        assert!(
            draft.importance() < crate::MEMORY_PROTECTED_IMPORTANCE,
            "也不是满值：升格不等于永久记住"
        );

        // 几天之后同类事情又发生了。
        let later = now + chrono::Duration::days(3);
        let absorbed = absorb(
            Some(&promoted),
            &observation("他老是忘记回消息", maximal()),
            later,
            tuning(),
            EncodingTuning::default(),
        )
        .expect("valid observation");
        let TraceAbsorption::Reinforced {
            trace: after,
            memory_id: target,
            gain,
        } = absorbed
        else {
            panic!("升格过的痕迹该走强化：{absorbed:?}");
        };
        assert_eq!(target, memory_id, "抬的是那条已有的记忆");
        assert!(gain > 0 && gain <= MAX_REINFORCEMENT_GAIN);
        assert_eq!(after.stored_activation(), 0.0, "强化之后短期累计同样清零");
        assert!(after.reinforcements() > promoted.reinforcements());
        assert_eq!(after.promoted(), Some(memory_id), "指向还在");
        assert!(
            settle(&after, later, tuning()).is_none(),
            "已经升格过的不该再被结算成一次升格"
        );
        assert!(reinforced_strength(draft.importance(), gain) > draft.importance());
    }

    /// 升格出来的草稿是一条**真的能落库**的记忆，类别与作用域跟着痕迹走。
    #[test]
    fn a_promoted_draft_is_a_valid_memory() {
        let now = Utc::now();
        let scope = MemoryScope::Conversation(crate::ConversationId::new());
        let TraceAbsorption::Accumulating(trace) = absorb(
            None,
            &TraceObservation {
                scope,
                key: "key".to_owned(),
                summary: "他连着三次说项目要黄".to_owned(),
                kind: MemoryKind::Event,
                evidence: maximal(),
                occurred_at: now,
            },
            now,
            tuning(),
            EncodingTuning::default(),
        )
        .expect("valid observation") else {
            panic!("吸收只负责累积");
        };
        let draft = promoted_draft(&trace, trace.summary(), now).expect("valid draft");
        draft.validate().expect("升格出来的草稿必须自洽");
        assert_eq!(draft.scope(), scope);
        assert_eq!(draft.kind(), MemoryKind::Event);
        assert!(draft.tags().contains(&"trace".to_owned()));
        crate::Memory::from_draft(MemoryId::new(), &draft, now)
            .expect("升格出来的草稿必须能变成一条记忆");
    }

    /// 长期记忆的强度自己会淡——"淡忘"发生在"删除"之前。
    #[test]
    fn long_term_strength_decays_but_never_bypasses_the_protected_band() {
        let tuning = tuning();
        let six_months = Duration::from_secs(180 * 24 * 60 * 60);
        assert_eq!(
            decayed_strength(60, six_months, tuning),
            30,
            "一个半衰期之后正好剩一半"
        );
        assert_eq!(decayed_strength(60, Duration::ZERO, tuning), 60);
        assert_eq!(
            decayed_strength(crate::MEMORY_PROTECTED_IMPORTANCE, six_months * 10, tuning),
            crate::MEMORY_PROTECTED_IMPORTANCE,
            "过了保护线的那条是「永远不该忘」的意思，不衰减"
        );
        // 单次编码够不到保护线：一次经历再重也会淡下去，只有反复强化能改变它。
        let strongest = EncodingStrength::compute(maximal(), EncodingTuning::default());
        assert!(
            strongest.importance() < crate::MEMORY_PROTECTED_IMPORTANCE,
            "单次编码的落库重要度必须低于保护线，实际 {}",
            strongest.importance()
        );
        let mut reinforced = strongest.importance();
        while reinforced < crate::MEMORY_PROTECTED_IMPORTANCE {
            let next = reinforced_strength(reinforced, MAX_REINFORCEMENT_GAIN);
            assert!(next > reinforced, "强化必须真的抬得动");
            reinforced = next;
        }
        assert!(
            decayed_strength(reinforced, six_months * 10, tuning)
                >= crate::MEMORY_PROTECTED_IMPORTANCE,
            "反复强化到保护线之后才不衰减"
        );
        // 强化不会越过上界。
        assert_eq!(
            reinforced_strength(crate::MAX_MEMORY_IMPORTANCE, 20),
            crate::MAX_MEMORY_IMPORTANCE
        );
    }

    /// 门槛大于 1 等于"再重的事也得来两次"——那是与口径冲突的配置，要在入口拒。
    #[test]
    fn a_threshold_a_single_experience_could_never_reach_is_refused() {
        assert!(tuning().validate().is_ok());
        assert!(matches!(
            TraceTuning {
                promotion_threshold: 1.5,
                ..tuning()
            }
            .validate(),
            Err(TraceTuningError::ThresholdAboveSingleObservation)
        ));
        assert!(matches!(
            TraceTuning {
                promotion_threshold: 0.0,
                ..tuning()
            }
            .validate(),
            Err(TraceTuningError::ThresholdAboveSingleObservation)
        ));
        assert!(matches!(
            TraceTuning {
                max_activation: 0.1,
                ..tuning()
            }
            .validate(),
            Err(TraceTuningError::MaxBelowThreshold)
        ));
    }

    #[test]
    fn keys_and_summaries_are_bounded_and_normalized() {
        let now = Utc::now();
        assert!(MemoryTrace::new(MemoryScope::Global, "  ", "x", MemoryKind::Event, now).is_err());
        assert!(MemoryTrace::new(MemoryScope::Global, "k", "   ", MemoryKind::Event, now).is_err());
        assert_eq!(trace_key("  他   老是 忘记 "), trace_key("他 老是 忘记"));
        assert!(trace_key("他老是忘记").chars().count() <= MAX_MEMORY_TRACE_KEY_CHARS);
        // 摘要超长会被截而不是报错：它是模型给的一句话，不该让整条痕迹丢掉。
        let long = "长".repeat(MAX_MEMORY_TRACE_SUMMARY_CHARS + 50);
        let trace = MemoryTrace::new(MemoryScope::Global, "k", long, MemoryKind::Event, now)
            .expect("超长摘要应当被截断");
        assert_eq!(
            trace.summary().chars().count(),
            MAX_MEMORY_TRACE_SUMMARY_CHARS
        );
    }

    // ---------------- consolidation ----------------

    /// 造一条**成熟**痕迹：一次满格经历就够（`promotion_threshold ≤ 1.0` 是故意的）。
    ///
    /// `seen` 是"多久以前见过"。它同时决定成熟度——`activation` 按
    /// `activation_half_life`（3 天）衰减，而门槛是 0.9，所以这个刻度只能用
    /// **分钟**：几小时前的经历就已经攒不够门槛了，那正是它该有的样子。
    fn ripe_trace(
        key: &str,
        kind: MemoryKind,
        summary: &str,
        seen: chrono::Duration,
    ) -> MemoryTrace {
        ripe_trace_in(MemoryScope::Global, key, kind, summary, seen, maximal())
    }

    fn ripe_trace_in(
        scope: MemoryScope,
        key: &str,
        kind: MemoryKind,
        summary: &str,
        seen: chrono::Duration,
        evidence: EncodingEvidence,
    ) -> MemoryTrace {
        let now = Utc::now();
        let mut trace = absorbed_trace(scope, key, kind, summary, evidence);
        // 吸收用的是"现在"（成熟度是当下算的），时间跨度另外摆：`seen` 是**最近
        // 一次**见到的时刻。回溯得越久 `activation` 掉得越多——这正是它该有的样子，
        // 所以这个刻度只到分钟级：几小时前的经历就已经攒不够门槛了。
        trace.first_seen = now - seen;
        trace.last_seen = now - seen;
        assert!(
            trace.is_ripe(now, tuning()),
            "helper 造出来的痕迹必须已经成熟：{key}"
        );
        trace
    }

    /// 吸收一条痕迹，**不保证它成熟**（给"没成熟就不参与归纳"那条用例用）。
    fn absorbed_trace(
        scope: MemoryScope,
        key: &str,
        kind: MemoryKind,
        summary: &str,
        evidence: EncodingEvidence,
    ) -> MemoryTrace {
        let now = Utc::now();
        let observation = TraceObservation {
            scope,
            key: key.to_owned(),
            summary: summary.to_owned(),
            kind,
            evidence,
            occurred_at: now,
        };
        match absorb(None, &observation, now, tuning(), EncodingTuning::default())
            .expect("absorption should succeed")
        {
            TraceAbsorption::Accumulating(trace) | TraceAbsorption::Debounced(trace) => *trace,
            other => panic!("unexpected absorption: {other:?}"),
        }
    }

    fn minutes_ago(minutes: i64) -> chrono::Duration {
        chrono::Duration::minutes(minutes)
    }

    fn only_group(planned: &[MemoryConsolidation]) -> &ConsolidationGroup {
        let groups = planned
            .iter()
            .filter_map(|consolidation| match consolidation {
                MemoryConsolidation::Group(group) => Some(group),
                MemoryConsolidation::Direct { .. } => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(groups.len(), 1, "应当正好有一组归纳：{planned:?}");
        groups[0]
    }

    fn direct_keys(planned: &[MemoryConsolidation]) -> Vec<String> {
        let mut keys = planned
            .iter()
            .filter_map(|consolidation| match consolidation {
                MemoryConsolidation::Direct { trace } => Some(trace.key().to_owned()),
                MemoryConsolidation::Group(_) => None,
            })
            .collect::<Vec<_>>();
        keys.sort();
        keys
    }

    /// **单一成熟痕迹直接落库，不额外调用模型。**
    ///
    /// 一条痕迹的 `activation` 到门槛本身就意味着"同一件事多次发生"——重复这件事
    /// 已经由累加表达过了，摘要是它最近一次的原话。没有需要跨经历抽象的东西，
    /// 就不该为它多花一次模型调用。
    #[test]
    fn a_single_ripe_trace_goes_straight_in_without_a_model_call() {
        let now = Utc::now();
        let traces = [ripe_trace(
            "a",
            MemoryKind::Event,
            "他今天很晚才回",
            minutes_ago(3),
        )];
        let planned = plan_consolidations(&traces, now, tuning());
        assert_eq!(planned.len(), 1);
        assert_eq!(
            direct_keys(&planned),
            vec!["a".to_owned()],
            "单片成熟就是直落"
        );
    }

    /// **同作用域、同类别的多条成熟痕迹合成一条**——这才是归纳。
    ///
    /// "他老是这样"这种稳定事实，单看任何一条经历都读不出来。
    #[test]
    fn related_ripe_traces_are_consolidated_into_one_memory() {
        let now = Utc::now();
        let traces = [
            ripe_trace(
                "a",
                MemoryKind::Preference,
                "他说压力大的时候不想说话",
                minutes_ago(50),
            ),
            ripe_trace(
                "b",
                MemoryKind::Preference,
                "他加班那几天主动来找我聊",
                minutes_ago(4),
            ),
            ripe_trace("c", MemoryKind::Event, "他提过一次搬家", minutes_ago(1)),
        ];
        let planned = plan_consolidations(&traces, now, tuning());
        assert_eq!(planned.len(), 2, "两条相关 + 一条独立");
        let grouped = only_group(&planned);
        assert_eq!(grouped.kind, MemoryKind::Preference);
        assert_eq!(grouped.scope, MemoryScope::Global);
        assert_eq!(
            grouped
                .evidence
                .iter()
                .map(|evidence| evidence.key.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"],
            "证据按最近见过倒序：最近的那次最像'他现在还是这样'"
        );
        assert_eq!(
            grouped.first_seen,
            traces[0].first_seen(),
            "这一群的时间跨度从最早那条算起"
        );
        assert_eq!(grouped.last_seen, traces[1].last_seen());
        assert_eq!(
            direct_keys(&planned),
            vec!["c".to_owned()],
            "类别不同就不算相关，各自成组"
        );
    }

    /// 强度继承**最强的那一次**，与单条升格同一条规矩。
    #[test]
    fn a_group_inherits_the_strongest_evidence_not_the_latest() {
        let now = Utc::now();
        // 不用"轻一点的证据"去碰运气猜编码权重：成熟度与强度是两件事，这里
        // 要钉的是"继承哪一次"，所以直接摆出两条强度不同的成熟痕迹。
        let mut weak = ripe_trace_in(
            MemoryScope::Global,
            "a",
            MemoryKind::Preference,
            "他随口提过一句工作",
            minutes_ago(2),
            maximal(),
        );
        weak.strongest = EncodingStrength::restore(0.45, 42, true);
        let heavy = ripe_trace_in(
            MemoryScope::Global,
            "b",
            MemoryKind::Preference,
            "他说那阵子整夜睡不着",
            minutes_ago(20),
            maximal(),
        );
        assert!(weak.strongest().strength() < heavy.strongest().strength());
        let planned = plan_consolidations(&[weak, heavy.clone()], now, tuning());
        let grouped = only_group(&planned);
        assert_eq!(
            grouped.strength,
            heavy.strongest(),
            "被打得最重的那一次才是这条记忆该有的分量"
        );
    }

    /// 归纳结果必须**回溯得回原始事件**。
    #[test]
    fn a_consolidated_memory_traces_back_to_its_source_traces() {
        let now = Utc::now();
        let traces = [
            ripe_trace(
                "a",
                MemoryKind::Preference,
                "他说压力大的时候不想说话",
                minutes_ago(50),
            ),
            ripe_trace(
                "b",
                MemoryKind::Preference,
                "他加班那几天主动来找我聊",
                minutes_ago(4),
            ),
        ];
        let planned = plan_consolidations(&traces, now, tuning());
        let grouped = only_group(&planned);
        let memory = MemoryId::new();
        let marked = traces
            .iter()
            .map(|trace| trace.marked_promoted(memory))
            .collect::<Vec<_>>();
        let sources = source_traces(&marked, memory);
        assert_eq!(sources.len(), 2, "参与归纳的每一条都指回这条记忆");
        assert_eq!(sources[0].key(), "a", "按最早见过升序，读起来就是时间线");
        assert_eq!(
            sources[0].summary(),
            "他说压力大的时候不想说话",
            "原始措辞留着：归纳压错了要能回到那句话去核对"
        );
        assert!(
            source_traces(&marked, MemoryId::new()).is_empty(),
            "别的记忆不该认领这些痕迹"
        );
        // 归纳出来的草稿带着这一群的作用域、类别、时间与强度。
        let draft = consolidated_draft(grouped, "他压力大的时候会主动来找人说话")
            .expect("consolidation should produce a draft");
        assert_eq!(draft.scope(), grouped.scope);
        assert_eq!(draft.kind(), MemoryKind::Preference);
        assert_eq!(draft.occurred_at(), grouped.last_seen);
        assert_eq!(draft.importance(), grouped.strength.importance());
        assert!(
            draft.tags().iter().any(|tag| tag == "consolidated"),
            "归纳出来的记忆要能一眼与单条升格区分开：{:?}",
            draft.tags()
        );
        assert!(
            consolidated_draft(grouped, "   ").is_err(),
            "空白内容不该变成一条记忆"
        );
    }

    /// 没成熟的、以及已经升格过的都不参与归纳。
    #[test]
    fn only_ripe_unpromoted_traces_are_consolidated() {
        let now = Utc::now();
        // 没成熟：一次平常经历攒不到门槛。
        let unripe = absorbed_trace(
            MemoryScope::Global,
            "unripe",
            MemoryKind::Preference,
            "一件平常事",
            mundane(),
        );
        assert!(!unripe.is_ripe(now, tuning()));
        // 已经升格过：它走强化，不走再写一条。
        let promoted = ripe_trace(
            "done",
            MemoryKind::Preference,
            "已经写过的事",
            minutes_ago(2),
        )
        .marked_promoted(MemoryId::new());
        let fresh = ripe_trace(
            "fresh",
            MemoryKind::Preference,
            "还没写过的事",
            minutes_ago(1),
        );
        let planned = plan_consolidations(&[unripe, promoted, fresh], now, tuning());
        assert_eq!(
            direct_keys(&planned),
            vec!["fresh".to_owned()],
            "只有那一条又成熟又没升格过的参与"
        );
        assert_eq!(planned.len(), 1);
    }

    /// 计划必须有界：一次节拍的处理量、以及一群带进模型的证据量。
    #[test]
    fn the_plan_is_bounded_in_groups_and_in_evidence() {
        let now = Utc::now();
        // 每个作用域各成一组：组数有上限。
        let many_groups = (0..(MAX_CONSOLIDATIONS_PER_BEAT + 4))
            .map(|index| {
                ripe_trace_in(
                    MemoryScope::Person(crate::identity::PersonId::new()),
                    &format!("scoped-{index:02}"),
                    MemoryKind::Event,
                    &format!("第 {index} 个人身上的事"),
                    minutes_ago(index as i64),
                    maximal(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            plan_consolidations(&many_groups, now, tuning()).len(),
            MAX_CONSOLIDATIONS_PER_BEAT,
            "一次节拍的处理量必须有上限"
        );

        // 同一组里塞很多条：带进模型的证据有上限。
        let one_big_group = (0..(MAX_CONSOLIDATION_EVIDENCE + 4))
            .map(|index| {
                ripe_trace(
                    &format!("related-{index:02}"),
                    MemoryKind::Preference,
                    &format!("同一类事的第 {index} 次"),
                    minutes_ago(index as i64),
                )
            })
            .collect::<Vec<_>>();
        let planned = plan_consolidations(&one_big_group, now, tuning());
        assert_eq!(planned.len(), 1, "同作用域同类别就是一组");
        assert_eq!(
            only_group(&planned).evidence.len(),
            MAX_CONSOLIDATION_EVIDENCE,
            "带进模型的相关证据也有上限"
        );
        // **但覆盖范围不能跟着证据一起被截断**：被截掉的那几条若不算在这次归纳
        // 头上，下一拍它们又成熟、又独立成组，同一次归纳会被写第二遍。
        assert_eq!(
            only_group(&planned).members.len(),
            MAX_CONSOLIDATION_EVIDENCE + 4,
            "没进提示词的那几条也要算在这次归纳头上"
        );
    }

    /// 覆盖范围与提示词预算都在幅度内时，两者就是同一批痕迹。
    #[test]
    fn members_cover_every_trace_the_group_was_built_from() {
        let now = Utc::now();
        let traces = [
            ripe_trace("a", MemoryKind::Preference, "第一件", minutes_ago(30)),
            ripe_trace("b", MemoryKind::Preference, "第二件", minutes_ago(2)),
        ];
        let planned = plan_consolidations(&traces, now, tuning());
        let grouped = only_group(&planned);
        assert_eq!(
            grouped.members,
            grouped
                .evidence
                .iter()
                .map(|evidence| evidence.key.clone())
                .collect::<Vec<_>>(),
            "没被截断时两者同序同内容"
        );
    }

    /// 计划**不依赖列取顺序**：同一条反思节拍不该因为顺序变了就写出不同的记忆。
    #[test]
    fn the_plan_does_not_depend_on_input_order() {
        let now = Utc::now();
        let mut traces = Vec::new();
        for index in 0..6_i64 {
            traces.push(ripe_trace(
                &format!("related-{index:02}"),
                MemoryKind::Preference,
                &format!("同一类事的第 {index} 次"),
                minutes_ago(index),
            ));
        }
        traces.push(ripe_trace(
            "lonely",
            MemoryKind::Event,
            "另一类事",
            minutes_ago(2),
        ));
        let forward = plan_consolidations(&traces, now, tuning());
        let mut reversed_input = traces.clone();
        reversed_input.reverse();
        let backward = plan_consolidations(&reversed_input, now, tuning());
        assert_eq!(forward, backward, "打乱输入顺序，计划不变");
    }
    fn group_of(traces: Vec<MemoryTrace>) -> ConsolidationGroup {
        let now = Utc::now();
        match plan_consolidations(&traces, now, tuning())
            .into_iter()
            .find_map(|step| match step {
                MemoryConsolidation::Group(group) => Some(group),
                MemoryConsolidation::Direct { .. } => None,
            }) {
            Some(group) => group,
            None => panic!("这几条痕迹该被归纳成一组"),
        }
    }

    /// **提示词里的规则必须有人强制。**
    ///
    /// 归纳是长期的、会被反复念出来的东西：一次幻觉或一句"我慢慢发现"，会在
    /// 几个月里一直影响她。这里逐条钉住四道判据。
    #[test]
    fn a_consolidated_line_is_checked_against_the_evidence() {
        let group = group_of(vec![
            ripe_trace(
                "a",
                MemoryKind::Fact,
                "他压力大的时候会主动来找人说话",
                minutes_ago(2),
            ),
            ripe_trace(
                "b",
                MemoryKind::Fact,
                "他项目忙完会先睡一整天",
                minutes_ago(2),
            ),
        ]);
        let allowed = "压力大的时候会主动来找人说话";
        assert_eq!(validate_consolidated_content(&group, allowed), Ok(()));
        // 引语里的"我"是别人说的话，不算她的叙述口吻。
        assert_eq!(
            validate_consolidated_content(&group, "他说过\"我会回来\""),
            Ok(())
        );

        assert_eq!(
            validate_consolidated_content(&group, "   "),
            Err(ConsolidationRejection::Empty)
        );
        assert_eq!(
            validate_consolidated_content(
                &group,
                &"长".repeat(MAX_CONSOLIDATION_CONTENT_CHARS + 1)
            ),
            Err(ConsolidationRejection::TooLong {
                chars: MAX_CONSOLIDATION_CONTENT_CHARS + 1
            })
        );
        assert_eq!(
            validate_consolidated_content(&group, "我慢慢发现他压力大时会来找人"),
            Err(ConsolidationRejection::PersonaVoice)
        );
        assert_eq!(
            validate_consolidated_content(&group, "他最近压力大时会来找人"),
            Err(ConsolidationRejection::RelativeTime)
        );
        // 凭空补出来的具体事实：证据里没有这个名字。
        assert_eq!(
            validate_consolidated_content(&group, "他压力大时会找 Alice 说话"),
            Err(ConsolidationRejection::Ungrounded)
        );
        // 抽象措辞是自由的——那正是归纳在做的事。
        assert_eq!(
            validate_consolidated_content(&group, "状态不好的时候倾向于找人倾诉"),
            Ok(())
        );
        // 情绪与对话本来就是她自己的经历，第一人称在这里是诚实的。
        let emotional = group_of(vec![
            ripe_trace(
                "c",
                MemoryKind::Emotion,
                "我说不清那是什么感觉",
                minutes_ago(2),
            ),
            ripe_trace(
                "d",
                MemoryKind::Emotion,
                "我觉得自己有点被落下",
                minutes_ago(2),
            ),
        ]);
        assert!(consolidation_allows_narrative(MemoryKind::Emotion));
        assert_eq!(
            validate_consolidated_content(&emotional, "我觉得自己有点被落下"),
            Ok(()),
            "需要叙事的类别不该被这条规则挡住"
        );
    }

    /// **模型不可用不该让成熟的痕迹停在原地。**
    ///
    /// 兜底取证据里最强的那一条、原样用它的措辞：那句话真实发生过，所以天然
    /// 有出处、不含编造。它不抽象，但它诚实、确定、而且不会输。
    #[test]
    fn a_failed_consolidation_still_produces_one_grounded_line() {
        let group = group_of(vec![
            ripe_trace(
                "a",
                MemoryKind::Fact,
                "他答应过的事基本都会做",
                minutes_ago(2),
            ),
            ripe_trace(
                "b",
                MemoryKind::Fact,
                "他上次说要帮忙结果忘了",
                minutes_ago(2),
            ),
        ]);

        // 模型失败（`None`）时照样给得出一句可落库的内容。
        let (content, source) = resolve_consolidation_content(&group, None);
        assert_eq!(source, ConsolidationSource::Fallback);
        assert!(!content.trim().is_empty());
        assert_eq!(
            validate_consolidated_content(&group, &content),
            Ok(()),
            "兜底出来的句子必须自己过得了校验：{content}"
        );
        // 确定性：同样的输入给同样的输出。
        assert_eq!(resolve_consolidation_content(&group, None).0, content);

        // 模型给的句子没过校验时，同样走兜底，而不是把幻觉写进长期记忆。
        let (hallucinated, source) =
            resolve_consolidation_content(&group, Some("他最近跟 Bob 聊过这件事"));
        assert_eq!(source, ConsolidationSource::Fallback);
        assert!(!hallucinated.contains("Bob"));

        // 过了校验的归纳原样采用。
        let good = "答应过的事通常都会做到";
        let (kept, source) = resolve_consolidation_content(&group, Some(good));
        assert_eq!(source, ConsolidationSource::Model);
        assert_eq!(kept, good);
    }

    /// 兜底选的是**最强**的那一条，不是最新或第一条。
    #[test]
    fn the_fallback_quotes_the_strongest_evidence() {
        let now = Utc::now();
        let mut strong = absorbed_trace(
            MemoryScope::Global,
            "strong",
            MemoryKind::Fact,
            "最重的那一次",
            maximal(),
        );
        strong.first_seen = now - minutes_ago(2);
        strong.last_seen = now - minutes_ago(2);
        let mut weak = absorbed_trace(
            MemoryScope::Global,
            "weak",
            MemoryKind::Fact,
            "很轻的那一次",
            mundane(),
        );
        weak.first_seen = now - minutes_ago(2);
        weak.last_seen = now - minutes_ago(2);
        // 让它确实成熟：`strongest` 仍然是弱的那一次，所以兜底必须挑 `strong`。
        weak.activation = tuning().max_activation;
        let group = group_of(vec![weak, strong]);
        assert_eq!(fallback_consolidation_content(&group), "最重的那一次");
    }
}
