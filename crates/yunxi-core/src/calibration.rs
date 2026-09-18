//! 预测 → 结果 → 预测误差 → 校准 → 未来的预测。
//!
//! # 这个模块统一的是**机制**，不是数据模型
//!
//! 芸汐手里有两套互不相同的预测状态，它们**都应该留着**：
//!
//! - **工具/动作层面的预测**：`ExecutiveController` 里那条
//!   `ToolCompleted { operation }` 预期（"我叫了这个工具，它应该会回话"）；
//! - **对外部世界的预测**：`world_model` 里的 `Prediction`（"这个世界接下来
//!   会怎样"）。
//!
//! 两边的数据结构、生命周期、持久化方式都不一样，硬合成一个类型只会得到一个
//! 什么都不是的东西。但它们**从结果里学东西的方式是同一种**——比较、产生误差、
//! 按误差调整置信度、用置信度影响下一次选择。这个模块就是那同一种方式。
//!
//! ```text
//! Prediction → Outcome → PredictionError → Calibration → FuturePrediction
//! ```
//!
//! # 一条硬口径：一次失败不该动摇全局自信
//!
//! 置信度按**最早能解释这次失败的那一层**记账：先是工具，然后是它所属的领域
//! （宿主在动作声明里给出的标签）。只有**持续、跨领域**的失败才允许爬到
//! [`CalibrationScope`] 之上的自我评估（[`SelfAssessment`]）——而且那一层是
//! **算出来的**，不是加出来的：它要求足够多的、各自观察够多次的领域里，
//! 有过半低于 [`CalibrationTuning::struggling_threshold`]。
//!
//! 一个工具坏掉时，`SelfAssessment::confidence()` 返回 `None` 或 1.0，
//! 表达判定一分都不动。这是 [`MIN_ASSURANCE_FACTOR`] 之外的第二道保护。
//!
//! # 置信度会恢复
//!
//! 账本里的置信度按 [`CalibrationTuning::recovery_half_life`] 朝
//! [`CalibrationTuning::initial_confidence`] 回升。没有这一条，"她判错过一次
//! 的工具"会被永久除名——而那既不真实，也会让一次上游抖动变成一次永久的能力
//! 丧失。

use crate::confidence::{ConfidenceEvidence, ConfidenceRevision, EvidenceSource};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use thiserror::Error;

/// 校准差到极点时，开口的期望价值还剩多少。
///
/// 它**不是 0**：判断力差该让她收敛，不该让她闭嘴——一个总猜错的人更需要问一句，
/// 而不是更不需要。所以最坏情况下期望价值减半，而不是归零。
pub const MIN_ASSURANCE_FACTOR: f32 = 0.5;

/// 一次校准读数最多带几个作用域进规划输入。
///
/// 它每轮都在场，条数就是它的价钱；也保证"她最近在哪些地方不准"这件事
/// 不会把提示词挤满。
pub const MAX_CALIBRATION_RECORDS: usize = 16;
/// 作用域键（工具名 / 领域名）的字符上界。
pub const MAX_CALIBRATION_KEY_CHARS: usize = 64;

/// 置信度记在谁头上。
///
/// 刻意只有两层：**工具**与**领域**。Core 的 [`crate::ActionCapability`] 只有
/// `Speak`/`Act` 两种，拿它当"能力层"没有信息量；宿主在动作声明里给出的
/// `domain` 才是真正能分组的那个标签（见 [`crate::ActionDescriptor::domain`]）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "level", content = "name", rename_all = "snake_case")]
pub enum CalibrationScope {
    /// 某一个具体的工具。
    Tool { name: String },
    /// 它所属的那一片（宿主声明的领域/能力标签）。
    Domain { name: String },
}

impl CalibrationScope {
    #[must_use]
    pub fn tool(name: impl Into<String>) -> Self {
        Self::Tool { name: name.into() }
    }

    #[must_use]
    pub fn domain(name: impl Into<String>) -> Self {
        Self::Domain { name: name.into() }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Tool { name } | Self::Domain { name } => name,
        }
    }

    #[must_use]
    pub const fn is_tool(&self) -> bool {
        matches!(self, Self::Tool { .. })
    }

    pub fn validate(&self) -> Result<(), CalibrationError> {
        let name = self.name();
        if name.trim().is_empty() || name.chars().count() > MAX_CALIBRATION_KEY_CHARS {
            return Err(CalibrationError::InvalidKey {
                level: if self.is_tool() { "tool" } else { "domain" },
            });
        }
        Ok(())
    }
}

/// 一次预测的结果。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CalibrationOutcome {
    /// 她猜对了。
    Confirmed,
    /// 她猜错了，而且知道错了多少（`0..=1`）。
    ///
    /// `magnitude` 用 [`crate::PredictionError`] 的读数：迟到越久、她原本越
    /// 确定，掉得越多。
    Missed { magnitude: f32 },
}

impl CalibrationOutcome {
    #[must_use]
    pub const fn is_miss(self) -> bool {
        matches!(self, Self::Missed { .. })
    }

