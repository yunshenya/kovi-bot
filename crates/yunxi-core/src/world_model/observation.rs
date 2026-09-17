//! Observation: what the system actually observed from the external world.
//!
//! "用户发来『面试过了』" is an observation. "用户很开心" is an inference.
//! Observations keep their source reliability, confidence, and TTL; they are
//! never silently promoted to facts (v4 §10–14, §178).

use super::{
    WorldScope, WorldValidationError,
    common::{
        MAX_WORLD_TEXT_BYTES, MAX_WORLD_TEXT_CHARS, clamp_unit, validate_text, validate_unit,
    },
};
use crate::EventId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Bounded size of one payload.
pub const MAX_OBSERVATION_PAYLOAD_BYTES: usize = MAX_WORLD_TEXT_BYTES;
pub const MAX_OBSERVATION_PAYLOAD_CHARS: usize = MAX_WORLD_TEXT_CHARS;
/// Maximum observations derived from a single world event.
pub const MAX_OBSERVATIONS_PER_EVENT: usize = 8;
/// Runtime observation retention cap (bounded, TTL-aware).
pub const MAX_RUNTIME_OBSERVATIONS: usize = 4_096;
/// Hard cap on observation TTL (1 year): observations are never eternal-ish.
pub const MAX_OBSERVATION_TTL_SECONDS: u64 = 31_536_000;
/// 一条观察最多被确认多少次（同一指纹的重复次数）。
///
/// 上限只影响"累计确认次数"这个读数的量级：修订规则按 `1 + 条数 × inertia`
/// 递减推动力，几十次之后单条重复已经推不动任何东西，再往上数只是让行里的
/// 数字变大。它不限制"这条观察还能不能被再次确认"——那由 TTL 与容量管。
pub const MAX_OBSERVATION_REAFFIRMATIONS: u32 = 1_024;

/// What kind of world event produced this observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationKind {
    /// Inbound user/host message text.
    MessageReceived,
    /// Tool execution returned a result.
    ToolResult,
    /// An action (send/deliver) completed.
    ActionResult,
    /// Host connectivity/state changed.
    HostState,
    /// System/sensor state (build status, file state, url status).
    SystemState,
    /// Conversation-level event (collision, floor change, answered pending).
    ConversationEvent,
}

/// Where the observation came from. Different sources carry different weight
/// (v4 §12): a statement by the user is not the same as a model extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationSource {
    DirectUserStatement,
    ToolResult,
    PlatformEvent,
    SystemState,
    ModelExtraction,
    DerivedObservation,
}

impl ObservationSource {
    /// Weight of this source: how much it can raise confidence on its own.
    #[must_use]
    pub const fn weight(self) -> f32 {
        match self {
            Self::DirectUserStatement => 0.95,
            Self::ToolResult => 1.0,
            Self::PlatformEvent => 0.9,
            Self::SystemState => 0.85,
            Self::ModelExtraction => 0.6,
            Self::DerivedObservation => 0.5,
        }
    }

    /// Direct evidence: first-hand, not model-inferred.
    #[must_use]
    pub const fn is_direct(self) -> bool {
        matches!(
            self,
            Self::DirectUserStatement | Self::ToolResult | Self::PlatformEvent | Self::SystemState
        )
    }
}

/// Serializable reliability profile of one source.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ObservationSourceReliability {
    source: ObservationSource,
    weight: f32,
}

impl ObservationSourceReliability {
    pub fn new(source: ObservationSource) -> Result<Self, WorldValidationError> {
        let reliability = Self {
            source,
            weight: source.weight(),
        };
        reliability.validate()?;
        Ok(reliability)
    }

    pub fn validate(&self) -> Result<(), WorldValidationError> {
        validate_unit(self.weight, "source reliability weight")?;
        if (self.weight - self.source.weight()).abs() > f32::EPSILON {
            return Err(WorldValidationError::InvalidState {
                reason: "source reliability weight does not match its source",
            });
        }
        Ok(())
    }

    #[must_use]
    pub const fn source(&self) -> ObservationSource {
        self.source
    }

    #[must_use]
    pub const fn weight(&self) -> f32 {
        self.weight
    }
}

/// Bounded, validated payload carried by an observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationPayload {
    content: String,
    facet: Option<String>,
}

