//! **置信度不是一个分数，是一份能被复核的判断。**
//!
//! 这个模块只做一件事：把"她有多信"这件事**从数字变回过程**。四样东西同时在场，
//! 这个数才算数：
//!
//! | 要素 | 谁提供 |
//! |---|---|
//! | `value`（她信什么） | 各领域自己的类型：`Belief` / `Hypothesis` / `RelationState` / … |
//! | `confidence`（有多信） | 同上，一个 `0..=1` 的数 |
//! | `evidence`（凭什么信） | [`ConfidenceEvidence`]：**来源** + 可靠度 + 条数 + 推力 + 时刻 |
//! | `updated_at`（什么时候变成这样） | [`ConfidenceRevision::at`]（及各领域自己的时间戳） |
//!
//! **这里没有 `Belief<T>`。** 四个领域装的东西完全不同：世界模型装命题、关系装五个
//! 维度、预期装一个待兑现的模式、校准装一个工具的历史命中率。硬套一个泛型容器，
//! 得到的不是统一而是"每个字段都要解释一遍它在这个泛型里算什么"，复杂度只会更高。
//! 共用的只有下面这套**证据词汇与修订规则**，容器各归各的领域。
//!
//! ## 一条证据能推动多少
//!
//! ```text
//! quality = authority(来源) × reliability × magnitude     // 这份证据本身有多重
//! batch   = 1 - (1 - quality)^条数                        // 同向的多条证据各自独立，叠加但饱和
//! push    = batch / (1 + 已有证据条数 × sample_inertia)   // 长期看法抗单条证据
//! new     = prior + (target - prior) × push               // 朝证据指的那一端走
//! ```
//!
//! 三条性质就是这个式子的全部用意，也是它必须可测的原因：
//!
//! 1. **单个低质量证据推不动长期 belief。** 来源轻（观察 0.30）、可靠度低（0.20）、
//!    而这件事已经有十条证据垫底时，`push ≈ 0.01`——一步只走完剩余距离的百分之一。
//! 2. **高置信度的预测失败比低置信度的更明显。** 预测的把握进 `reliability`，误差
//!    大小进 `magnitude`，两者相乘；0.9 的把握落空与 0.1 的把握落空不是一回事。
//! 3. **反复看见会累积，但不会一次到顶。** `batch` 按"至少一条成立"叠加。
//!
//! 每一步都留下 [`ConfidenceRevision`]：**旧值 → 证据 → 误差 → 新值**，四段齐全，
//! 一行可读（[`ConfidenceRevision::describe`]），存进 [`ConfidenceTrail`] 可以事后
//! 回看"她为什么这么想"。没有这条痕迹，置信度就退化成一个没人解释得清的数字。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use thiserror::Error;

/// 一个对象最多留几步置信度修订的痕迹。
///
/// 4 步的口径：够回答"最近是怎么变的"，又不至于把每个对象都变成一个历史库。
/// 更久远的"她以前是这么想的"属于快照与证据引用，不属于这里。
pub const MAX_CONFIDENCE_HISTORY: usize = 4;

/// **置信度的来源——"凭什么信"的封闭清单。**
///
/// 五类，缺一类就意味着她有一部分判断说不出理由。清单是封闭的：新增一类要在这里
/// 加一个取值，顺便回答"它比现有那几类更硬还是更软"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    /// 她猜对了：现实兑现了她的预测。
    PredictionSuccess,
    /// 她猜错了：现实给了反面读数（误差大小自带分量，见 [`ConfidenceEvidence::magnitude`]）。
    PredictionError,
    /// 反复看见：同一件事被一次次看到，本身就是证据。
    RepeatedEvidence,
    /// 用户明说：他直接告诉她的。
    ExplicitUserInfo,
    /// 观察：她看到的一次现象。
    Observation,
}