    /// 把一次预期结算折成校准读数。**折不出读数的返回 `None`。**
    ///
    /// **`Confirmed` 也要记。** 一个工具一直好用本身是信息；只记失败会让置信度
    /// 单向衰减，用久了的工具必然被判成不可靠。
    ///
    /// 两个 `None` 各自有理由，都不是"省略"，而是"这次没有证据"：
    ///
    /// - `Cancelled`（她自己撤回了预期）：**那条行动从来没被尝试过**。工具没被
    ///   调用，凭什么说它不可靠？把它算成落空，会让"这一轮被 stop 顶掉"变成
    ///   "她的工具不好使"——这正是"不要让一次工具失败直接降低自信"要防的事，
    ///   而且这里连失败都算不上。算成命中同样错：白送一次信任。
    /// - `Pending`：还没结算，本来就没有读数。
    ///
    /// 读数的**有无**因此是一个独立的判据，不能像以前那样被压成"命中/落空"
    /// 二选一——二选一里没有"不知道"的位置，于是"没试过"必然被误记成其中一种。
    #[must_use]
    pub fn from_status(status: crate::ExpectationStatus, magnitude: f32) -> Option<Self> {
        match status {
            crate::ExpectationStatus::Satisfied => Some(Self::Confirmed),
            crate::ExpectationStatus::Expired | crate::ExpectationStatus::Violated => {
                Some(Self::Missed {
                    magnitude: magnitude.clamp(0.0, 1.0),
                })
            }
            crate::ExpectationStatus::Cancelled | crate::ExpectationStatus::Pending => None,
        }
    }
}

/// 校准机制的判据表。每一条都有名字与口径，全部可注入。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CalibrationTuning {
    /// 一条新记录的起点，也是置信度**恢复**的目标。
    ///
    /// 0.5 的口径：**没有证据时的中性**。它既不是"信得过"也不是"信不过"——
    /// 一个从没用过的工具不该因为某个同类工具坏过就被牵连。
    pub initial_confidence: f32,
    /// 一次命中把剩下的距离补上多少。
    pub hit_rate: f32,
    /// 一次落空按幅度扣掉现有置信度的多少。
    pub miss_rate: f32,
    /// 置信度朝起点回升的半衰期。
    pub recovery_half_life: Duration,
    /// 最多同时记多少个作用域（超出的按最久未更新淘汰）。
    pub max_scopes: usize,
    /// 一个作用域至少要被观察多少次，才有资格参与自我评估。
    pub min_observations: u32,
    /// 命中/落空计数的饱和上限（避免长期运行后计数溢出或失真）。
    pub observation_saturation: u32,
    /// 低于它就算"在这个作用域上不准"。
    pub struggling_threshold: f32,
    /// 至少要有多少个**各自观察够了**的作用域，才允许谈自我评估。
    pub min_scopes_for_self_assessment: usize,
    /// 其中"不准"的比例达到多少，才允许影响自我评估。
    ///
    /// **这一条就是"跨领域"的判据。** 0.5 意味着：三个领域里坏一个，她总体上
    /// 仍有把握；坏两个才算"我最近确实不对劲"。
    pub cross_domain_share: f32,
    /// 低于它的工具，这一轮不再端到模型面前（见
    /// [`crate::CognitiveRuntime`] 的能力收窄）。
    pub unusable_confidence: f32,
}

impl Default for CalibrationTuning {
    fn default() -> Self {
        Self {
            initial_confidence: 0.5,
            hit_rate: 0.35,
            miss_rate: 0.5,
            // 一周：一次上游抖动不该让一个工具永久除名，一周不用之后它会回到中性。
            recovery_half_life: Duration::from_secs(7 * 24 * 60 * 60),
            max_scopes: 256,
            min_observations: 3,
            observation_saturation: 16,
            struggling_threshold: 0.4,
            min_scopes_for_self_assessment: 3,
            cross_domain_share: 0.5,
            unusable_confidence: 0.25,
        }
    }
}