impl ObservationPayload {
    pub fn new(
        content: impl Into<String>,
        facet: Option<impl Into<String>>,
    ) -> Result<Self, WorldValidationError> {
        let content = validate_text(content, "observation payload")?;
        let facet = match facet {
            Some(facet) => Some(validate_text(facet, "observation facet")?),
            None => None,
        };
        Ok(Self { content, facet })
    }

    pub fn validate(&self) -> Result<(), WorldValidationError> {
        validate_text(self.content.clone(), "observation payload")?;
        if let Some(facet) = &self.facet {
            validate_text(facet.clone(), "observation facet")?;
        }
        Ok(())
    }

    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[must_use]
    pub fn facet(&self) -> Option<&str> {
        self.facet.as_deref()
    }
}

/// What the world model proposes to record. Validated by Rust into an
/// [`Observation`]; the model never writes raw state (v4 §87).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationDraft {
    scope: WorldScope,
    kind: ObservationKind,
    source: ObservationSource,
    payload: ObservationPayload,
    confidence: f32,
    ttl_seconds: Option<u64>,
}

impl ObservationDraft {
    pub fn new(
        scope: WorldScope,
        kind: ObservationKind,
        source: ObservationSource,
        payload: ObservationPayload,
        confidence: f32,
        ttl_seconds: Option<u64>,
    ) -> Result<Self, WorldValidationError> {
        let confidence = validate_unit(clamp_unit(confidence), "observation confidence")?;
        if let Some(ttl_seconds) = ttl_seconds
            && ttl_seconds > MAX_OBSERVATION_TTL_SECONDS
        {
            return Err(WorldValidationError::InvalidState {
                reason: "observation TTL is above the hard cap",
            });
        }
        Ok(Self {
            scope,
            kind,
            source,
            payload,
            confidence,
            ttl_seconds,
        })
    }

    pub fn validate(&self) -> Result<(), WorldValidationError> {
        validate_unit(self.confidence, "observation confidence")?;
        self.payload.validate()?;
        Ok(())
    }

    #[must_use]
    pub const fn scope(&self) -> WorldScope {
        self.scope
    }

    #[must_use]
    pub const fn kind(&self) -> ObservationKind {
        self.kind
    }

    #[must_use]
    pub const fn source(&self) -> ObservationSource {
        self.source
    }

    #[must_use]
    pub fn payload(&self) -> &ObservationPayload {
        &self.payload
    }

    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    #[must_use]
    pub const fn ttl_seconds(&self) -> Option<u64> {
        self.ttl_seconds
    }

    /// Build a validated observation at `observed_at`, linked to the source
    /// world event. `expires_at` = now + ttl (checked for overflow).
    pub fn build(
        &self,
        id: super::ObservationId,
        source_event_id: EventId,
        observed_at: DateTime<Utc>,
    ) -> Result<Observation, WorldValidationError> {
        Observation::new(
            id,
            source_event_id,
            self.scope,
            self.kind,
            self.source,
            self.payload.clone(),
            self.confidence,
            observed_at,
            self.expires_at(observed_at)?,
        )
    }

    fn expires_at(
        &self,
        observed_at: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>, WorldValidationError> {
        match self.ttl_seconds {
            Some(seconds) => observed_at
                .checked_add_signed(chrono::Duration::seconds(seconds as i64))
                .map(Some)
                .ok_or(WorldValidationError::InvalidTimestamp {
                    reason: "observation TTL overflows",
                }),
            None => Ok(None),
        }
    }
}

/// A single structured observation (v4 §11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observation {
    id: super::ObservationId,
    source_event_id: EventId,
    scope: WorldScope,
    kind: ObservationKind,
    source: ObservationSource,
    payload: ObservationPayload,
    confidence: f32,
    /// 同一指纹的这条主张被确认过几次（首次为 0）。
    ///
    /// 它是"反复看见"这份证据的条数：一条被确认十次的观察与只见过一次的不是
    /// 同一份证据，而在此之前这件事在库里没有任何痕迹——重复只会覆盖旧行。
    #[serde(default)]
    reaffirmation_count: u32,
    observed_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    version: u64,
}

impl Observation {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: super::ObservationId,
        source_event_id: EventId,
        scope: WorldScope,
        kind: ObservationKind,
        source: ObservationSource,
        payload: ObservationPayload,
        confidence: f32,
        observed_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<Self, WorldValidationError> {
        let observation = Self {
            id,
            source_event_id,
            scope,
            kind,
            source,
            payload,
            confidence: clamp_unit(confidence),
            reaffirmation_count: 0,
            observed_at,
            expires_at,
            version: 1,
        };
        observation.validate()?;
        Ok(observation)
    }

