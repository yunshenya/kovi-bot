//! Hypothesis: an explicit "we are not sure" that is never silently upgraded
//! to fact (v4 §27–33, §182).
//!
//! Known / Suspected / Unknown are distinct. A hypothesis carries evidence
//! both for and against, a status, a TTL, and merges with a sibling sharing
//! the same proposition key instead of multiplying.

use super::ObservationId;
use super::observation::{Observation, ObservationSource};
use super::{
    WorldScope, WorldValidationError,
    common::{
        MAX_EVIDENCE_REFS, MAX_WORLD_VALUE_CHARS, clamp_unit, dedupe, validate_text, validate_unit,
    },
};
use crate::confidence::{
    ConfidenceEvidence, ConfidenceRevision, ConfidenceTrail, ConfidenceTuning, EvidenceSource,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_HYPOTHESIS_TEXT_BYTES: usize = MAX_WORLD_VALUE_CHARS * 2;
pub const MAX_HYPOTHESIS_TEXT_CHARS: usize = MAX_WORLD_VALUE_CHARS;
pub const MAX_ACTIVE_HYPOTHESES_PER_PERSON: usize = 16;
pub const MAX_ACTIVE_HYPOTHESES_PER_CONVERSATION: usize = 16;
/// 一条观察最多同时修订几条假设。
///
/// 4 的口径：一句话可以是好几件事的证据，但不该同时撼动一整片看法。超出的那些
/// 仍然会留下观察本身，只是不在这一条上记账——下一次相关的观察会轮到它们。
pub const MAX_HYPOTHESIS_REVISIONS_PER_OBSERVATION: usize = 4;
/// Minimum confidence for a hypothesis to be created at all (v4 §31).
pub const MIN_HYPOTHESIS_CREATE_CONFIDENCE: f32 = 0.20;

/// Lifecycle status of a hypothesis (v4 §29).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HypothesisStatus {
    Active,
    Supported,
    Rejected,
    Superseded,
    Expired,
    Unknown,
}

impl HypothesisStatus {
    #[must_use]
    pub const fn is_resolved(self) -> bool {
        matches!(
            self,
            Self::Supported | Self::Rejected | Self::Superseded | Self::Expired
        )
    }
}

/// A proposition with a normalization key for dedupe/merge (v4 §148).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldProposition {
    text: String,
    key: String,
}

impl WorldProposition {
    pub fn new(text: impl Into<String>) -> Result<Self, WorldValidationError> {
        let text = validate_text(text, "hypothesis proposition")?;
        let key = normalized_proposition(&text);
        Ok(Self { text, key })
    }

    pub fn validate(&self) -> Result<(), WorldValidationError> {
        validate_text(self.text.clone(), "hypothesis proposition")?;
        if normalized_proposition(&self.text) != self.key {
            return Err(WorldValidationError::InvalidState {
                reason: "proposition normalized key mismatch",
            });
        }
        Ok(())
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Is `other` the direct negation of this proposition ("not ..." pair)?
    #[must_use]
    pub fn is_negation(&self, other: &WorldProposition) -> bool {
        let a = self.key.strip_prefix("not").unwrap_or(&self.key);
        let b = other.key.strip_prefix("not").unwrap_or(&other.key);
        !a.is_empty() && !b.is_empty() && a == b && self.key != other.key
    }
}

/// Normalize a proposition into a stable dedupe key: lowercase with all
/// whitespace removed (so "用户 生气" and "用户生气" are the same key).
#[must_use]
pub fn normalized_proposition(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("")
}

/// A single hypothesis (v4 §28).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hypothesis {
    id: super::HypothesisId,
    proposition: WorldProposition,
    scope: WorldScope,
    confidence: f32,
    evidence_for: Vec<ObservationId>,
    evidence_against: Vec<ObservationId>,
    status: HypothesisStatus,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    version: u64,
    /// 最近几步置信度的修订痕迹。
    ///
    /// **它不落库**：宿主那七张表里没有它的位置，`restore` 重建出来的是空痕迹。
    /// 它是"她为什么这么想"的现场记录，不是这条假设的一部分——重启之后置信度还在，
    /// 只是它最近一次怎么变的看不到了。
    confidence_trail: ConfidenceTrail,
}