impl CalibrationTuning {
    pub fn validate(self) -> Result<(), CalibrationError> {
        for (field, value) in [
            ("initial_confidence", self.initial_confidence),
            ("hit_rate", self.hit_rate),
            ("miss_rate", self.miss_rate),
            ("struggling_threshold", self.struggling_threshold),
            ("cross_domain_share", self.cross_domain_share),
            ("unusable_confidence", self.unusable_confidence),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(CalibrationError::OutOfRange { field });
            }
        }
        if self.recovery_half_life.is_zero() {
            return Err(CalibrationError::ZeroDuration {
                field: "recovery_half_life",
            });
        }
        if self.max_scopes == 0 {
            return Err(CalibrationError::ZeroCapacity {
                field: "max_scopes",
            });
        }
        if self.min_observations == 0 {
            return Err(CalibrationError::ZeroCapacity {
                field: "min_observations",
            });
        }
        if self.min_scopes_for_self_assessment == 0 {
            return Err(CalibrationError::ZeroCapacity {
                field: "min_scopes_for_self_assessment",
            });
        }
        if self.observation_saturation < self.min_observations {
            return Err(CalibrationError::SaturationBelowMinimum);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CalibrationError {
    #[error("calibration tuning `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
    #[error("calibration tuning `{field}` must be greater than zero")]
    ZeroDuration { field: &'static str },
    #[error("calibration tuning `{field}` must be greater than zero")]
    ZeroCapacity { field: &'static str },
    #[error("calibration `observation_saturation` must not be below `min_observations`")]
    SaturationBelowMinimum,
    #[error("calibration scope `{level}` key is empty or too long")]
    InvalidKey { level: &'static str },
}

/// 一个作用域上"她还准不准"的记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceRecord {
    scope: CalibrationScope,
    confidence: f32,
    hits: u32,
    misses: u32,
    updated_at: DateTime<Utc>,
    /// 最近一次修订的完整读数：**旧值 → 证据 → 误差 → 新值**。
    ///
    /// 它是"这个读数为什么变了"的唯一现场记录——诊断面读它，而不是重新推一遍
    /// 算式。它随记录一起落库（见 [`crate::CalibrationStore`]）：重启之后
    /// "上一次为什么变"不该只剩一个数字。
    #[serde(default)]
    last_revision: Option<ConfidenceRevision>,
}

impl ConfidenceRecord {
    /// 适配器用：把存过的一条记录原样恢复。
    ///
    /// `last_revision` 也一起回来——它是"这个读数上一次为什么变"的唯一现场
    /// 记录，丢了它，重启之后每个作用域的解释都要重新攒（见 [`Self::last_revision`]）。
    pub fn restore(
        scope: CalibrationScope,
        confidence: f32,
        hits: u32,
        misses: u32,
        updated_at: DateTime<Utc>,
        last_revision: Option<ConfidenceRevision>,
    ) -> Result<Self, CalibrationError> {
        scope.validate()?;
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(CalibrationError::OutOfRange {
                field: "stored_confidence",
            });
        }
        Ok(Self {
            scope,
            confidence,
            hits,
            misses,
            updated_at,
            last_revision,
        })
    }

    #[must_use]
    pub const fn scope(&self) -> &CalibrationScope {
        &self.scope
    }

    /// 记账当时写下的置信度。**它不是此刻的值**——要此刻的值用
    /// [`Self::confidence_at`]（它会算上恢复）。
    #[must_use]
    pub const fn stored_confidence(&self) -> f32 {
        self.confidence
    }

    #[must_use]
    pub const fn hits(&self) -> u32 {
        self.hits
    }

    #[must_use]
    pub const fn misses(&self) -> u32 {
        self.misses
    }

    #[must_use]
    pub const fn observations(&self) -> u32 {
        self.hits.saturating_add(self.misses)
    }

    #[must_use]
    pub const fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    /// 最近一次修订的痕迹（"这个读数为什么变了"）。
    #[must_use]
    pub const fn last_revision(&self) -> Option<&ConfidenceRevision> {
        self.last_revision.as_ref()
    }

    /// 此刻的置信度：从记账时的值朝 [`CalibrationTuning::initial_confidence`]
    /// 回升之后的读数。
    #[must_use]
    pub fn confidence_at(&self, now: DateTime<Utc>, tuning: CalibrationTuning) -> f32 {
        let elapsed = now
            .signed_duration_since(self.updated_at)
            .to_std()
            .unwrap_or_default();
        let retention = crate::executive::plan::exponential_retention(
            elapsed,
            tuning.recovery_half_life.as_secs_f64(),
        ) as f32;
        (tuning.initial_confidence
            + (self.confidence - tuning.initial_confidence) * retention.clamp(0.0, 1.0))
        .clamp(0.0, 1.0)
    }
}

/// 她总体上还准不准——**算出来的，不是加出来的**。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SelfAssessment {
    confidence: Option<f32>,
    struggling_scopes: usize,
    observed_scopes: usize,
}

impl Default for SelfAssessment {
    fn default() -> Self {
        Self::steady()
    }
}

impl SelfAssessment {
    /// 样本还不够，或者没有跨领域的失败：**不动**。
    #[must_use]
    pub const fn steady() -> Self {
        Self {
            confidence: None,
            struggling_scopes: 0,
            observed_scopes: 0,
        }
    }

    /// 她总体上的把握；`None` = 不作判断。
    #[must_use]
    pub const fn confidence(self) -> Option<f32> {
        self.confidence
    }

    /// 有几个作用域在最近表现不佳。
    #[must_use]
    pub const fn struggling_scopes(self) -> usize {
        self.struggling_scopes
    }

    /// 一共有几个作用域被观察够了。
    #[must_use]
    pub const fn observed_scopes(self) -> usize {
        self.observed_scopes
    }

    /// 折算成"开口的期望价值"要乘的系数。
    ///
    /// 没有判断时给 `1.0`——**没把握不等于没信心**。
    #[must_use]
    pub fn confidence_factor(self) -> f32 {
        match self.confidence {
            None => 1.0,
            Some(confidence) => {
                MIN_ASSURANCE_FACTOR + (1.0 - MIN_ASSURANCE_FACTOR) * confidence.clamp(0.0, 1.0)
            }
        }
    }
}

/// 分域置信度账本。
#[derive(Debug, Clone)]
pub struct CalibrationLedger {
    tuning: CalibrationTuning,
    records: HashMap<CalibrationScope, ConfidenceRecord>,
    order: VecDeque<CalibrationScope>,
    /// 自上次落库以来有没有变过。
    ///
    /// **它是"定期 flush"的判据**：账本自己是纯内存的，写库有代价，而两次
    /// 反思拍之间往往一次读数都没有。没有这个标志，宿主只能"每次都写"或
    /// "从不写"。
    dirty: bool,
}

impl Default for CalibrationLedger {
    fn default() -> Self {
        Self::new(CalibrationTuning::default())
    }
}

impl CalibrationLedger {
    #[must_use]
    pub fn new(tuning: CalibrationTuning) -> Self {
        Self {
            tuning,
            records: HashMap::new(),
            order: VecDeque::new(),
            dirty: false,
        }
    }

    /// 存过的记录（适配器落库用）。
    pub fn records(&self) -> impl Iterator<Item = &ConfidenceRecord> {
        self.order
            .iter()
            .filter_map(|scope| self.records.get(scope))
    }

    /// 把存过的记录装回来（启动时调用一次）。
    ///
    /// 超过 [`CalibrationTuning::max_scopes`] 的部分按**最后更新的那些**留下：
    /// 与内存里那条 LRU 淘汰同一条口径（最近在用的才值得留），而不是按读库顺序
    /// 随机截断。无效记录直接跳过——一行坏数据不该让整个账本起不来。
    pub fn restore(&mut self, restored: impl IntoIterator<Item = ConfidenceRecord>) -> usize {
        let mut accepted = restored
            .into_iter()
            .filter(|record| record.scope.validate().is_ok())
            .collect::<Vec<_>>();
        accepted.sort_by_key(|record| record.updated_at);
        let start = accepted.len().saturating_sub(self.tuning.max_scopes);
        let mut loaded = 0;
        for record in accepted.into_iter().skip(start) {
            if self.records.contains_key(&record.scope) {
                continue;
            }
            self.order.push_back(record.scope.clone());
            self.records.insert(record.scope.clone(), record);
            loaded += 1;
        }
        self.dirty = self.dirty || loaded > 0;
        loaded
    }

    /// 有没有还没落库的变化。
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// 落库完成：从现在起又是干净的。
    pub const fn mark_flushed(&mut self) {
        self.dirty = false;
    }

    #[must_use]
    pub const fn tuning(&self) -> CalibrationTuning {
        self.tuning
    }

    /// 记一次结果。
    ///
    /// 命中补上剩余距离的一部分，落空按幅度扣掉现有值的一部分——**同一个数、
    /// 同一套机制**，只是方向不同。这样"一直好用"会把它推到接近 1，而
    /// "偶尔坏一次"只留一个小坑。
    pub fn observe(
        &mut self,
        scope: CalibrationScope,
        outcome: CalibrationOutcome,
        now: DateTime<Utc>,
    ) -> Result<ConfidenceRecord, CalibrationError> {
        scope.validate()?;
        let tuning = self.tuning;
        if !self.records.contains_key(&scope) {
            self.order.push_back(scope.clone());
            while self.order.len() > tuning.max_scopes {
                let Some(expired) = self.order.pop_front() else {
                    break;
                };
                self.records.remove(&expired);
            }
            self.records.insert(
                scope.clone(),
                ConfidenceRecord {
                    scope: scope.clone(),
                    confidence: tuning.initial_confidence,
                    hits: 0,
                    misses: 0,
                    updated_at: now,
                    last_revision: None,
                },
            );
        }
        let saturation = tuning.observation_saturation;
        let record = self
            .records
            .get_mut(&scope)
            .expect("刚刚确保过这条记录存在");
        // 先让它在时间里恢复，再叠加这一次的结果——顺序不能反，否则"攒了很久
        // 没动"的那一段会被这次结果一次性盖掉。
        let recovered = record.confidence_at(now, tuning);
        let magnitude = match outcome {
            CalibrationOutcome::Confirmed => 1.0,
            CalibrationOutcome::Missed { magnitude } => magnitude.clamp(0.0, 1.0),
        };
        // **零幅度的落空不算一次落空。** 它说的是"现实差得不多"，把这种读数记成
        // misses 会让计数上涨而置信度纹丝不动——计数与读数从此对不上账，而
        // `is_unusable` 与自我评估都读计数。
        if matches!(outcome, CalibrationOutcome::Missed { .. }) && magnitude <= 0.0 {
            return Ok(record.clone());
        }
        let settled = match outcome {
            CalibrationOutcome::Confirmed => {
                record.hits = record.hits.saturating_add(1).min(saturation);
                recovered + (1.0 - recovered) * tuning.hit_rate
            }
            CalibrationOutcome::Missed { .. } => {
                record.misses = record.misses.saturating_add(1).min(saturation);
                recovered - recovered * tuning.miss_rate * magnitude
            }
        };
        record.confidence = settled.clamp(0.0, 1.0);
        record.updated_at = now;
        self.dirty = true;
        // 痕迹用**共用词汇**记这一次实际走了多远：校准的算式是自己的领域知识
        // （不该被换掉），但读日志的人该用同一套措辞看所有置信度的变化。
        let evidence = ConfidenceEvidence::new(
            if outcome.is_miss() {
                EvidenceSource::PredictionError
            } else {
                EvidenceSource::PredictionSuccess
            },
            // 这一次读数有多可信，就是账本当时有多信它：`recovered` 既是修订的
            // 起点，也是这次预测"当时有多大把握"的最好读数。
            recovered,
            1,
            magnitude,
            !outcome.is_miss(),
            now,
        );
        if let Ok(evidence) = evidence {
            record.last_revision = Some(ConfidenceRevision::of_step(
                recovered,
                record.confidence,
                &evidence,
                record.observations(),
            ));
        }
        Ok(record.clone())
    }

    /// 此刻这个作用域的置信度。
    #[must_use]
    pub fn confidence(&self, scope: &CalibrationScope, now: DateTime<Utc>) -> Option<f32> {
        self.records
            .get(scope)
            .map(|record| record.confidence_at(now, self.tuning))
    }

    /// 此刻这个作用域上"还值不值得试"。
    ///
    /// 两个条件同时成立才算不可用：**观察够了**（至少
    /// [`CalibrationTuning::min_observations`] 次）**而且**置信度已经低于
    /// [`CalibrationTuning::unusable_confidence`]。少一个都会让"用过一次就失败"
    /// 变成永久除名。
    #[must_use]
    pub fn is_unusable(&self, scope: &CalibrationScope, now: DateTime<Utc>) -> bool {
        self.records.get(scope).is_some_and(|record| {
            record.observations() >= self.tuning.min_observations
                && record.confidence_at(now, self.tuning) <= self.tuning.unusable_confidence
        })
    }

    /// 此刻的读数，最不可靠的在前，最多 `limit` 条。
    #[must_use]
    pub fn weakest(&self, now: DateTime<Utc>, limit: usize) -> Vec<ConfidenceRecord> {
        let mut records = self
            .records
            .values()
            .map(|record| {
                let mut record = record.clone();
                record.confidence = record.confidence_at(now, self.tuning);
                record
            })
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            left.confidence
                .total_cmp(&right.confidence)
                .then_with(|| left.scope.name().cmp(right.scope.name()))
        });
        records.truncate(limit);
        records
    }