    /// 适配器用：把存过的一条观察原样恢复（含累计确认次数与版本号）。
    ///
    /// 与 [`Self::new`] 只差"这条已经存在了多久"——累计确认次数是证据的一部分，
    /// 从库里读回来时丢掉它，等于每次重启都把一条被确认过十次的观察退回一次。
    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        id: super::ObservationId,
        source_event_id: EventId,
        scope: WorldScope,
        kind: ObservationKind,
        source: ObservationSource,
        payload: ObservationPayload,
        confidence: f32,
        reaffirmation_count: u32,
        observed_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
        version: u64,
    ) -> Result<Self, WorldValidationError> {
        let observation = Self {
            id,
            source_event_id,
            scope,
            kind,
            source,
            payload,
            confidence: clamp_unit(confidence),
            reaffirmation_count,
            observed_at,
            expires_at,
            version: version.max(1),
        };
        observation.validate()?;
        Ok(observation)
    }

    pub fn validate(&self) -> Result<(), WorldValidationError> {
        validate_unit(self.confidence, "observation confidence")?;
        self.payload.validate()?;
        if self.version == 0 {
            return Err(WorldValidationError::ZeroVersion);
        }
        if self.reaffirmation_count > MAX_OBSERVATION_REAFFIRMATIONS {
            return Err(WorldValidationError::InvalidState {
                reason: "observation reaffirmation count is above the cap",
            });
        }
        if let Some(expires_at) = self.expires_at
            && expires_at < self.observed_at
        {
            return Err(WorldValidationError::InvalidTimestamp {
                reason: "observation expires before it was observed",
            });
        }
        Ok(())
    }

    #[must_use]
    pub const fn id(&self) -> super::ObservationId {
        self.id
    }

    #[must_use]
    pub const fn source_event_id(&self) -> EventId {
        self.source_event_id
    }

    #[must_use]
    pub const fn scope(&self) -> WorldScope {
        self.scope
    }

    #[must_use]
    pub const fn kind(&self) -> ObservationKind {
        self.kind
    }

    #[must_use]
    pub const fn source(&self) -> ObservationSource {
        self.source
    }

    #[must_use]
    pub fn payload(&self) -> &ObservationPayload {
        &self.payload
    }

    /// Stored confidence, already clamped to [0, 1].
    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    /// Confidence the system is allowed to act on, capped by source weight
    /// (ModelExtraction cannot reach 1.0 no matter what the model claims).
    #[must_use]
    pub fn effective_confidence(&self) -> f32 {
        self.confidence.min(self.source.weight())
    }

    #[must_use]
    pub const fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }

    /// 同一指纹的这条主张被确认过几次（首次为 0）。
    #[must_use]
    pub const fn reaffirmation_count(&self) -> u32 {
        self.reaffirmation_count
    }

    #[must_use]
    pub const fn expires_at(&self) -> Option<DateTime<Utc>> {
        self.expires_at
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Canonical dedupe fingerprint: same scope+kind+facet+content is the
    /// same observation even with a different id.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        observation_fingerprint(
            self.scope,
            self.kind,
            self.payload.facet(),
            self.payload.content(),
        )
    }

    /// Replace this observation with a newer one of the same fingerprint,
    /// keeping the stable id and bumping the version.
    ///
    /// **它不是"用新的一条覆盖旧的一条"**，那是 last-write-wins：一条低质量的
    /// 重复（模型重述一遍、宿主又报了一次同样的状态）会把用户当面说的那条从
    /// 0.95 打到 0.6，而证据本身并没有变。这里做的是**确认**：
    ///
    /// 1. **置信度只升不降。** 同一件事又出现一次，按
    ///    [`crate::EvidenceSource::RepeatedEvidence`] 走一次共用的修订规则
    ///    （[`crate::ConfidenceRevision::revise`]）：可靠度取这一次的
    ///    [`Self::effective_confidence`]，条数是累计确认次数，long-term
    ///    看法因此抗单条证据。低质量的重复只能推动很小的一步，**永远不能把
    ///    已经拿到的高质量证据降级**。
    /// 2. **来源留强的那一个。** 读的时候置信度会被来源权重封顶
    ///    （[`Self::effective_confidence`]），把强来源换成弱来源等于凭空降级。
    /// 3. **新鲜度只延长不缩短**：`observed_at` 取这一次，`expires_at` 取两者里
    ///    更晚的那个（`None` = 不过期，是最晚）。"她又看到了一次"不该让一条
    ///    原本还有效的观察提前过期。
    ///
    /// 内容不同的观察**不走这里**：指纹不同就是另一条，两条各自保留——冲突的
    /// 证据必须同时在场，而不是谁后到谁说了算。
    pub fn reaffirm(
        &mut self,
        newer: Observation,
        tuning: crate::ConfidenceTuning,
    ) -> Result<(), WorldValidationError> {
        newer.validate()?;
        if self.fingerprint() != newer.fingerprint() {
            return Err(WorldValidationError::InvalidState {
                reason: "reaffirming observation fingerprint differs",
            });
        }
        if newer.source.weight() > self.source.weight() {
            self.source = newer.source;
        }
        let evidence = crate::ConfidenceEvidence::new(
            crate::EvidenceSource::RepeatedEvidence,
            newer.effective_confidence(),
            self.reaffirmation_count.saturating_add(1),
            // 同一条主张原样又出现，分量就是它自己有多可靠——这里没有"这件事
            // 有多重"的第二把尺子可用，也不该凭空造一个。
            newer.effective_confidence().max(f32::EPSILON),
            true,
            newer.observed_at,
        )
        .map_err(|_| WorldValidationError::InvalidState {
            reason: "reaffirmation evidence is invalid",
        })?;
        let revision = crate::ConfidenceRevision::revise(
            self.effective_confidence(),
            &evidence,
            self.reaffirmation_count,
            tuning,
        );
        self.confidence = revision.revised();
        self.reaffirmation_count = self
            .reaffirmation_count
            .saturating_add(1)
            .min(MAX_OBSERVATION_REAFFIRMATIONS);
        self.source_event_id = newer.source_event_id;
        self.observed_at = newer.observed_at;
        self.expires_at = later_expiry(self.expires_at, newer.expires_at);
        self.version = self.version.saturating_add(1);
        self.validate()
    }

    #[must_use]
    pub fn freshness_at(&self, now: DateTime<Utc>) -> super::Freshness {
        super::temporal::freshness_at(self.observed_at, self.expires_at, now)
    }

    #[must_use]
    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        matches!(self.freshness_at(now), super::Freshness::Expired)
    }
}

