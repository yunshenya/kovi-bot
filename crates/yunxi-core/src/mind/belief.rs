use super::common::{
    MAX_EVIDENCE_REFS, MindScope, MindValidationError, SCHEMA_VERSION, looks_sensitive,
    normalized_key, validate_mind_text, validate_signed_unit, validate_unit,
};
use super::episode::EpisodeId;
use crate::confidence::{ConfidenceEvidence, ConfidenceRevision, ConfidenceTrail, EvidenceSource};
use crate::{EventId, MemoryId, MessageId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

mind_id!(BeliefId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeliefSource {
    Seed,
    Experience,
    Conversation,
    ToolResult,
    Reflection,
    Inference,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidencePolarity {
    Supports,
    Contradicts,
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum EvidenceKind {
    Event(EventId),
    Message(MessageId),
    Memory(MemoryId),
    Episode(EpisodeId),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceRef {
    kind: EvidenceKind,
    polarity: EvidencePolarity,
    reliability: f32,
    observed_at: DateTime<Utc>,
}

impl EvidenceRef {
    pub fn new(
        kind: EvidenceKind,
        polarity: EvidencePolarity,
        reliability: f32,
        observed_at: DateTime<Utc>,
    ) -> Result<Self, MindValidationError> {
        Ok(Self {
            kind,
            polarity,
            reliability: validate_unit(reliability, "evidence reliability")?,
            observed_at,
        })
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        validate_unit(self.reliability, "evidence reliability")?;
        Ok(())
    }

    #[must_use]
    pub const fn kind(&self) -> EvidenceKind {
        self.kind
    }

    #[must_use]
    pub const fn polarity(&self) -> EvidencePolarity {
        self.polarity
    }

    #[must_use]
    pub const fn reliability(&self) -> f32 {
        self.reliability
    }

    #[must_use]
    pub const fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Belief {
    id: BeliefId,
    scope: MindScope,
    proposition: String,
    proposition_key: String,
    confidence: f32,
    stability: f32,
    source: BeliefSource,
    evidence_refs: Vec<EvidenceRef>,
    contradiction_count: u32,
    last_contradicted_at: Option<DateTime<Utc>>,
    valid_until: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    version: u64,
    schema_version: u16,
    /// 最近几步置信度的修订痕迹（**旧值 → 证据 → 误差 → 新值**）。
    ///
    /// 落库走的是整条 `Belief` 的 JSONB 载荷，所以它跟着一起存；旧行没有这一项，
    /// 反序列化时按空痕迹处理（`#[serde(default)]`）。
    #[serde(default)]
    confidence_trail: ConfidenceTrail,
}

impl Belief {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: BeliefId,
        scope: MindScope,
        proposition: impl Into<String>,
        confidence: f32,
        stability: f32,
        source: BeliefSource,
        evidence_refs: Vec<EvidenceRef>,
        valid_until: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<Self, MindValidationError> {
        let proposition = validate_mind_text(proposition, "belief proposition")?;
        let belief = Self {
            id,
            scope,
            proposition_key: normalized_key(&proposition),
            proposition,
            confidence: validate_unit(confidence, "belief confidence")?,
            stability: validate_unit(stability, "belief stability")?,
            source,
            evidence_refs,
            contradiction_count: 0,
            last_contradicted_at: None,
            valid_until,
            created_at: now,
            updated_at: now,
            version: 1,
            schema_version: SCHEMA_VERSION,
            confidence_trail: ConfidenceTrail::new(),
        };
        belief.validate()?;
        Ok(belief)
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        let proposition = validate_mind_text(self.proposition.clone(), "belief proposition")?;
        if normalized_key(&proposition) != self.proposition_key {
            return Err(MindValidationError::InvalidProposal {
                reason: "belief proposition key does not match its proposition",
            });
        }
        validate_unit(self.confidence, "belief confidence")?;
        validate_unit(self.stability, "belief stability")?;
        if self.version == 0 {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.schema_version != SCHEMA_VERSION {
            return Err(MindValidationError::InvalidProposal {
                reason: "unsupported belief schema version",
            });
        }
        if self.updated_at < self.created_at {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "belief updated_at predates created_at",
            });
        }
        if self
            .valid_until
            .is_some_and(|until| until <= self.created_at)
        {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "belief valid_until must follow created_at",
            });
        }
        if self.evidence_refs.len() > MAX_EVIDENCE_REFS {
            return Err(MindValidationError::TooManyItems {
                field: "belief evidence",
                length: self.evidence_refs.len(),
                maximum: MAX_EVIDENCE_REFS,
            });
        }
        let mut evidence = HashSet::new();
        for item in &self.evidence_refs {
            item.validate()?;
            if !evidence.insert(item.kind()) {
                return Err(MindValidationError::Duplicate {
                    field: "belief evidence reference",
                });
            }
        }
        if matches!(self.scope, MindScope::Person { .. })
            && matches!(
                self.source,
                BeliefSource::Inference | BeliefSource::Reflection
            )
            && looks_sensitive(&self.proposition)
        {
            return Err(MindValidationError::SensitivePersonInference);
        }
        Ok(())
    }

    /// 最近几步置信度的修订痕迹（"它为什么是这个数"）。
    #[must_use]
    pub const fn confidence_trail(&self) -> &ConfidenceTrail {
        &self.confidence_trail
    }

    /// 这条看法此刻有多少条证据垫底（样本阻尼用的就是它）。
    #[must_use]
    pub fn evidence_refs_len(&self) -> usize {
        self.evidence_refs.len()
    }

    pub fn apply_delta(
        &self,
        confidence_delta: f32,
        stability_delta: f32,
        evidence_refs: &[EvidenceRef],
        now: DateTime<Utc>,
    ) -> Result<Self, MindValidationError> {
        validate_signed_unit(confidence_delta, "belief confidence delta")?;
        validate_signed_unit(stability_delta, "belief stability delta")?;
        if now < self.updated_at {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "belief update predates the stored version",
            });
        }
        let mut updated = self.clone();
        let before = updated.confidence;
        updated.confidence = (updated.confidence + confidence_delta).clamp(0.0, 1.0);
        updated.stability = (updated.stability + stability_delta).clamp(0.0, 1.0);
        // **痕迹用的证据就是这一次真正到账的那些。** 没有证据却在动这个数，只有
        // 一种情况：她自己改了主意（`Retract`）——那不是关于世界的证据，是一项
        // 决定，所以它不留"证据"痕迹，改动的本身仍然看得见（`updated_at`/版本）。
        if let Some(evidence) = evidence_of(
            evidence_refs,
            evidence_source_of(self.source, confidence_delta >= 0.0),
            confidence_delta >= 0.0,
            now,
        ) {
            let prior_observations = self.evidence_refs.len().try_into().unwrap_or(u32::MAX);
            updated.confidence_trail.record(ConfidenceRevision::of_step(
                before,
                updated.confidence,
                &evidence,
                prior_observations,
            ));
        }
        if confidence_delta < 0.0
            || evidence_refs
                .iter()
                .any(|item| item.polarity() == EvidencePolarity::Contradicts)
        {
            updated.contradiction_count = updated.contradiction_count.saturating_add(1);
            updated.last_contradicted_at = Some(now);
        }
        for evidence in evidence_refs {
            if !updated
                .evidence_refs
                .iter()
                .any(|stored| stored.kind() == evidence.kind())
            {
                updated.evidence_refs.push(evidence.clone());
            }
        }
        if updated.evidence_refs.len() > MAX_EVIDENCE_REFS {
            updated
                .evidence_refs
                .sort_by_key(|evidence| evidence.observed_at());
            let excess = updated.evidence_refs.len() - MAX_EVIDENCE_REFS;
            updated.evidence_refs.drain(..excess);
        }
        updated.updated_at = now;
        updated.version = updated.version.saturating_add(1);
        updated.validate()?;
        Ok(updated)
    }

    /// 一次业务更新：证据增量 +（可选的）退休，**版本只自增一次**。
    ///
    /// 这是 update 路径唯一应当调用的入口。`valid_until` 是"这次更新之后这条
    /// 看法还算不算数"，它和证据属于同一次更新，不是第二次更新——存储层的契约是
    /// "每次 upsert 恰好 `expected + 1`"，所以一次业务更新只能自增一次版本。
    ///
    /// 这里曾经把它拆成 `apply_delta` + `retired_at` 两步，各加一次版本，于是
    /// 每一次"改主意"都被 `VersionConflict` 打回、整批反思一起回滚（2026-09-15
    /// 定位到的线上故障）。退休本身是有意义的：不退休的话 belief 只增不减，
    /// "容量上限"会变成一堵永久堵死的墙；退休也不是删除——记录还在，`valid_until`
    /// 之后不再出现在 active 查询里，追溯得到"她以前是这么想的"。
    pub fn apply_update(
        &self,
        confidence_delta: f32,
        stability_delta: f32,
        evidence_refs: &[EvidenceRef],
        now: DateTime<Utc>,
        valid_until: Option<DateTime<Utc>>,
    ) -> Result<Self, MindValidationError> {
        let updated = self.apply_delta(confidence_delta, stability_delta, evidence_refs, now)?;
        let Some(valid_until) = valid_until else {
            return Ok(updated);
        };
        // 只补有效期，不再动版本：`apply_delta` 已经代表这次更新。
        let mut retired = updated;
        retired.valid_until = Some(valid_until);
        retired.updated_at = retired.updated_at.max(valid_until);
        retired.validate()?;
        Ok(retired)
    }

    #[must_use]
    pub const fn id(&self) -> BeliefId {
        self.id
    }

    #[must_use]
    pub const fn scope(&self) -> MindScope {
        self.scope
    }

    #[must_use]
    pub fn proposition(&self) -> &str {
        &self.proposition
    }

    #[must_use]
    pub fn proposition_key(&self) -> &str {
        &self.proposition_key
    }

    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    #[must_use]
    pub const fn stability(&self) -> f32 {
        self.stability
    }

    #[must_use]
    pub const fn source(&self) -> BeliefSource {
        self.source
    }

    #[must_use]
    pub fn evidence_refs(&self) -> &[EvidenceRef] {
        &self.evidence_refs
    }

    #[must_use]
    pub const fn contradiction_count(&self) -> u32 {
        self.contradiction_count
    }

    #[must_use]
    pub const fn valid_until(&self) -> Option<DateTime<Utc>> {
        self.valid_until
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
    pub const fn version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.valid_until.is_none_or(|until| until > now)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeliefOperation {
    Upsert,
    Reinforce,
    Contradict,
    Retract,
}

/// **一条看法是怎么来的 → 这份证据有多可靠。**
///
/// 在此之前，生产路径上每一条证据的可靠度都写死 `0.55`：不是无害的占位符，而是
/// 真的在改变认知行为（Phase 6 起可靠度参与置信度修订）。于是"用户当面告诉她的"
/// 与"模型自己推出来的"在数值上完全一样——那是错的。
///
/// 这张表就是它的唯一 owner：**同一种来源在生产里只有一个可靠度**，值有名字、
/// 有理由，可以整体校准，不再散落在调用点里。数值不追求心理学精确，只要求次序
/// 说得通：当事人说的最硬，工具与经历次之，模型推断最软，而种子是身份地基。
#[must_use]
pub const fn reliability_of(source: BeliefSource) -> f32 {
    match source {
        // 身份地基：她本来就是这样，不是"观察到"的。
        BeliefSource::Seed => 1.0,
        // 用户明说：他直接告诉她的。
        BeliefSource::Conversation => 0.9,
        // 工具结果：外部事实，可复核。
        BeliefSource::ToolResult => 0.85,
        // 她自己的经历：真的发生过，但她的解读可能有偏差。
        BeliefSource::Experience => 0.7,
        // 反思：她对自己经历的二次加工，比经历本身软一档。
        BeliefSource::Reflection => 0.55,
        // 推断：模型/她自己想出来的结论，最软。
        BeliefSource::Inference => 0.4,
    }
}

/// 一批证据引用折成**一条**置信度证据：方向对得上的那些取平均可靠度、数条数。
///
/// `EvidenceRef::reliability` 在此之前是"存下来但从没人读"的字段——生产路径上
/// 每条都写 0.55。这里让它第一次真的参与运算：一条可靠度 0.9 的用户直述与一条
/// 0.2 的猜测，推动力不再一样。
///
/// 方向对不上的一条都不算：`Contradict` 的提案只吃 `Contradicts`（`Neutral` 两边
/// 都算，它本来就没站边），一条支持证据不该给一次反驳加码。
pub(crate) fn evidence_of(
    evidence_refs: &[EvidenceRef],
    source: EvidenceSource,
    supports: bool,
    now: DateTime<Utc>,
) -> Option<ConfidenceEvidence> {
    let mut count: u32 = 0;
    let mut total = 0.0_f32;
    for reference in evidence_refs {
        let counted = match reference.polarity() {
            EvidencePolarity::Neutral => true,
            EvidencePolarity::Supports => supports,
            EvidencePolarity::Contradicts => !supports,
        };
        if counted {
            count = count.saturating_add(1);
            total += reference.reliability();
        }
    }
    if count == 0 {
        return None;
    }
    ConfidenceEvidence::new(source, total / count as f32, count, 1.0, supports, now).ok()
}

/// 一条看法是怎么来的 → 这次修订算哪一类证据。
///
/// 这张表是"来源"这道要求在本领域的落点：被人告诉的（`Conversation` / `Seed`）
/// 按"用户明说"算，工具给的读数按"观察"算，而反思/经验/推断要**攒到两条以上**
/// 才够"反复看见"——她自己的想法不该比现实更硬。
#[must_use]
pub(crate) fn evidence_source_of(source: BeliefSource, supports: bool) -> EvidenceSource {
    match source {
        BeliefSource::Conversation | BeliefSource::Seed => EvidenceSource::ExplicitUserInfo,
        BeliefSource::ToolResult => EvidenceSource::Observation,
        BeliefSource::Experience | BeliefSource::Reflection | BeliefSource::Inference => {
            if supports {
                EvidenceSource::RepeatedEvidence
            } else {
                EvidenceSource::Observation
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BeliefUpdateProposal {
    pub operation: BeliefOperation,
    pub belief_id: Option<BeliefId>,
    pub expected_version: Option<u64>,
    pub scope: MindScope,
    pub proposition: String,
    pub confidence_delta: f32,
    pub stability_delta: f32,
    pub source: BeliefSource,
    pub evidence_refs: Vec<EvidenceRef>,
    pub valid_until: Option<DateTime<Utc>>,
}

impl BeliefUpdateProposal {
    pub fn validate(&self) -> Result<(), MindValidationError> {
        validate_mind_text(self.proposition.clone(), "belief proposal proposition")?;
        validate_signed_unit(self.confidence_delta, "belief confidence delta")?;
        validate_signed_unit(self.stability_delta, "belief stability delta")?;
        if self.evidence_refs.len() > MAX_EVIDENCE_REFS {
            return Err(MindValidationError::TooManyItems {
                field: "belief proposal evidence",
                length: self.evidence_refs.len(),
                maximum: MAX_EVIDENCE_REFS,
            });
        }
        if matches!(
            self.operation,
            BeliefOperation::Reinforce | BeliefOperation::Contradict
        ) && self.belief_id.is_none()
        {
            return Err(MindValidationError::InvalidProposal {
                reason: "belief update requires an existing belief id",
            });
        }
        if self.expected_version == Some(0) {
            return Err(MindValidationError::ZeroVersion);
        }
        for evidence in &self.evidence_refs {
            evidence.validate()?;
        }
        if matches!(self.scope, MindScope::Person { .. })
            && matches!(
                self.source,
                BeliefSource::Inference | BeliefSource::Reflection
            )
            && looks_sensitive(&self.proposition)
        {
            return Err(MindValidationError::SensitivePersonInference);
        }
        Ok(())
    }
}