impl Hypothesis {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: super::HypothesisId,
        proposition: WorldProposition,
        scope: WorldScope,
        confidence: f32,
        created_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<Self, WorldValidationError> {
        let confidence = clamp_unit(confidence);
        if confidence < MIN_HYPOTHESIS_CREATE_CONFIDENCE {
            return Err(WorldValidationError::InvalidState {
                reason: "hypothesis confidence below creation threshold",
            });
        }
        let hypothesis = Self {
            id,
            proposition,
            scope,
            confidence,
            evidence_for: Vec::new(),
            evidence_against: Vec::new(),
            status: HypothesisStatus::Active,
            created_at,
            updated_at: created_at,
            expires_at,
            version: 1,
            confidence_trail: ConfidenceTrail::new(),
        };
        hypothesis.validate()?;
        Ok(hypothesis)
    }

    /// 从持久化状态重建（与 `Situation::restore` / `SocialSceneState::restore`
    /// 同一形状）。
    ///
    /// 少了它，装载方只能用 `new` + `add_evidence` 拼：`status` 一律回到 Active、
    /// `updated_at` 一律回到 `created_at`、`version` 一律回到 1。已经判定过
    /// （Supported / Refuted）的假设重启后会被当成"还在观察"，而基于 `updated_at`
    /// 的 `freshness_at` 随之偏移——它同时喂着 `prune_expired` 与快照的新鲜度分级。
    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        id: super::HypothesisId,
        proposition: WorldProposition,
        scope: WorldScope,
        confidence: f32,
        evidence_for: Vec<ObservationId>,
        evidence_against: Vec<ObservationId>,
        status: HypothesisStatus,
        created_at: DateTime<Utc>,
        updated_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
        version: u64,
    ) -> Result<Self, WorldValidationError> {
        let hypothesis = Self {
            id,
            proposition,
            scope,
            confidence: clamp_unit(confidence),
            evidence_for,
            evidence_against,
            status,
            created_at,
            updated_at,
            expires_at,
            version,
            confidence_trail: ConfidenceTrail::new(),
        };
        hypothesis.validate()?;
        Ok(hypothesis)
    }

    pub fn validate(&self) -> Result<(), WorldValidationError> {
        self.proposition.validate()?;
        validate_unit(self.confidence, "hypothesis confidence")?;
        if self.version == 0 {
            return Err(WorldValidationError::ZeroVersion);
        }
        if self.evidence_for.len() > MAX_EVIDENCE_REFS {
            return Err(WorldValidationError::TooManyItems {
                field: "evidence for",
                length: self.evidence_for.len(),
                maximum: MAX_EVIDENCE_REFS,
            });
        }
        if self.evidence_against.len() > MAX_EVIDENCE_REFS {
            return Err(WorldValidationError::TooManyItems {
                field: "evidence against",
                length: self.evidence_against.len(),
                maximum: MAX_EVIDENCE_REFS,
            });
        }
        for id in self.evidence_for.iter().chain(self.evidence_against.iter()) {
            if self.evidence_for.contains(id) && self.evidence_against.contains(id) {
                return Err(WorldValidationError::InvalidState {
                    reason: "the same observation counts for and against one hypothesis",
                });
            }
        }
        if self.updated_at < self.created_at {
            return Err(WorldValidationError::InvalidTimestamp {
                reason: "hypothesis update predates its creation",
            });
        }
        if let Some(expires_at) = self.expires_at
            && expires_at < self.created_at
        {
            return Err(WorldValidationError::InvalidTimestamp {
                reason: "hypothesis expires before creation",
            });
        }
        if self.status == HypothesisStatus::Supported && self.evidence_for.is_empty() {
            return Err(WorldValidationError::InvalidState {
                reason: "supported hypothesis has no evidence",
            });
        }
        Ok(())
    }

    #[must_use]
    pub const fn id(&self) -> super::HypothesisId {
        self.id
    }

    #[must_use]
    pub fn proposition(&self) -> &WorldProposition {
        &self.proposition
    }

    #[must_use]
    pub const fn scope(&self) -> WorldScope {
        self.scope
    }

    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    #[must_use]
    pub fn evidence_for(&self) -> &[ObservationId] {
        &self.evidence_for
    }

    #[must_use]
    pub fn evidence_against(&self) -> &[ObservationId] {
        &self.evidence_against
    }

    #[must_use]
    pub const fn status(&self) -> HypothesisStatus {
        self.status
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Same proposition key (dedupe/merge target).
    #[must_use]
    pub fn same_proposition(&self, other: &Hypothesis) -> bool {
        self.proposition.key() == other.proposition.key()
    }

    /// Can this hypothesis coexist with `other`? Contradictory pairs may
    /// coexist until evidence grows (v4 §149), but duplicated keys cannot.
    #[must_use]
    pub fn can_coexist(&self, other: &Hypothesis) -> bool {
        if self.scope != other.scope {
            return true;
        }
        !self.same_proposition(other) || self.proposition.is_negation(&other.proposition)
    }

    /// Merge another hypothesis with the same proposition: evidence union,
    /// latest timestamps, confidence = max (v4 §88, §148).
    pub fn merge(&mut self, other: Hypothesis) -> Result<(), WorldValidationError> {
        other.validate()?;
        if !self.same_proposition(&other) {
            return Err(WorldValidationError::DuplicateItem {
                field: "hypothesis merge mismatch",
            });
        }
        // 先在**副本**上改完再验，最后一步才落到 `self`：`dedupe` 只做去重、
        // 不设上限，两条各 32 条证据的假设合并出 64 条时 `validate()` 会失败——
        // 若此时已经写回 `self`，这条假设就永远停在非法状态，而
        // `WorldModel::validate()` 从此恒假、宿主"拒绝持久化"（整个世界的落库
        // 被一条坏记录冻结）。
        let mut merged = self.clone();
        let mut evidence_for = merged.evidence_for.clone();
        evidence_for.extend(other.evidence_for);
        merged.evidence_for = dedupe(evidence_for, "evidence for", true)?;
        let mut evidence_against = merged.evidence_against.clone();
        evidence_against.extend(other.evidence_against);
        merged.evidence_against = dedupe(evidence_against, "evidence against", true)?;
        proof_disjoint(&merged.evidence_for, &merged.evidence_against)?;
        if other.confidence > merged.confidence {
            merged.confidence = other.confidence;
        }
        if other.updated_at > merged.updated_at {
            merged.updated_at = other.updated_at;
        }
        // `None` 是"永不过期"，它在 `max()` 下输给任何 `Some`——合并一条带 TTL 的
        // 假设会把"永远成立"降级成"到点失效"。只有两边都有期限时才取较晚的那个。
        merged.expires_at = match (merged.expires_at, other.expires_at) {
            (None, _) | (_, None) => None,
            (Some(left), Some(right)) => Some(left.max(right)),
        };
        merged.version = merged.version.saturating_add(1);
        merged.validate()?;
        *self = merged;
        Ok(())
    }

    /// 一条被陈述出来的命题，对这个假设来说是支持、反对，还是无关。
    ///
    /// 只有字面相同（支持）与正好相反（反对）两种关系算数。**不做相似度判断**：
    /// 那是模型与 `mind` 的相关性层的事，"随便沾点边就算证据"会让假设的置信度
    /// 被一堆无关的观察推着走。
    #[must_use]
    pub fn evidence_direction_for(&self, stated: &WorldProposition) -> Option<bool> {
        if self.proposition == *stated {
            Some(true)
        } else if self.proposition.is_negation(stated) {
            Some(false)
        } else {
            None
        }
    }

    /// **用一条观察修订这个假设的置信度。**
    ///
    /// 这是 Phase 6 之前最刺眼的一处缺口：`add_evidence` 只把观察 id 记进
    /// `evidence_for` / `evidence_against` 并抬 `version`，**置信度一个数都不动**。
    /// 于是"她有多信这件事"永远是建它的时候模型随手写下的那个字面量，看到一百条
    /// 支持证据和一条都没有，读数完全一样。
    ///
    /// 现在它按 [`crate::confidence`] 的共用规则走，两件事因此成立：
    ///
    /// - **证据本身带着分量**：观察自己的 `effective_confidence()`（自带 confidence
    ///   再按来源封顶——工具结果 1.0、用户直述 0.95、模型抽取 0.6）就是这条证据的
    ///   可靠度。此前那个读数算了却没人用。
    /// - **单个低质量证据撼不动一条有底子的看法**：这个假设已经有几条证据，这一步
    ///   能走的比例就按 `1 / (1 + 条数 × sample_inertia)` 缩小。
    ///
    /// 来源按证据的性质取：用户直述算"明说"，同向的第二次及以后算"反复看见"，
    /// 其余算一次"观察"。每一步的痕迹记进 [`Self::confidence_trail`]。
    pub fn apply_observation(
        &mut self,
        observation: &Observation,
        for_hypothesis: bool,
        tuning: ConfidenceTuning,
        now: DateTime<Utc>,
    ) -> Result<ConfidenceRevision, WorldValidationError> {
        if now < self.updated_at {
            return Err(WorldValidationError::InvalidTimestamp {
                reason: "evidence predates hypothesis update",
            });
        }
        let observation_id = observation.id();
        let already_recorded = if for_hypothesis {
            self.evidence_for.contains(&observation_id)
        } else {
            self.evidence_against.contains(&observation_id)
        };
        if already_recorded {
            // 同一条观察记两次不是两条证据。这一点必须在这里挡住：否则重复投递
            // 同一个事件就能把置信度推上去，而"反复看见"从此不再需要真的反复。
            return Err(WorldValidationError::DuplicateItem {
                field: "hypothesis evidence",
            });
        }
        let repeated = for_hypothesis && !self.evidence_for.is_empty();
        let source = evidence_source_of(observation, repeated);
        let evidence = ConfidenceEvidence::new(
            source,
            observation.effective_confidence(),
            1,
            1.0,
            for_hypothesis,
            now,
        )
        .map_err(|_| WorldValidationError::InvalidState {
            reason: "hypothesis evidence is out of range",
        })?;
        let prior_observations = self
            .evidence_for
            .len()
            .saturating_add(self.evidence_against.len())
            .try_into()
            .unwrap_or(u32::MAX);
        let revision =
            ConfidenceRevision::revise(self.confidence, &evidence, prior_observations, tuning);

        let target = if for_hypothesis {
            &mut self.evidence_for
        } else {
            &mut self.evidence_against
        };
        if target.len() >= MAX_EVIDENCE_REFS {
            return Err(WorldValidationError::TooManyItems {
                field: "evidence refs",
                length: target.len() + 1,
                maximum: MAX_EVIDENCE_REFS,
            });
        }
        target.push(observation_id);
        self.confidence = revision.revised();
        self.confidence_trail.record(revision);
        self.updated_at = now;
        self.version = self.version.saturating_add(1);
        Ok(revision)
    }

    /// 最近几步置信度的修订痕迹（"它为什么是这个数"）。
    #[must_use]
    pub const fn confidence_trail(&self) -> &ConfidenceTrail {
        &self.confidence_trail
    }

    /// Resolve this hypothesis (validate the status transition).
    pub fn resolve(
        &mut self,
        status: HypothesisStatus,
        now: DateTime<Utc>,
    ) -> Result<(), WorldValidationError> {
        if !status.is_resolved() {
            return Err(WorldValidationError::InvalidTransition {
                from: hypothesis_status_label(self.status),
                to: hypothesis_status_label(status),
            });
        }
        if self.status != HypothesisStatus::Active {
            return Err(WorldValidationError::InvalidTransition {
                from: hypothesis_status_label(self.status),
                to: hypothesis_status_label(status),
            });
        }
        if now < self.updated_at {
            return Err(WorldValidationError::InvalidTimestamp {
                reason: "resolution predates hypothesis update",
            });
        }
        self.status = status;
        self.updated_at = now;
        self.version = self.version.saturating_add(1);
        self.validate()
    }

    #[must_use]
    pub fn freshness_at(&self, now: DateTime<Utc>) -> super::Freshness {
        super::temporal::freshness_at(self.updated_at, self.expires_at, now)
    }

    #[must_use]
    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        matches!(self.freshness_at(now), super::Freshness::Expired)
    }
}