/// 一条观察进快照时的样子（有界、可读、带争议读数）。
///
/// 观察在此之前**没有任何读者**：记下来、刷新、落库、过期，但模型与她的状态页都
/// 看不到它。它是"她看到了什么"的唯一结构化载体，缺了这一跳，"观察 → 证据"这条
/// 链在决策回路里是断的。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationSnapshot {
    id: super::ObservationId,
    scope: WorldScope,
    kind: ObservationKind,
    source: ObservationSource,
    content: String,
    confidence: f32,
    effective_confidence: f32,
    /// 同一作用域里支持这条主张的分量。
    support: f32,
    /// 反对它的分量。
    against: f32,
    observed_at: DateTime<Utc>,
    freshness: super::Freshness,
}

impl ObservationSnapshot {
    pub(super) fn from_observation(
        observation: &Observation,
        support: ObservationSupport,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            id: observation.id(),
            scope: observation.scope(),
            kind: observation.kind(),
            source: observation.source(),
            content: observation.payload().content().to_owned(),
            confidence: observation.confidence(),
            effective_confidence: observation.effective_confidence(),
            support: support.support(),
            against: support.against(),
            observed_at: observation.observed_at(),
            freshness: observation.freshness_at(now),
        }
    }

    pub fn validate(&self) -> Result<(), WorldValidationError> {
        super::common::validate_unit(self.confidence, "snapshot observation confidence")?;
        super::common::validate_unit(
            self.effective_confidence,
            "snapshot observation effective confidence",
        )?;
        super::common::validate_unit(self.support, "snapshot observation support")?;
        super::common::validate_unit(self.against, "snapshot observation against")?;
        super::common::validate_text(self.content.clone(), "snapshot observation content")?;
        Ok(())
    }

    #[must_use]
    pub const fn id(&self) -> super::ObservationId {
        self.id
    }

    #[must_use]
    pub const fn scope(&self) -> WorldScope {
        self.scope
    }

    #[must_use]
    pub const fn kind(&self) -> ObservationKind {
        self.kind
    }

    #[must_use]
    pub const fn source(&self) -> ObservationSource {
        self.source
    }

    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    #[must_use]
    pub const fn effective_confidence(&self) -> f32 {
        self.effective_confidence
    }

    #[must_use]
    pub const fn support(&self) -> f32 {
        self.support
    }

    #[must_use]
    pub const fn against(&self) -> f32 {
        self.against
    }

    /// 这件事有相反的说法吗（读的人凭它决定要不要把话说满）。
    #[must_use]
    pub fn is_contested(&self) -> bool {
        self.against > 0.0
    }

    #[must_use]
    pub const fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }

    #[must_use]
    pub const fn freshness(&self) -> super::Freshness {
        self.freshness
    }
}