impl EvidenceSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PredictionSuccess => "prediction_success",
            Self::PredictionError => "prediction_error",
            Self::RepeatedEvidence => "repeated_evidence",
            Self::ExplicitUserInfo => "explicit_user_info",
            Self::Observation => "observation",
        }
    }

    /// 它是预测结算来的吗（只有这两类的 `magnitude` 是"预测误差"）。
    #[must_use]
    pub const fn is_prediction(self) -> bool {
        matches!(self, Self::PredictionSuccess | Self::PredictionError)
    }

    /// 这一类来源**单条**最多能推动多远。
    ///
    /// 领域自带权重时以领域为准——`ObservationSource::weight`（工具结果 1.0 /
    /// 用户直述 0.95 / 模型抽取 0.6 …）已经在世界模型里定过一次口径了，不要在这里
    /// 再写一份。这张表是**那些没有自带权重的调用方**的口径。
    #[must_use]
    pub const fn authority(self, tuning: ConfidenceTuning) -> f32 {
        match self {
            Self::ExplicitUserInfo => tuning.explicit_user_info,
            Self::PredictionError => tuning.prediction_error,
            Self::PredictionSuccess => tuning.prediction_success,
            Self::RepeatedEvidence => tuning.repeated_evidence,
            Self::Observation => tuning.observation,
        }
    }
}

/// 修订规则里每一个数的口径。全部可注入，且**每个都有名字与理由**。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceTuning {
    /// 用户明说——最硬的一档：他直接告诉她的，没有比这更直接的证据。
    pub explicit_user_info: f32,
    /// 预测落空——现实给的反面读数。比"明说"软：她的预期本身可能是错的。
    pub prediction_error: f32,
    /// 预测兑现——现实确认，但确认的强度不如反例（一个反例推翻一个全称判断）。
    pub prediction_success: f32,
    /// 反复看见——同一件事被一次次看到。
    pub repeated_evidence: f32,
    /// 单次观察——最轻的一档。一次看见不该撼动一条长期看法。
    pub observation: f32,
    /// 每多一条已有证据，这一步的推动力再除以 `1 + 条数 × 它`。
    ///
    /// 0.5 的口径：十条证据垫底时推动力降到 1/6，一百条时降到 1/51——**长期 belief
    /// 因此搬不动，但永远不是零**（她不是水泥，证据足够多时仍然会改主意）。
    pub sample_inertia: f32,
}

impl Default for ConfidenceTuning {
    fn default() -> Self {
        Self {
            explicit_user_info: 1.0,
            prediction_error: 0.85,
            prediction_success: 0.6,
            repeated_evidence: 0.5,
            observation: 0.3,
            sample_inertia: 0.5,
        }
    }
}