/// 一条观察算哪一类证据。
///
/// `DirectUserStatement` 是唯一会被升格成"用户明说"的一档——他直接告诉她的，
/// 与"她自己看到/模型抽出来"不是一回事，权重表里也差着档次。同向的第二次及以后
/// 算"反复看见"：反复本身就是证据（`ConfidenceEvidence::observations` 那条路留给了
/// 一次带来多条证据的调用方）。
fn evidence_source_of(observation: &Observation, repeated: bool) -> EvidenceSource {
    match observation.source() {
        ObservationSource::DirectUserStatement => EvidenceSource::ExplicitUserInfo,
        _ if repeated => EvidenceSource::RepeatedEvidence,
        _ => EvidenceSource::Observation,
    }
}

fn hypothesis_status_label(status: HypothesisStatus) -> &'static str {
    match status {
        HypothesisStatus::Active => "active",
        HypothesisStatus::Supported => "supported",
        HypothesisStatus::Rejected => "rejected",
        HypothesisStatus::Superseded => "superseded",
        HypothesisStatus::Expired => "expired",
        HypothesisStatus::Unknown => "unknown",
    }
}

fn proof_disjoint(
    evidence_for: &[ObservationId],
    evidence_against: &[ObservationId],
) -> Result<(), WorldValidationError> {
    for id in evidence_for {
        if evidence_against.contains(id) {
            return Err(WorldValidationError::InvalidState {
                reason: "the same observation counts for and against one hypothesis",
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PersonId;
    use crate::world_model::observation::{ObservationDraft, ObservationKind, ObservationPayload};
    use chrono::Duration;

    /// 造一条观察：`source` 决定它的来源权重，`confidence` 是它自报的把握。
    /// 两者合起来就是 `effective_confidence()`——本次修订用的可靠度。
    fn observation(
        source: ObservationSource,
        confidence: f32,
        content: &str,
        now: DateTime<Utc>,
    ) -> Observation {
        let payload = ObservationPayload::new(content, None::<&str>).expect("payload");
        ObservationDraft::new(
            WorldScope::Global,
            ObservationKind::MessageReceived,
            source,
            payload,
            confidence,
            None,
        )
        .expect("draft")
        .build(
            super::super::ObservationId::new(),
            crate::EventId::new(),
            now,
        )
        .expect("observation")
    }

    fn note(
        source: ObservationSource,
        confidence: f32,
        content: &str,
        now: DateTime<Utc>,
    ) -> Observation {
        observation(source, confidence, content, now)
    }

    fn hypothesis(text: &str, confidence: f32, now: DateTime<Utc>) -> Hypothesis {
        Hypothesis::new(
            super::super::HypothesisId::new(),
            WorldProposition::new(text).expect("proposition"),
            WorldScope::Person {
                person_id: PersonId::new(),
            },
            confidence,
            now,
            None,
        )
        .expect("hypothesis")
    }

    #[test]
    fn creation_threshold_prevents_low_quality_hypotheses() {
        let now = Utc::now();
        assert!(
            Hypothesis::new(
                super::super::HypothesisId::new(),
                WorldProposition::new("可能忙").expect("proposition"),
                WorldScope::Global,
                0.1,
                now,
                None,
            )
            .is_err()
        );
        assert!(
            Hypothesis::new(
                super::super::HypothesisId::new(),
                WorldProposition::new("可能忙").expect("proposition"),
                WorldScope::Global,
                MIN_HYPOTHESIS_CREATE_CONFIDENCE,
                now,
                None,
            )
            .is_ok()
        );
    }

    #[test]
    fn merge_unions_evidence_and_keeps_max_confidence() {
        let now = Utc::now();
        let mut a = hypothesis("tool A 可能恢复", 0.4, now);
        let b = hypothesis("tool A 可能恢复", 0.7, now);
        let obs = note(ObservationSource::ToolResult, 0.9, "tool A 恢复了", now);
        let obs_id = obs.id();
        a.apply_observation(&obs, true, ConfidenceTuning::default(), now)
            .expect("evidence");
        let bumped = a.confidence();
        a.merge(b).expect("merge");
        assert_eq!(a.confidence(), 0.7, "合并取更高的一条");
        assert!(bumped > 0.4, "证据先把它抬上去过：{bumped}");
        assert_eq!(a.evidence_for(), &[obs_id]);
        assert_eq!(a.version(), 3); // new + evidence + merge
    }

    #[test]
    fn a_failed_merge_leaves_the_target_untouched() {
        // `dedupe` 只去重、不设上限，所以两条证据都攒满的假设合并之后会超限、
        // `validate()` 失败。旧实现是"先写回 self 再验"，失败之后这条假设就永远
        // 停在非法状态，而 WorldModel::validate() 从此恒假、宿主拒绝持久化——
        // 一条坏记录冻结整个世界的落库。
        let now = Utc::now();
        let mut a = hypothesis("合并失败的假设", 0.4, now);
        let mut b = hypothesis("合并失败的假设", 0.5, now);
        for index in 0..MAX_EVIDENCE_REFS {
            let content = format!("证据 {index}");
            a.apply_observation(
                &note(ObservationSource::ToolResult, 0.5, &content, now),
                true,
                ConfidenceTuning::default(),
                now,
            )
            .expect("a 的证据");
            b.apply_observation(
                &note(ObservationSource::ToolResult, 0.5, &content, now),
                true,
                ConfidenceTuning::default(),
                now,
            )
            .expect("b 的证据");
        }
        let before = a.clone();
        assert!(a.merge(b).is_err(), "超出证据上限应当失败");
        assert_eq!(a, before, "失败的合并不得改动目标，哪怕只改了一半");
        a.validate().expect("目标仍然合法");
    }

    #[test]
    fn merging_never_downgrades_an_eternal_hypothesis_to_a_ttl_one() {
        // `None`（永不过期）在 `Ord` 下小于任何 `Some`，用 max() 合并会把
        // "一直成立"变成"到点失效"。
        let now = Utc::now();
        let mut eternal = hypothesis("她一直喜欢猫", 0.4, now);
        let ttl = Hypothesis::new(
            super::super::HypothesisId::new(),
            WorldProposition::new("她一直喜欢猫").expect("proposition"),
            WorldScope::Person {
                person_id: PersonId::new(),
            },
            0.5,
            now,
            Some(now + Duration::hours(1)),
        )
        .expect("ttl hypothesis");
        eternal.merge(ttl).expect("merge");
        assert_eq!(eternal.expires_at(), None, "永不过期不该被 TTL 覆盖");
    }

    #[test]
    fn negation_pairs_coexist_and_dedupe_by_key() {
        let now = Utc::now();
        let person_id = PersonId::new();
        let make = |text: &str, confidence: f32| {
            Hypothesis::new(
                super::super::HypothesisId::new(),
                WorldProposition::new(text).expect("proposition"),
                WorldScope::Person { person_id },
                confidence,
                now,
                None,
            )
            .expect("hypothesis")
        };
        let a = make("用户生气", 0.25);
        let b = make("not 用户生气", 0.3);
        assert!(a.proposition().is_negation(b.proposition()));
        assert!(a.can_coexist(&b));
        let c = make("用户 生气", 0.5);
        assert!(a.same_proposition(&c));
        assert!(!a.can_coexist(&c));
    }

    /// **证据真的会改置信度了。**
    ///
    /// 在此之前 `add_evidence` 只记 id 与 version，`confidence` 一动不动——
    /// 一百条支持证据与一条都没有，读数完全一样。
    #[test]
    fn repeated_evidence_raises_confidence_and_a_contradiction_lowers_it() {
        let now = Utc::now();
        let tuning = ConfidenceTuning::default();
        let mut h = hypothesis("她会来", 0.5, now);

        let first = h
            .apply_observation(
                &note(ObservationSource::ToolResult, 0.9, "她来了", now),
                true,
                tuning,
                now,
            )
            .expect("first");
        assert!(first.source() == EvidenceSource::Observation);
        assert!(h.confidence() > 0.5, "支持证据该把它抬上去");

        let after_first = h.confidence();
        let second = h
            .apply_observation(
                &note(ObservationSource::ToolResult, 0.9, "她又来了", now),
                true,
                tuning,
                now,
            )
            .expect("second");
        assert_eq!(
            second.source(),
            EvidenceSource::RepeatedEvidence,
            "同向的第二次算「反复看见」"
        );
        assert!(h.confidence() > after_first, "反复看见继续累积");

        let before_contradiction = h.confidence();
        let contradiction = h
            .apply_observation(
                &note(ObservationSource::ToolResult, 0.9, "她没来", now),
                false,
                tuning,
                now,
            )
            .expect("contradiction");
        assert!(!contradiction.supports());
        assert!(
            h.confidence() < before_contradiction,
            "反面证据该把它压下去：{before_contradiction} -> {}",
            h.confidence()
        );
        assert_eq!(h.evidence_against().len(), 1);
        assert_eq!(h.evidence_for().len(), 2);
    }

    /// **一条低质量证据撼不动一条有底子的假设。**
    ///
    /// 模型抽取（来源权重 0.6）自报 0.2 的把握，落在一条已经攒了十条证据的假设上，
    /// 只能走完剩余距离的百分之一左右；同一条证据落在没底子的假设上推得动得多。
    #[test]
    fn one_weak_observation_cannot_swing_an_established_hypothesis() {
        let now = Utc::now();
        let tuning = ConfidenceTuning::default();
        let weak = note(
            ObservationSource::ModelExtraction,
            0.2,
            "她好像不太高兴",
            now,
        );

        let mut established = hypothesis("她不高兴", 0.5, now);
        for index in 0..10 {
            let content = format!("她看起来不高兴 {index}");
            established
                .apply_observation(
                    &note(ObservationSource::SystemState, 0.9, &content, now),
                    true,
                    tuning,
                    now,
                )
                .expect("build-up");
        }
        let before = established.confidence();
        let revision = established
            .apply_observation(&weak, true, tuning, now)
            .expect("weak evidence");
        assert!(
            revision.push() < 0.05,
            "十条证据垫底时这一步只该走几个百分点：push={}",
            revision.push()
        );
        assert!((established.confidence() - before).abs() < 0.02);

        let mut green = hypothesis("她不高兴", before, now);
        let green_revision = green
            .apply_observation(&weak, true, tuning, now)
            .expect("weak evidence");
        assert!(
            green_revision.revised() > revision.revised(),
            "同一条证据在没底子的假设上推得动得多：{} vs {}",
            green_revision.revised(),
            revision.revised()
        );
    }

    /// **用户明说是最硬的一档**：同一件事，他直接讲 vs 系统状态推出来，
    /// 前者的可靠度更高。
    #[test]
    fn a_direct_user_statement_outweighs_a_derived_observation() {
        let now = Utc::now();
        let tuning = ConfidenceTuning::default();
        let mut told = hypothesis("她喜欢猫", 0.5, now);
        let mut derived = hypothesis("她喜欢猫", 0.5, now);

        told.apply_observation(
            &note(ObservationSource::DirectUserStatement, 0.9, "我喜欢猫", now),
            true,
            tuning,
            now,
        )
        .expect("told");
        derived
            .apply_observation(
                &note(
                    ObservationSource::DerivedObservation,
                    0.9,
                    "她提到过猫",
                    now,
                ),
                true,
                tuning,
                now,
            )
            .expect("derived");

        assert!(
            told.confidence() > derived.confidence(),
            "明说该比推出来的更硬：{} vs {}",
            told.confidence(),
            derived.confidence()
        );
        assert_eq!(
            told.confidence_trail().latest().map(|step| step.source()),
            Some(EvidenceSource::ExplicitUserInfo)
        );
    }

    /// 痕迹留在假设自己身上：**旧值 → 证据 → 误差 → 新值**，事后答得出"为什么"。
    #[test]
    fn the_hypothesis_keeps_its_confidence_trail() {
        let now = Utc::now();
        let mut h = hypothesis("明天会下雨", 0.6, now);
        h.apply_observation(
            &note(ObservationSource::SystemState, 0.8, "天气预报说下雨", now),
            true,
            ConfidenceTuning::default(),
            now,
        )
        .expect("evidence");

        let trail = h.confidence_trail();
        assert_eq!(trail.len(), 1);
        let line = trail.describe();
        assert!(line.contains("confidence 0.600->"), "{line}");
        assert!(line.contains("evidence=observation"), "{line}");
        assert!(trail.latest().is_some_and(ConfidenceRevision::changed));

        // 同一条观察记两次不是两条证据：否则重复投递同一个事件就能把置信度推上去，
        // "反复看见"从此不再需要真的反复。
        let mut again = hypothesis("明天会下雨", 0.6, now);
        let same = note(ObservationSource::SystemState, 0.8, "天气预报说下雨", now);
        again
            .apply_observation(&same, true, ConfidenceTuning::default(), now)
            .expect("first");
        let after_first = again.confidence();
        assert!(
            again
                .apply_observation(&same, true, ConfidenceTuning::default(), now)
                .is_err(),
            "同一条观察不能算两遍"
        );
        assert_eq!(again.evidence_for().len(), 1);
        assert_eq!(again.confidence(), after_first, "被拒的那次一个数都不该动");
    }

    #[test]
    fn contradiction_and_resolution_workflow() {
        let now = Utc::now();
        let mut h = hypothesis("任务会失败", 0.5, now);
        let obs_a = note(ObservationSource::ToolResult, 0.9, "任务失败了", now);
        let obs_b = note(ObservationSource::ToolResult, 0.9, "任务没失败", now);
        let (id_a, id_b) = (obs_a.id(), obs_b.id());
        h.apply_observation(&obs_a, true, ConfidenceTuning::default(), now)
            .expect("for");
        h.apply_observation(&obs_b, false, ConfidenceTuning::default(), now)
            .expect("against");
        assert_eq!(h.evidence_for(), &[id_a]);
        assert_eq!(h.evidence_against(), &[id_b]);

        h.resolve(HypothesisStatus::Supported, now)
            .expect("supported");
        assert_eq!(h.status(), HypothesisStatus::Supported);
        // Resolved hypotheses cannot resolve again.
        assert!(h.resolve(HypothesisStatus::Rejected, now).is_err());
    }

    #[test]
    fn expiry_is_tracked() {
        let now = Utc::now();
        let h = Hypothesis::new(
            super::super::HypothesisId::new(),
            WorldProposition::new("可能忙").expect("proposition"),
            WorldScope::Global,
            0.3,
            now,
            Some(now + Duration::seconds(60)),
        )
        .expect("hypothesis");
        assert!(!h.is_expired_at(now + Duration::seconds(59)));
        assert!(h.is_expired_at(now + Duration::seconds(61)));
    }

    #[test]
    fn normalization_is_case_and_space_insensitive() {
        assert_eq!(normalized_proposition("  用户 生气 "), "用户生气");
        assert_eq!(normalized_proposition("USER  busy"), "userbusy");
    }
}