/// **一条命题两侧的分量**：支持它的观察有多重、反对它的观察有多重。
///
/// 每条观察自己已经带够了信息（来源权重 × 置信度，见
/// [`Observation::effective_confidence`]），这里只回答"同一件事的正反两种说法各
/// 积了多少证据"。累加用**饱和**而不是求和：`1 - Π(1 - q)`——三条各 0.3 的观察
/// 合起来约 0.66，再多也到不了 1。证据再多也不该让一个判断变得不可动摇。
///
/// 只有**明确对立**的说法才算反对（`mind::explicitly_opposes` 的立场词表：
/// 可靠/不可靠、有价值/没价值这种），"另一件不相干的事"既不加支持也不加反对。
/// 这一条很重要：世界模型里同时躺着几十条互不相干的观察，把它们都算成"互相冲突"
/// 等于没有信息。
///
/// **词表之外的语义冲突不在这里猜。** 一条"服务器恢复了"与一条"服务器没恢复"在
/// 词表里不算明确对立——那种判断需要语义理解，交给读这两条的人（模型）自己看；
/// 这个函数只回答"有没有**说得出口的**相反说法"。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ObservationSupport {
    support: f32,
    against: f32,
}

impl ObservationSupport {
    #[must_use]
    pub fn new(support: f32, against: f32) -> Self {
        Self {
            support: clamp_unit(support),
            against: clamp_unit(against),
        }
    }

    /// 支持这一侧的分量。
    #[must_use]
    pub const fn support(self) -> f32 {
        self.support
    }

    /// 反对这一侧的分量。
    #[must_use]
    pub const fn against(self) -> f32 {
        self.against
    }

    /// 净值（`-1..=1`）：她手上有相反的证据时是负的。
    #[must_use]
    pub fn net(self) -> f32 {
        (self.support - self.against).clamp(-1.0, 1.0)
    }

    /// **这件事有相反的说法吗。**
    ///
    /// 读的人（模型或她的状态页）凭这一个判断就知道"要不要把话说满"：有争议时
    /// 该说"我看到的是……"而不是断言。
    #[must_use]
    pub fn is_contested(self) -> bool {
        self.against > 0.0
    }
}

/// 把一批观察按其与 `proposition` 的关系折成 [`ObservationSupport`]。
///
/// `observations` 应当是**同一作用域**里的那些（调用方按 scope 过滤），
/// `proposition` 是被读的那条主张的正文。
#[must_use]
pub fn observation_support(observations: &[Observation], proposition: &str) -> ObservationSupport {
    let mut support = 1.0_f32;
    let mut against = 1.0_f32;
    let mut supported = false;
    let mut opposed = false;
    for observation in observations {
        let content = observation.payload().content();
        let weight = observation.effective_confidence().clamp(0.0, 1.0);
        if weight <= 0.0 {
            continue;
        }
        if content.trim() == proposition.trim() {
            support *= 1.0 - weight;
            supported = true;
        } else if crate::mind::explicitly_opposes(proposition, content) {
            against *= 1.0 - weight;
            opposed = true;
        }
    }
    ObservationSupport::new(
        if supported { 1.0 - support } else { 0.0 },
        if opposed { 1.0 - against } else { 0.0 },
    )
}

/// 两个过期时刻里更晚的那个，`None`（不过期）视为最晚。
fn later_expiry(
    existing: Option<DateTime<Utc>>,
    newer: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    match (existing, newer) {
        (None, _) | (_, None) => None,
        (Some(existing), Some(newer)) => Some(existing.max(newer)),
    }
}