    /// 算一算她总体上还准不准。
    ///
    /// **这是本模块最重要的一条规则。** 自我评估不是把误差往上加，而是从分域
    /// 记录里**算出来**的，而且必须同时满足：
    ///
    /// 1. 至少 [`CalibrationTuning::min_scopes_for_self_assessment`] 个作用域
    ///    各自被观察够了（"持续"）；
    /// 2. 其中低于 [`CalibrationTuning::struggling_threshold`] 的比例达到
    ///    [`CalibrationTuning::cross_domain_share`]（"跨领域"）。
    ///
    /// 两条都满足才取那些读数的均值。**一个工具坏掉时这里返回 `None`**，
    /// 于是表达判定一分都不动。
    #[must_use]
    pub fn self_assessment(&self, now: DateTime<Utc>) -> SelfAssessment {
        let observed = self
            .records
            .values()
            .filter(|record| record.observations() >= self.tuning.min_observations)
            .map(|record| record.confidence_at(now, self.tuning))
            .collect::<Vec<_>>();
        if observed.len() < self.tuning.min_scopes_for_self_assessment {
            return SelfAssessment {
                confidence: None,
                struggling_scopes: 0,
                observed_scopes: observed.len(),
            };
        }
        let struggling = observed
            .iter()
            .filter(|confidence| **confidence < self.tuning.struggling_threshold)
            .count();
        let share = struggling as f32 / observed.len() as f32;
        let confidence = if share < self.tuning.cross_domain_share {
            // 跨领域的失败还没成形：她总体上仍有把握，只是某几个地方不准。
            1.0
        } else {
            observed.iter().sum::<f32>() / observed.len() as f32
        };
        SelfAssessment {
            confidence: Some(confidence.clamp(0.0, 1.0)),
            struggling_scopes: struggling,
            observed_scopes: observed.len(),
        }
    }