impl ConfidenceTuning {
    pub fn validate(self) -> Result<(), ConfidenceError> {
        for (field, value) in [
            ("explicit_user_info", self.explicit_user_info),
            ("prediction_error", self.prediction_error),
            ("prediction_success", self.prediction_success),
            ("repeated_evidence", self.repeated_evidence),
            ("observation", self.observation),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(ConfidenceError::OutOfRange { field });
            }
        }
        if !self.sample_inertia.is_finite() || self.sample_inertia < 0.0 {
            return Err(ConfidenceError::OutOfRange {
                field: "sample_inertia",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConfidenceError {
    #[error("confidence tuning `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
    #[error("confidence evidence `{field}` is outside its supported range")]
    EvidenceOutOfRange { field: &'static str },
    #[error("confidence evidence must rest on at least one observation")]
    NoObservations,
}

/// **一条证据。** 它回答"凭什么"，不回答"信什么"。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceEvidence {
    source: EvidenceSource,
    reliability: f32,
    observations: u32,
    magnitude: f32,
    supports: bool,
    observed_at: DateTime<Utc>,
}

impl ConfidenceEvidence {
    /// `reliability` 是"这条来源这一次有多可靠"（观察自带的 confidence、模型自报的
    /// 把握、宿主分类的置信度），`magnitude` 是"推力有多大"（预测误差、敌意强度、
    /// 事实的分量）。两者都夹取而不报错：它们是上游算出来的浮点读数，不是调用方的
    /// 输入判断；**唯一会报错的是"一条证据都没有"**——那不是一个读数，是一个错误。
    pub fn new(
        source: EvidenceSource,
        reliability: f32,
        observations: u32,
        magnitude: f32,
        supports: bool,
        observed_at: DateTime<Utc>,
    ) -> Result<Self, ConfidenceError> {
        if observations == 0 {
            return Err(ConfidenceError::NoObservations);
        }
        Ok(Self {
            source,
            reliability: clamp_unit(reliability),
            observations,
            magnitude: clamp_unit(magnitude),
            supports,
            observed_at,
        })
    }

    /// 预测结算那一路的便捷入口：把握进 `reliability`，误差进 `magnitude`。
    pub fn prediction(
        error_magnitude: f32,
        prediction_confidence: f32,
        confirmed: bool,
        observed_at: DateTime<Utc>,
    ) -> Result<Self, ConfidenceError> {
        Self::new(
            if confirmed {
                EvidenceSource::PredictionSuccess
            } else {
                EvidenceSource::PredictionError
            },
            prediction_confidence,
            1,
            error_magnitude,
            confirmed,
            observed_at,
        )
    }

    #[must_use]
    pub const fn source(&self) -> EvidenceSource {
        self.source
    }

    #[must_use]
    pub const fn reliability(&self) -> f32 {
        self.reliability
    }

    /// 这一批里有多少条**独立且同向**的证据。
    #[must_use]
    pub const fn observations(&self) -> u32 {
        self.observations
    }

    /// 推力有多大：预测误差、敌意强度、这件事本身的分量。
    #[must_use]
    pub const fn magnitude(&self) -> f32 {
        self.magnitude
    }

    /// 它支持还是反对当前那条看法。
    #[must_use]
    pub const fn supports(&self) -> bool {
        self.supports
    }

    #[must_use]
    pub const fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }

    /// 这条证据指向哪一端。
    #[must_use]
    const fn target(&self) -> f32 {
        if self.supports { 1.0 } else { 0.0 }
    }

    /// 单条的质量：`authority × reliability × magnitude`。
    #[must_use]
    pub fn quality(&self, tuning: ConfidenceTuning) -> f32 {
        (self.source.authority(tuning) * self.reliability * self.magnitude).clamp(0.0, 1.0)
    }

    /// 同向多条证据合起来有多重：`1 - (1 - quality)^条数`。
    ///
    /// 按"至少一条成立"叠加：三条各 0.3 的证据合起来约 0.66，比一条重得多，
    /// 但永远到不了 1——证据再多也不该让一个数变成不可动摇的。
    #[must_use]
    pub fn batch_quality(&self, tuning: ConfidenceTuning) -> f32 {
        let quality = self.quality(tuning);
        let combined = 1.0 - (1.0 - quality).powi(self.observations.min(i32::MAX as u32) as i32);
        combined.clamp(0.0, 1.0)
    }
}

/// **一次修订的完整读数：旧值 → 证据 → 误差 → 新值。**
///
/// 这是"可解释"的落点。任何一个置信度都能回答"它上一次为什么变"，凭的就是这条
/// 记录——不是把公式再讲一遍，而是把**这一次**用了哪些数、走了多远原样留下。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceRevision {
    old: f32,
    new: f32,
    source: EvidenceSource,
    reliability: f32,
    magnitude: f32,
    observations: u32,
    prior_observations: u32,
    push: f32,
    supports: bool,
    at: DateTime<Utc>,
}

impl ConfidenceRevision {
    /// 按共用规则算一步。
    ///
    /// `prior_observations` 是**这件事此前已经有多少条证据**——由各领域自己数
    /// （belief 数证据引用条数、关系看打过多少交道、校准看命中加落空）。本模块不
    /// 规定怎么数，只规定怎么用：条数越多，这一步能走的比例越小。
    #[must_use]
    pub fn revise(
        prior: f32,
        evidence: &ConfidenceEvidence,
        prior_observations: u32,
        tuning: ConfidenceTuning,
    ) -> Self {
        let prior = clamp_unit(prior);
        let target = evidence.target();
        let push = step_push(evidence, prior_observations, tuning);
        let new = (prior + (target - prior) * push).clamp(0.0, 1.0);
        Self {
            old: prior,
            new,
            source: evidence.source,
            reliability: evidence.reliability,
            magnitude: evidence.magnitude,
            observations: evidence.observations,
            prior_observations,
            push,
            supports: evidence.supports,
            at: evidence.observed_at,
        }
    }

    /// 给**领域自己的规则**留的痕迹入口。
    ///
    /// 校准账本（`recovered - recovered × miss_rate × magnitude`）与关系的拉拽
    /// （`current + (target - current) × rate`）都有自己的算式，那把尺子是它们各自的
    /// 领域知识，不该被这套规则换掉。这里只把"实际上走了多远"如实记下来，好让读日志
    /// 的人用同一套措辞看所有置信度的变化。
    #[must_use]
    pub fn of_step(
        old: f32,
        new: f32,
        evidence: &ConfidenceEvidence,
        prior_observations: u32,
    ) -> Self {
        let old = clamp_unit(old);
        let new = clamp_unit(new);
        let target = evidence.target();
        let span = target - old;
        // 距离为零时"走了多远"没有意义（本来就在那一端），记 0 而不是除零。
        let push = if span.abs() <= f32::EPSILON {
            0.0
        } else {
            ((new - old) / span).clamp(0.0, 1.0)
        };
        Self {
            old,
            new,
            source: evidence.source,
            reliability: evidence.reliability,
            magnitude: evidence.magnitude,
            observations: evidence.observations,
            prior_observations,
            push,
            supports: evidence.supports,
            at: evidence.observed_at,
        }
    }

    #[must_use]
    pub const fn old(&self) -> f32 {
        self.old
    }

    /// 修订之后的读数。
    #[must_use]
    pub const fn revised(&self) -> f32 {
        self.new
    }

    #[must_use]
    pub const fn source(&self) -> EvidenceSource {
        self.source
    }

    /// 这条证据自报的可靠度（预测那一路就是**预测当时的把握**）。
    #[must_use]
    pub const fn reliability(&self) -> f32 {
        self.reliability
    }

    /// 推力大小。预测来源时它就是**预测误差**。
    #[must_use]
    pub const fn magnitude(&self) -> f32 {
        self.magnitude
    }

    /// 这条来源是预测时，这里就是那次预测误差；否则 `None`。
    #[must_use]
    pub const fn error(&self) -> Option<f32> {
        if self.source.is_prediction() {
            Some(self.magnitude)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn observations(&self) -> u32 {
        self.observations
    }

    #[must_use]
    pub const fn prior_observations(&self) -> u32 {
        self.prior_observations
    }

    /// 实际走完了剩余距离的多大比例。
    #[must_use]
    pub const fn push(&self) -> f32 {
        self.push
    }

    #[must_use]
    pub const fn supports(&self) -> bool {
        self.supports
    }

    #[must_use]
    pub const fn at(&self) -> DateTime<Utc> {
        self.at
    }

    /// 这一步有没有真的改动这个数。
    #[must_use]
    pub fn changed(&self) -> bool {
        (self.new - self.old).abs() > f32::EPSILON
    }

    /// 一行可读的痕迹：**旧值 → 证据 → 误差 → 新值**，四段齐全。
    ///
    /// 与 `cognitive_state::describe_changes` 同一条规矩：它不持有引用，可以原样
    /// 存起来事后观察，而不是只在发生的那个瞬间能被看见。
    #[must_use]
    pub fn describe(&self) -> String {
        let direction = if self.supports {
            "supports"
        } else {
            "contradicts"
        };
        let error = self
            .error()
            .map_or_else(String::new, |error| format!(" error={error:.2}"));
        format!(
            "confidence {:.3}->{:.3} evidence={} {direction} q={:.2} mag={:.2}{error} n={} prior={} push={:.3}",
            self.old,
            self.new,
            self.source.as_str(),
            self.reliability,
            self.magnitude,
            self.observations,
            self.prior_observations,
            self.push
        )
    }
}

/// 一个对象最近几步置信度的修订痕迹（有界）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceTrail {
    entries: VecDeque<ConfidenceRevision>,
}

impl ConfidenceTrail {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 记一步。超出 [`MAX_CONFIDENCE_HISTORY`] 时挤掉最旧的那条。
    pub fn record(&mut self, revision: ConfidenceRevision) {
        if self.entries.len() >= MAX_CONFIDENCE_HISTORY {
            self.entries.pop_front();
        }
        self.entries.push_back(revision);
    }

    /// 最近一步——"它现在为什么是这个数"。
    #[must_use]
    pub fn latest(&self) -> Option<&ConfidenceRevision> {
        self.entries.back()
    }

    pub fn entries(&self) -> impl Iterator<Item = &ConfidenceRevision> {
        self.entries.iter()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 全部痕迹折成一行，最旧的在前。
    #[must_use]
    pub fn describe(&self) -> String {
        self.entries
            .iter()
            .map(ConfidenceRevision::describe)
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

/// **这一步能走完剩余距离的多大比例**：证据质量（含同批条数）再被样本阻尼压一道。
///
/// 单独暴露它，是为了让**幅度由调用方决定**的那些领域也吃同一套折扣：
/// `mind` 的 belief 更新是模型提出"该改多少"，Core 只负责按证据质量把这个幅度
/// 打折——它需要的就是这个数，而不是 [`ConfidenceRevision::revise`] 算出来的新值。
#[must_use]
pub fn step_push(
    evidence: &ConfidenceEvidence,
    prior_observations: u32,
    tuning: ConfidenceTuning,
) -> f32 {
    (evidence.batch_quality(tuning) * sample_damping(prior_observations, tuning)).clamp(0.0, 1.0)
}

/// 样本阻尼：`1 / (1 + 已有证据条数 × sample_inertia)`。
#[must_use]
fn sample_damping(prior_observations: u32, tuning: ConfidenceTuning) -> f32 {
    let inertia = tuning.sample_inertia.max(0.0);
    (1.0 / (1.0 + prior_observations as f32 * inertia)).clamp(0.0, 1.0)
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
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 17, 12, 0, 0).unwrap()
    }

    fn evidence(
        source: EvidenceSource,
        reliability: f32,
        observations: u32,
        magnitude: f32,
        supports: bool,
    ) -> ConfidenceEvidence {
        ConfidenceEvidence::new(
            source,
            reliability,
            observations,
            magnitude,
            supports,
            now(),
        )
        .expect("valid evidence")
    }

    /// **单个低质量证据推不动一条有底子的看法。**
    ///
    /// 这是本模块存在的第一理由：一条来源轻、可靠度低、还是孤证的观察，
    /// 落在一条已经有十条证据垫底的看法上，只能走完剩余距离的百分之一。
    #[test]
    fn one_weak_observation_barely_moves_an_established_belief() {
        let tuning = ConfidenceTuning::default();
        let weak = evidence(EvidenceSource::Observation, 0.2, 1, 1.0, false);

        let established = ConfidenceRevision::revise(0.8, &weak, 10, tuning);
        assert!(
            (established.push() - 0.01).abs() < 0.005,
            "十条证据垫底时，一条弱观察只该推动 1%：push={}",
            established.push()
        );
        assert!(
            (established.old() - established.revised()).abs() < 0.02,
            "长期看法几乎不该动：{} -> {}",
            established.old(),
            established.revised()
        );

        // 同一条证据落在一条没有底子的看法上，推动力大得多——这正是"样本量"的含义。
        let green = ConfidenceRevision::revise(0.8, &weak, 0, tuning);
        assert!(
            green.push() > established.push() * 5.0,
            "没有证据垫底时同一个观察该推得动：{} vs {}",
            green.push(),
            established.push()
        );
    }

    /// **高置信度的预测失败，比低置信度的失败更明显。**
    ///
    /// 同一个误差大小、同一条已有证据条数，只有"当时多确定"不同。
    #[test]
    fn a_confident_prediction_failure_moves_more_than_a_hedged_one() {
        let tuning = ConfidenceTuning::default();
        let confident = evidence(EvidenceSource::PredictionError, 0.95, 1, 0.9, false);
        let hedged = evidence(EvidenceSource::PredictionError, 0.1, 1, 0.9, false);

        let confident = ConfidenceRevision::revise(0.8, &confident, 0, tuning);
        let hedged = ConfidenceRevision::revise(0.8, &hedged, 0, tuning);

        assert!(
            confident.revised() < hedged.revised(),
            "越确定的落空，修订后越该往下走：{} vs {}",
            confident.revised(),
            hedged.revised()
        );
        assert_eq!(
            confident.error(),
            Some(0.9),
            "预测来源的痕迹里必须带着那次误差"
        );
        assert_eq!(hedged.error(), Some(0.9));
        assert_eq!(confident.reliability(), 0.95);
    }

    /// **反复看见会累积，但不会一次到顶。**
    #[test]
    fn repeated_evidence_accumulates_without_saturating_at_once() {
        let tuning = ConfidenceTuning::default();
        let once = evidence(EvidenceSource::RepeatedEvidence, 0.8, 1, 1.0, true);
        let thrice = evidence(EvidenceSource::RepeatedEvidence, 0.8, 3, 1.0, true);

        assert!(
            thrice.batch_quality(tuning) > once.batch_quality(tuning),
            "三条同向证据比一条重"
        );
        assert!(
            thrice.batch_quality(tuning) < 1.0,
            "再多同向证据也不该把推动力顶到 1"
        );
        let once = ConfidenceRevision::revise(0.5, &once, 0, tuning);
        let thrice = ConfidenceRevision::revise(0.5, &thrice, 0, tuning);
        assert!(thrice.revised() > once.revised());
    }

    /// **同一个来源的五类证据，硬软次序是定死的。**
    #[test]
    fn the_source_authority_ladder_is_ordered() {
        let tuning = ConfidenceTuning::default();
        let authorities = [
            EvidenceSource::ExplicitUserInfo,
            EvidenceSource::PredictionError,
            EvidenceSource::PredictionSuccess,
            EvidenceSource::RepeatedEvidence,
            EvidenceSource::Observation,
        ]
        .map(|source| source.authority(tuning));
        for pair in authorities.windows(2) {
            assert!(pair[0] > pair[1], "来源权重必须严格递减：{authorities:?}");
        }
        assert!(EvidenceSource::PredictionError.is_prediction());
        assert!(!EvidenceSource::Observation.is_prediction());
    }

    /// **痕迹是四段齐全的**：旧值 → 证据 → 误差 → 新值，一行读得出来。
    #[test]
    fn the_trace_shows_old_evidence_error_and_new() {
        let tuning = ConfidenceTuning::default();
        let failing = evidence(EvidenceSource::PredictionError, 0.9, 1, 0.8, false);
        let revision = ConfidenceRevision::revise(0.7, &failing, 2, tuning);

        let line = revision.describe();
        assert!(line.contains("confidence 0.700->"), "{line}");
        assert!(line.contains("evidence=prediction_error"), "{line}");
        assert!(line.contains("error=0.80"), "{line}");
        assert!(line.contains("prior=2"), "{line}");
        assert!(revision.changed());

        // 非预测来源没有"误差"这一段，但其余三段仍在。
        let observing = evidence(EvidenceSource::Observation, 0.6, 1, 0.5, true);
        let observing = ConfidenceRevision::revise(0.4, &observing, 0, tuning);
        assert_eq!(observing.error(), None);
        assert!(!observing.describe().contains("error="));
        assert!(observing.describe().contains("evidence=observation"));
    }

    /// 痕迹有界：只留最近几步，"她为什么这么想"永远答最近的那一次。
    #[test]
    fn the_trail_keeps_only_the_recent_steps() {
        let tuning = ConfidenceTuning::default();
        let mut trail = ConfidenceTrail::new();
        assert!(trail.latest().is_none());
        assert!(trail.is_empty());

        for step in 0..(MAX_CONFIDENCE_HISTORY + 2) {
            let amount = (step as f32 + 1.0) / 10.0;
            let item = evidence(EvidenceSource::Observation, amount, 1, 1.0, true);
            trail.record(ConfidenceRevision::revise(0.5, &item, 0, tuning));
        }
        assert_eq!(trail.len(), MAX_CONFIDENCE_HISTORY);
        assert_eq!(
            trail.latest().map(ConfidenceRevision::reliability),
            Some(0.6),
            "最新的那条必须还在（最后一步的可靠度是 6/10）"
        );
        assert!(!trail.describe().is_empty());
    }

    /// 领域自己的规则也能留下同一套痕迹（校准的记账、关系的拉拽）。
    #[test]
    fn a_domain_owned_step_is_recorded_in_the_same_vocabulary() {
        let taken = evidence(EvidenceSource::PredictionError, 0.9, 1, 0.9, false);
        // 校准账本的读数：recovered 0.9 → settled 0.45（走完了剩余距离的一半）。
        let revision = ConfidenceRevision::of_step(0.9, 0.45, &taken, 3);
        assert!((revision.push() - 0.5).abs() < f32::EPSILON);
        assert_eq!(revision.prior_observations(), 3);
        assert_eq!(revision.error(), Some(0.9));
        assert!(revision.describe().contains("confidence 0.900->0.450"));

        // 本来就在那一端（距离为零）时不除零，也不假装走了多远。
        let at_target = ConfidenceRevision::of_step(1.0, 1.0, &taken, 0);
        assert_eq!(at_target.push(), 0.0);
        assert!(!at_target.changed());
    }

    /// 边界与取值：夹取而不报错；**"一条证据都没有"是唯一的错误**。
    #[test]
    fn evidence_bounds_are_clamped_but_zero_observations_is_an_error() {
        assert_eq!(
            ConfidenceEvidence::new(EvidenceSource::Observation, 5.0, 1, -3.0, true, now())
                .expect("clamped")
                .reliability(),
            1.0
        );
        assert_eq!(
            ConfidenceEvidence::new(EvidenceSource::Observation, 0.5, 1, -3.0, true, now())
                .expect("clamped")
                .magnitude(),
            0.0
        );
        assert_eq!(
            ConfidenceEvidence::new(EvidenceSource::Observation, 0.5, 0, 1.0, true, now()),
            Err(ConfidenceError::NoObservations)
        );
        assert_eq!(
            ConfidenceEvidence::new(EvidenceSource::Observation, f32::NAN, 1, 1.0, true, now())
                .expect("nan 夹成 0")
                .reliability(),
            0.0
        );

        // 没动过的那个数不假装动过。
        let zero = evidence(EvidenceSource::Observation, 0.0, 1, 0.0, true);
        let untouched = ConfidenceRevision::revise(0.5, &zero, 0, ConfidenceTuning::default());
        assert!(!untouched.changed());
        assert_eq!(untouched.push(), 0.0);
    }

    /// 规则表本身要过关：比值都在 `0..=1`，`sample_inertia` 非负。
    #[test]
    fn the_tuning_validates() {
        assert!(ConfidenceTuning::default().validate().is_ok());
        assert_eq!(
            ConfidenceTuning {
                observation: 1.5,
                ..ConfidenceTuning::default()
            }
            .validate(),
            Err(ConfidenceError::OutOfRange {
                field: "observation"
            })
        );
        assert_eq!(
            ConfidenceTuning {
                sample_inertia: -0.1,
                ..ConfidenceTuning::default()
            }
            .validate(),
            Err(ConfidenceError::OutOfRange {
                field: "sample_inertia"
            })
        );
    }

    /// 预测那条便捷入口：把握进可靠度、误差进推力，方向由"兑现与否"决定。
    #[test]
    fn the_prediction_entry_point_splits_confidence_from_error() {
        let confirmed = ConfidenceEvidence::prediction(0.2, 0.9, true, now()).expect("valid");
        assert_eq!(confirmed.source(), EvidenceSource::PredictionSuccess);
        assert_eq!(confirmed.reliability(), 0.9);
        assert_eq!(confirmed.magnitude(), 0.2);
        assert!(confirmed.supports());

        let missed = ConfidenceEvidence::prediction(0.9, 0.5, false, now()).expect("valid");
        assert_eq!(missed.source(), EvidenceSource::PredictionError);
        assert!(!missed.supports());
    }
}