/// Stable fingerprint of a prospective observation (payload-level dedupe).
#[must_use]
pub fn observation_fingerprint(
    scope: WorldScope,
    kind: ObservationKind,
    facet: Option<&str>,
    content: &str,
) -> String {
    match facet {
        Some(facet) => format!("{scope:?}|{kind:?}|{facet}|{content}"),
        None => format!("{scope:?}|{kind:?}|{content}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EventId;
    use chrono::Duration;

    fn sample_draft(confidence: f32, ttl: Option<u64>) -> ObservationDraft {
        let payload = ObservationPayload::new("面试过了", None::<&str>).expect("payload");
        ObservationDraft::new(
            WorldScope::Global,
            ObservationKind::MessageReceived,
            ObservationSource::DirectUserStatement,
            payload,
            confidence,
            ttl,
        )
        .expect("draft")
    }

    #[test]
    fn source_reliability_caps_effective_confidence() {
        assert_eq!(ObservationSource::DirectUserStatement.weight(), 0.95);
        assert_eq!(ObservationSource::ModelExtraction.weight(), 0.6);
        assert!(ObservationSource::DirectUserStatement.is_direct());
        assert!(!ObservationSource::DerivedObservation.is_direct());
        let reliability =
            ObservationSourceReliability::new(ObservationSource::ToolResult).expect("valid");
        assert_eq!(reliability.weight(), 1.0);
        assert!(matches!(reliability.validate(), Ok(())));
    }

    #[test]
    fn confidence_is_clamped_on_observation() {
        let payload = ObservationPayload::new("x", None::<&str>).expect("payload");
        let observation = Observation::new(
            super::super::ObservationId::new(),
            EventId::new(),
            WorldScope::Global,
            ObservationKind::SystemState,
            ObservationSource::ModelExtraction,
            payload,
            1.7,
            Utc::now(),
            None,
        )
        .expect("observation with clamped confidence");
        assert_eq!(observation.confidence(), 1.0);
        // Model extraction can never reach full effectiveness.
        assert_eq!(observation.effective_confidence(), 0.6);
    }

    #[test]
    fn ttl_drives_freshness_and_expiry() {
        let now = Utc::now();
        let draft = sample_draft(0.8, Some(3600));
        let observation = draft
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("observation");
        assert_eq!(
            observation.freshness_at(now + Duration::minutes(1)),
            super::super::Freshness::Fresh
        );
        // 20% stale window → last 12 minutes of a 60-minute TTL.
        assert_eq!(
            observation.freshness_at(now + Duration::minutes(40)),
            super::super::Freshness::Fresh
        );
        assert_eq!(
            observation.freshness_at(now + Duration::minutes(52)),
            super::super::Freshness::Stale
        );
        assert_eq!(
            observation.freshness_at(now + Duration::minutes(61)),
            super::super::Freshness::Expired
        );
        // Future observation is unknown, never fresh.
        assert_eq!(
            observation.freshness_at(now - Duration::minutes(1)),
            super::super::Freshness::Unknown
        );
    }

    #[test]
    fn fingerprint_dedupes_and_reaffirming_keeps_id() {
        let now = Utc::now();
        let a = sample_draft(0.5, None)
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("a");
        let b = sample_draft(0.9, None)
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("b");
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_ne!(a.id(), b.id());
        let mut a = a;
        a.reaffirm(b.clone(), crate::ConfidenceTuning::default())
            .expect("reaffirm");
        let id = a.id();
        assert_eq!(a.id(), id, "确认不换 id：它是同一条主张");
        assert_eq!(a.version(), 2);
        assert_eq!(a.reaffirmation_count(), 1);
        assert!(
            a.effective_confidence() > 0.5,
            "又一次确认该把证据抬起来：{}",
            a.effective_confidence()
        );
    }

    /// **低质量的重复不能摧毁高质量的历史证据。**
    ///
    /// 这是 `replace_with` 那条 last-write-wins 的直接回归判据：在那之前，一条
    /// 0.6 的模型重述会把用户当面说的 0.95 就地改成 0.6——证据本身没有任何变化，
    /// 变的只是"最后写进来的那条"。
    #[test]
    fn a_weak_repeat_never_downgrades_a_strong_observation() {
        let now = Utc::now();
        let strong = sample_draft(0.95, None)
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("strong");
        let mut observation = strong;
        let mut weak = sample_draft(0.2, None)
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("weak");
        weak.source = ObservationSource::ModelExtraction;
        let before = observation.effective_confidence();
        observation
            .reaffirm(weak, crate::ConfidenceTuning::default())
            .expect("reaffirm");
        assert!(
            observation.effective_confidence() >= before,
            "弱重复把证据降级了：{before} -> {}",
            observation.effective_confidence()
        );
        assert_eq!(
            observation.source(),
            ObservationSource::DirectUserStatement,
            "来源留强的那个：换成弱来源等于给置信度凭空加一个更低的顶"
        );
    }

    /// 重复**可靠**的观察会累积，但一次不到顶。
    #[test]
    fn repeated_reliable_observations_accumulate_without_saturating() {
        let now = Utc::now();
        let first = sample_draft(0.7, None)
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("first");
        let mut observation = first;
        let mut last = observation.effective_confidence();
        for round in 1..=3 {
            observation
                .reaffirm(
                    sample_draft(0.7, None)
                        .build(super::super::ObservationId::new(), EventId::new(), now)
                        .expect("repeat"),
                    crate::ConfidenceTuning::default(),
                )
                .expect("reaffirm");
            let now_confidence = observation.effective_confidence();
            assert!(
                now_confidence > last,
                "第 {round} 次确认没有抬高证据：{last} -> {now_confidence}"
            );
            assert!(now_confidence <= 1.0);
            last = now_confidence;
        }
        assert_eq!(observation.reaffirmation_count(), 3);
    }

    /// **新鲜度只延长不缩短**：又一次看到它，不该让它提前过期。
    #[test]
    fn reaffirmation_only_extends_freshness() {
        let now = Utc::now();
        let mut observation = sample_draft(0.6, Some(3_600))
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("observation");
        let original_expiry = observation.expires_at().expect("ttl");
        // 这一条没有 TTL（= 不过期），因此合并后也不该有过期时刻。
        observation
            .reaffirm(
                sample_draft(0.6, None)
                    .build(
                        super::super::ObservationId::new(),
                        EventId::new(),
                        now + Duration::minutes(5),
                    )
                    .expect("no-ttl"),
                crate::ConfidenceTuning::default(),
            )
            .expect("reaffirm");
        assert_eq!(observation.expires_at(), None);
        assert_eq!(
            observation.observed_at(),
            now + Duration::minutes(5),
            "时间戳跟最近一次看到走"
        );
        // 反过来：有 TTL 的重复只能把窗口往后推。
        let mut short = sample_draft(0.6, Some(60))
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("short");
        let mut long = sample_draft(0.6, Some(7_200))
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("long");
        short
            .reaffirm(long.clone(), crate::ConfidenceTuning::default())
            .expect("reaffirm");
        assert_eq!(short.expires_at(), long.expires_at());
        long.reaffirm(short, crate::ConfidenceTuning::default())
            .expect("reaffirm");
        assert!(
            long.expires_at().expect("ttl") >= original_expiry,
            "窗口不该被缩短"
        );
    }

    #[test]
    fn invalid_ttl_and_inverted_expiry_are_rejected() {
        let now = Utc::now();
        let payload = ObservationPayload::new("x", None::<&str>).expect("payload");
        assert!(
            ObservationDraft::new(
                WorldScope::Global,
                ObservationKind::SystemState,
                ObservationSource::SystemState,
                payload.clone(),
                0.5,
                Some(MAX_OBSERVATION_TTL_SECONDS + 1),
            )
            .is_err()
        );
        assert!(
            Observation::new(
                super::super::ObservationId::new(),
                EventId::new(),
                WorldScope::Global,
                ObservationKind::SystemState,
                ObservationSource::SystemState,
                payload,
                0.5,
                now,
                Some(now - Duration::seconds(1)),
            )
            .is_err()
        );
    }

    #[test]
    fn serde_roundtrip_stays_valid() {
        let now = Utc::now();
        let observation = sample_draft(0.8, Some(60))
            .build(super::super::ObservationId::new(), EventId::new(), now)
            .expect("observation");
        let encoded = serde_json::to_string(&observation).expect("json");
        let decoded: Observation = serde_json::from_str(&encoded).expect("decode");
        decoded.validate().expect("still valid");
        assert_eq!(decoded, observation);
    }
}