    /// 丢掉一个作用域（数据擦除用）。
    pub fn forget_scope(&mut self, scope: &CalibrationScope) -> bool {
        self.order.retain(|known| known != scope);
        let removed = self.records.remove(scope).is_some();
        self.dirty = self.dirty || removed;
        removed
    }

    /// 丢掉全部（全局数据擦除用）。
    pub fn clear(&mut self) {
        self.records.clear();
        self.order.clear();
        self.dirty = true;
    }

    #[must_use]
    pub fn tracked_scopes(&self) -> usize {
        self.records.len()
    }
}

/// 宿主那一侧（世界模型）的一条置信度读数。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorldConfidence {
    subject: String,
    confidence: f32,
}

impl WorldConfidence {
    pub fn new(subject: impl Into<String>, confidence: f32) -> Result<Self, CalibrationError> {
        let subject = subject.into();
        if subject.trim().is_empty() || subject.chars().count() > MAX_CALIBRATION_KEY_CHARS {
            return Err(CalibrationError::InvalidKey { level: "world" });
        }
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(CalibrationError::OutOfRange {
                field: "world_confidence",
            });
        }
        Ok(Self {
            subject,
            confidence,
        })
    }

    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }
}

/// 宿主注入的"世界那一边的置信度"。
///
/// # 为什么方向是有讲究的
///
/// 两条路的**所有者不同**，所以接口只能是单向的读：
///
/// - **工具/领域**的置信度由 Core 自己记账——它直接看得见每一次工具预期的
///   结算，不需要问任何人；
/// - **世界知识**的置信度归宿主的世界模型所有（那是 `Prediction` 的家，
///   有自己的持久化与校准记录），Core 不复制它，只在需要时读一眼。
///
/// 所以不是"把两套状态并成一套"，而是"两套状态各自留着，中间架一条窄接口"。
pub trait CalibrationSource: Send + Sync {
    /// 此刻世界那一边的置信度读数，有界。
    fn world_confidence(&self) -> Vec<WorldConfidence>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: impl Into<String>) -> CalibrationScope {
        CalibrationScope::tool(name)
    }

    /// **撤回不是落空，也不是命中——它没有读数。**
    ///
    /// 这条判据以前是错的：`from_status(Cancelled)` 返回 `Missed`，而
    /// `PredictionError::from_resolved` 对同一个状态返回 `None`。同一份结算在
    /// 两条路上说法相反，说明"没被尝试过"这件事在二选一的枚举里没有位置。
    ///
    /// 代价很具体：一次被 stop 顶掉的回合、或者她自己撤回的预期，会让那个工具的
    /// 置信度白掉一档——而她根本没调用过那个工具。这正是"不要让一次工具失败直接
    /// 降低自信"要防的事，而且这里连失败都算不上。反过来记成 `Confirmed` 同样错：
    /// 白送一次信任。
    #[test]
    fn a_withdrawn_expectation_yields_no_calibration_reading() {
        // 撤回与未结算都不给读数。
        for status in [
            crate::ExpectationStatus::Cancelled,
            crate::ExpectationStatus::Pending,
        ] {
            assert!(
                CalibrationOutcome::from_status(status, 1.0).is_none(),
                "{status:?} 没有可用的读数"
            );
        }
        // 结算了的两种各给各的。
        assert_eq!(
            CalibrationOutcome::from_status(crate::ExpectationStatus::Satisfied, 0.0),
            Some(CalibrationOutcome::Confirmed)
        );
        for status in [
            crate::ExpectationStatus::Expired,
            crate::ExpectationStatus::Violated,
        ] {
            assert_eq!(
                CalibrationOutcome::from_status(status, 0.8),
                Some(CalibrationOutcome::Missed { magnitude: 0.8 }),
                "{status:?} 是一次落空"
            );
        }
        // 幅度照样夹在 0..=1。
        assert_eq!(
            CalibrationOutcome::from_status(crate::ExpectationStatus::Expired, 3.0),
            Some(CalibrationOutcome::Missed { magnitude: 1.0 })
        );
    }

    /// 撤回**不动**任何工具的置信度：这就是上一条在账本层面的样子。
    #[test]
    fn withdrawing_never_moves_the_tool_confidence() {
        let mut ledger = CalibrationLedger::default();
        let now = Utc::now();
        let scope = tool("web.search");
        for _ in 0..4 {
            ledger
                .observe(scope.clone(), CalibrationOutcome::Confirmed, now)
                .expect("valid observation");
        }
        let before = ledger.confidence(&scope, now).expect("observed");

        // 连撤十次：没有读数进来，置信度一个数都不该变。
        for _ in 0..10 {
            if let Some(outcome) =
                CalibrationOutcome::from_status(crate::ExpectationStatus::Cancelled, 1.0)
            {
                ledger.observe(scope.clone(), outcome, now).expect("valid");
            }
        }
        assert_eq!(
            ledger.confidence(&scope, now),
            Some(before),
            "撤回不该改变任何读数"
        );
    }

    /// **一个工具坏掉，不该动摇她对自己的判断。**
    ///
    /// 这条测试就是用户 2026-09-19 那条口径的度量：先让三个领域各自好用，
    /// 再把其中一个打坏，自我评估必须**一动不动**。
    #[test]
    fn one_broken_tool_never_moves_the_self_assessment() {
        let mut ledger = CalibrationLedger::default();
        let now = Utc::now();
        for domain in ["search", "mail", "calendar"] {
            for _ in 0..4 {
                ledger
                    .observe(
                        CalibrationScope::domain(domain),
                        CalibrationOutcome::Confirmed,
                        now,
                    )
                    .expect("valid observation");
            }
        }
        let healthy = ledger.self_assessment(now);
        assert!(healthy.confidence().is_some_and(|value| value > 0.9));

        // 只把 search 这一个领域打坏。
        for _ in 0..6 {
            ledger
                .observe(
                    CalibrationScope::domain("search"),
                    CalibrationOutcome::Missed { magnitude: 1.0 },
                    now,
                )
                .expect("valid observation");
        }
        let after = ledger.self_assessment(now);
        assert_eq!(
            after.confidence(),
            Some(1.0),
            "三个领域坏一个还够不上\"跨领域\"，自我评估必须不动：{after:?}"
        );
        assert_eq!(after.struggling_scopes(), 1);
        assert_eq!(after.confidence_factor(), 1.0);
        // 但那一域自己的置信度确实掉了——失败不是没有代价，只是代价记在对的地方。
        assert!(
            ledger
                .confidence(&CalibrationScope::domain("search"), now)
                .is_some_and(|value| value < 0.4)
        );
    }

    /// **持续、跨领域的失败才允许爬到自我评估这一层。**
    #[test]
    fn sustained_cross_domain_failure_does_move_the_self_assessment() {
        let mut ledger = CalibrationLedger::default();
        let now = Utc::now();
        for domain in ["search", "mail", "calendar"] {
            for _ in 0..4 {
                ledger
                    .observe(
                        CalibrationScope::domain(domain),
                        CalibrationOutcome::Missed { magnitude: 1.0 },
                        now,
                    )
                    .expect("valid observation");
            }
        }
        let assessment = ledger.self_assessment(now);
        assert!(
            assessment.confidence().is_some_and(|value| value < 0.4),
            "三个领域一起坏，她总体上确实不该还有把握：{assessment:?}"
        );
        assert_eq!(assessment.struggling_scopes(), 3);
        assert!(assessment.confidence_factor() < 1.0);
        assert!(
            assessment.confidence_factor() >= MIN_ASSURANCE_FACTOR,
            "判断力差该让她收敛，不该让她闭嘴"
        );
    }

    /// 观察次数不够时**什么都不说**——"用过一次就失败"不是证据。
    #[test]
    fn too_few_observations_are_not_an_opinion() {
        let mut ledger = CalibrationLedger::default();
        let now = Utc::now();
        for domain in ["search", "mail", "calendar"] {
            ledger
                .observe(
                    CalibrationScope::domain(domain),
                    CalibrationOutcome::Missed { magnitude: 1.0 },
                    now,
                )
                .expect("valid observation");
        }
        let assessment = ledger.self_assessment(now);
        assert_eq!(assessment.confidence(), None);
        assert_eq!(assessment.observed_scopes(), 0);
        assert_eq!(assessment.confidence_factor(), 1.0);
    }

    /// 命中与落空走的是**同一个数、同一套机制**：只记失败会让用久了的工具
    /// 必然被判成不可靠。
    #[test]
    fn a_reliable_tool_stays_reliable() {
        let mut ledger = CalibrationLedger::default();
        let now = Utc::now();
        let scope = tool("web.search");
        for _ in 0..5 {
            ledger
                .observe(scope.clone(), CalibrationOutcome::Confirmed, now)
                .expect("valid observation");
        }
        assert!(
            ledger
                .confidence(&scope, now)
                .is_some_and(|value| value > 0.85)
        );
        assert!(!ledger.is_unusable(&scope, now));

        // 偶尔坏一次只是一个小坑，不是判决。
        ledger
            .observe(
                scope.clone(),
                CalibrationOutcome::Missed { magnitude: 0.5 },
                now,
            )
            .expect("valid observation");
        assert!(
            ledger
                .confidence(&scope, now)
                .is_some_and(|value| value > 0.6),
            "偶尔坏一次不该把它打成不可用"
        );
        assert!(!ledger.is_unusable(&scope, now));
    }

    /// 反复坏掉的工具会被判成"这一轮不值得试"，但**不是永久除名**。
    #[test]
    fn a_condemned_tool_recovers_with_time() {
        let mut ledger = CalibrationLedger::default();
        let now = Utc::now();
        let scope = tool("flaky.tool");
        for _ in 0..6 {
            ledger
                .observe(
                    scope.clone(),
                    CalibrationOutcome::Missed { magnitude: 1.0 },
                    now,
                )
                .expect("valid observation");
        }
        assert!(ledger.is_unusable(&scope, now), "连着坏六次该被收起来");

        let later = now + chrono::Duration::days(14);
        assert!(
            !ledger.is_unusable(&scope, later),
            "两周之后她该愿意再试一次"
        );
        assert!(
            ledger
                .confidence(&scope, later)
                .is_some_and(|value| value > 0.25)
        );
    }

    /// 幅度会被用上：一次轻微的迟到与一次彻底的没来不该扣得一样多。
    /// **高置信度的落空扣得更多——同一次修订的痕迹里看得见。**
    ///
    /// 两个作用域的唯一区别是这次落空有多重（`magnitude` 就是"她当时多确定 ×
    /// 差了多少"）。这是"高置信度预测失败应当比低置信度失败产生更明显的更新"
    /// 在账本这一侧的落点。
    #[test]
    fn a_heavier_miss_deducts_more_and_leaves_a_trace() {
        let now = Utc::now();
        let tuning = CalibrationTuning::default();
        let mut confident = CalibrationLedger::new(tuning);
        let mut hedged = CalibrationLedger::new(tuning);

        let heavy = confident
            .observe(
                CalibrationScope::tool("web.search"),
                CalibrationOutcome::Missed { magnitude: 0.9 },
                now,
            )
            .expect("heavy miss");
        let light = hedged
            .observe(
                CalibrationScope::tool("web.search"),
                CalibrationOutcome::Missed { magnitude: 0.2 },
                now,
            )
            .expect("light miss");

        assert!(
            heavy.stored_confidence() < light.stored_confidence(),
            "越确定的落空该扣得越多：{} vs {}",
            heavy.stored_confidence(),
            light.stored_confidence()
        );
        let revision = heavy.last_revision().expect("账本必须留下这一步的痕迹");
        assert_eq!(revision.source(), EvidenceSource::PredictionError);
        assert_eq!(revision.error(), Some(0.9), "痕迹里要带着那次误差");
        assert!(revision.changed());
        assert!(
            revision.describe().contains("confidence 0.500->"),
            "{}",
            revision.describe()
        );
        assert!(light.last_revision().is_some());
    }

    /// **零幅度的落空不记。** "现实差得不多"不是一次落空；记上去会让 `misses`
    /// 上涨而置信度不动，而 `is_unusable` 与自我评估都读计数。
    #[test]
    fn a_zero_magnitude_miss_is_not_a_miss_at_all() {
        let now = Utc::now();
        let mut ledger = CalibrationLedger::new(CalibrationTuning::default());
        let scope = CalibrationScope::domain("social");
        ledger
            .observe(
                scope.clone(),
                CalibrationOutcome::Missed { magnitude: 0.0 },
                now,
            )
            .expect("zero miss");
        let record = ledger
            .weakest(now, 4)
            .into_iter()
            .find(|record| record.scope() == &scope)
            .expect("record");
        assert_eq!(record.misses(), 0, "零幅度不该记成一次落空");
        assert_eq!(record.observations(), 0);
        assert_eq!(
            record.stored_confidence(),
            CalibrationTuning::default().initial_confidence,
            "一个数都不该动"
        );
        assert!(record.last_revision().is_none(), "没发生的事不留痕迹");
    }

    #[test]
    fn the_magnitude_of_a_miss_matters() {
        let now = Utc::now();
        let mut light = CalibrationLedger::default();
        let mut heavy = CalibrationLedger::default();
        let scope = tool("web.search");
        for ledger in [&mut light, &mut heavy] {
            for _ in 0..4 {
                ledger
                    .observe(scope.clone(), CalibrationOutcome::Confirmed, now)
                    .expect("valid observation");
            }
        }
        light
            .observe(
                scope.clone(),
                CalibrationOutcome::Missed { magnitude: 0.1 },
                now,
            )
            .expect("valid observation");
        heavy
            .observe(
                scope.clone(),
                CalibrationOutcome::Missed { magnitude: 1.0 },
                now,
            )
            .expect("valid observation");
        let light = light.confidence(&scope, now).expect("有记录");
        let heavy = heavy.confidence(&scope, now).expect("有记录");
        assert!(
            light > heavy,
            "轻微迟到扣得该比彻底没来少：{light} vs {heavy}"
        );
    }

    /// 账本必须有界。
    #[test]
    fn the_ledger_is_bounded() {
        let mut ledger = CalibrationLedger::new(CalibrationTuning {
            max_scopes: 4,
            ..CalibrationTuning::default()
        });
        let now = Utc::now();
        for index in 0..40 {
            ledger
                .observe(
                    tool(format!("tool.{index}")),
                    CalibrationOutcome::Confirmed,
                    now,
                )
                .expect("valid observation");
        }
        let _ = &ledger;
        let tracked = ledger.tracked_scopes();
        assert!(tracked <= 4, "{tracked}");
        assert_eq!(ledger.weakest(now, 100).len(), 4);
    }

    #[test]
    fn tuning_and_keys_are_validated_instead_of_trusted() {
        assert!(CalibrationTuning::default().validate().is_ok());
        assert!(
            CalibrationTuning {
                recovery_half_life: Duration::ZERO,
                ..CalibrationTuning::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            CalibrationTuning {
                observation_saturation: 1,
                ..CalibrationTuning::default()
            }
            .validate()
            .is_err()
        );

        let mut ledger = CalibrationLedger::default();
        assert!(
            ledger
                .observe(tool("  "), CalibrationOutcome::Confirmed, Utc::now())
                .is_err()
        );
        assert!(WorldConfidence::new("", 0.5).is_err());
        assert!(WorldConfidence::new("weather", 1.5).is_err());
        assert!(WorldConfidence::new("weather", 0.8).is_ok());
    }
}
