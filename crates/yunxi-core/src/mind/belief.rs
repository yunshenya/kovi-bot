use super::common::{
    MAX_EVIDENCE_REFS, MindScope, MindSource, MindValidationError, SCHEMA_VERSION, looks_sensitive,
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
    /// 根据不是某一次观察，而是**人设本身**：她本来就是这样。
    ///
    /// 只有 [`seeded_beliefs`] 用它。有了它，`reliability_of(BeliefSource::Seed)`
    /// 才第一次真的被读到——在那之前，那条 1.0 和 `Conversation`/`ToolResult`/
    /// `Experience` 一样，是"表里有、生产路径不读"的一格。
    ///
    /// 无载荷（序列化成 `{"type":"seed"}`）：种子证据没有可指向的记录，
    /// 硬凑一个 `Event`/`Memory` id 会让"凭什么"这句谎话。
    Seed,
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

/// 一条看法在认识论上是什么，以及**为什么这里只有两类**。
///
/// 在此之前 `Contradict` 对所有看法一视同仁：轻动摇 + 提高稳定性。那条策略对
/// 评价性立场成立，对事实性判断则是反的——事实被推翻该服从证据，而不是变得更难
/// 推翻。这个维度就是那处缺口的补丁。
///
/// **刻意不放第三类"身份"**：身份已经有两个各自称职的出口——[`crate::SelfIdentity`]
/// （证据改不动它，根本没有修改方法）与 `SelfBelief`（按四要素证据修订）；
/// 偏好也已经有自己的 `Preference` 与自己的证据驱动更新。在这里再造一类"身份
/// 看法"，就是同一个模块文档里明令禁止的"第二套同义结构"。
///
/// 缺省是 [`BeliefNature::Stance`]：模型没有明说的、以及所有旧行都走这一支。
/// 于是**加这个维度本身不改变任何既有行为**，它只让"事实"这一个新选项可用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeliefNature {
    /// 评价性立场：**她怎么想**（"我觉得显式状态机更可靠"）。
    ///
    /// 被反对只说明"有人不同意"，不代表世界变了，所以保持惯性是对的。
    #[default]
    Stance,
    /// 事实性判断：**可以被证据判真伪**（"这个库用 GPL 授权"）。
    ///
    /// 被证据推翻就该跟着证据走，而不是变得更硬——"我早就说过"不是可靠性。
    Fact,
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
    /// 这条看法是评价性立场还是事实性判断。
    ///
    /// 同样走整条 `Belief` 的 JSONB 载荷，旧行没有这一项，按 [`BeliefNature::Stance`]
    /// 读——那正是加这个维度之前所有看法唯一的策略。
    #[serde(default)]
    nature: BeliefNature,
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
            nature: BeliefNature::default(),
        };
        belief.validate()?;
        Ok(belief)
    }

    /// 只用于创建：把这条看法标成事实性判断。缺省（不调用它）是评价性立场。
    ///
    /// 做成构造期的 builder 而不是可写字段，是因为**改主意要换一条新看法，
    /// 而不是把已有的那条改口**：`prepare_belief` 只认已存的那条 nature，
    /// 于是模型无法在第二次被挑战时把一条事实说成立场，用它自己绕开证据。
    #[must_use]
    pub fn with_nature(mut self, nature: BeliefNature) -> Self {
        self.nature = nature;
        self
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

    /// 这条看法是评价性立场还是事实性判断（决定 `Contradict` 走哪条策略）。
    #[must_use]
    pub const fn nature(&self) -> BeliefNature {
        self.nature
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

/// 种子看法的置信度：笃定，但不是不可讨论。
///
/// 参照 `SelfModel::seed_yunxi` 的种子面（trait strength 0.68~0.88、stability 0.9）：
/// 落在"比学来的更笃定、但仍留得下证据推动的余地"那一档。
const SEED_BELIEF_CONFIDENCE: f32 = 0.8;
const SEED_BELIEF_STABILITY: f32 = 0.7;

/// **人设种下的基础看法**：她本来就持有的判断，不是从经历里学来的。
///
/// 这是 [`BeliefSource::Seed`] 的唯一生产者。在此之前那个变体有文档、有可靠度条目，
/// 却没有任何生产代码写过它——"身份地基"只是名字，没有一条看法落过地。
///
/// 四条口径，改之前先读：
///
/// 1. **内容必须来自既有人设，不许凭空发明。** 每条的根据写在各自那一行，指向
///    `bot.conf.toml` 的 `persona` 或 `SelfModel::seed_yunxi` 的种子面。改文案时
///    把根据一起改，否则这里就成了第二个"她是谁"的权威。
/// 2. **文案里不得出现「你 / 他 / 她 / 用户 / qq」。** `global_state_text_rejection`
///    的 `GLOBAL_STATE_UNSAFE_MARKERS` 会挡这些词。种子若含它们，就会成为模型
///    永远造不出来、因而 `challenge` 的 target 也对不上的看法。
/// 3. **是立场不是事实**（[`BeliefNature::Stance`]）。"诚实比迎合更重要"不能被证据
///    判真伪，所以被反对时它该保持惯性；标成 `Fact` 会让它一被反对就按证据掉。
/// 4. **每条挂一条 [`EvidenceKind::Seed`] 证据**，可靠度取
///    [`reliability_of(BeliefSource::Seed)`]。它让"她凭什么这么想"可追溯，同时让
///    `prior_evidence = 1`——基础看法因此不会被**一条**新观察推动。
///
/// 返回的顺序就是人设里这些根据的顺序，不含随机性；`BeliefId` 每次新建，幂等由
/// 调用方按命题键负责（见 `PostgresMindStore::ensure_seed_beliefs`）。
#[must_use]
pub fn seeded_beliefs(now: DateTime<Utc>) -> Vec<Belief> {
    [
        // persona：不讽刺、不挖苦、不阴阳怪气、不抬杠、不冷嘲热讽；
        // ValueProfile::default() 里 honesty = 0.9，五项中最高。
        "诚实比迎合更重要。",
        // persona：看到有人困扰或失落时会先理解和陪伴，再轻声鼓励。
        "难过的时候，先理解比先给建议重要。",
        // persona：不拿别人的短处、在意的事或失败开玩笑。
        "不拿短处和在意的事开玩笑。",
        // persona：即使害怕或不自信，也会认真把想说的话说出来。
        "害怕的时候也该把想说的话说出来。",
        // ValueProfile::default() honesty = 0.9；
        // SelfModel::seed_yunxi 的"我可能犯错，需要在新证据下修正判断"。
        "拿不准就说不准，不装懂。",
    ]
    .into_iter()
    .map(|proposition| {
        let evidence = EvidenceRef::new(
            EvidenceKind::Seed,
            EvidencePolarity::Supports,
            reliability_of(BeliefSource::Seed),
            now,
        )
        .expect("the seed evidence reliability is bounded");
        Belief::new(
            BeliefId::new(),
            MindScope::Global,
            proposition,
            SEED_BELIEF_CONFIDENCE,
            SEED_BELIEF_STABILITY,
            BeliefSource::Seed,
            vec![evidence],
            None,
            now,
        )
        .expect("the built-in seed beliefs are valid")
    })
    .collect()
}

/// **[`reliability_of`] 的档位顺序**：按它反查一条证据落在哪一档。
///
/// 固定顺序而不是临时排序：统计要能跨次对比，档位的排列不能随数据漂。
pub const BELIEF_SOURCE_TIERS: [BeliefSource; 6] = [
    BeliefSource::Seed,
    BeliefSource::Conversation,
    BeliefSource::ToolResult,
    BeliefSource::Experience,
    BeliefSource::Reflection,
    BeliefSource::Inference,
];

/// 她的立场里，证据**指向什么**、**有多硬**。
///
/// 这是"模型到底用没用 `basis`"的可对账口径，从**已存的立场**算出来，不引入计数器：
/// 计数只活在进程里，重启就归零，也没法回答"现在这些立场凭的是什么"。
///
/// 口径是**有效**的而非意图的：模型可能填了 `basis` 却被丢掉（编号越界/为 0），
/// 那种情况会退回经历，在这里就表现为"没指向记忆"。意图与效果不一致时，要效果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BeliefEvidenceSummary {
    /// 参与统计的立场条数。
    pub beliefs: usize,
    /// 一条证据都没有的立场数（她们就是"她这么说"，追溯不回去）。
    pub without_evidence: usize,
    /// 证据引用总数（一条立场可能有多条）。
    pub evidence: usize,
    /// 按指向分类。
    pub events: usize,
    pub messages: usize,
    pub memories: usize,
    pub episodes: usize,
    pub seeds: usize,
    /// 证据里**有**记忆引用的立场数（一条立场引用几条记忆都只算一次）。
    pub beliefs_citing_memories: usize,
    /// 按档位分类，索引同 [`BELIEF_SOURCE_TIERS`]。
    pub by_tier: [usize; 6],
    /// 可靠度对不上任何档位的证据（别处写进来的自定义值）。
    pub custom_tier: usize,
}

impl BeliefEvidenceSummary {
    /// 有证据的立场数。
    #[must_use]
    pub const fn with_evidence(&self) -> usize {
        self.beliefs.saturating_sub(self.without_evidence)
    }

    /// **有效命中率**：有证据的立场里，有多少条的证据指向**记忆**。
    ///
    /// 这是 `basis` 是否真的被用上的答案（有效口径，见类型文档）。没有任何一条立场
    /// 带证据时返回 `None`——那时"命中率"没有分母，报 0 会被读成"模型完全没用"。
    #[must_use]
    pub fn memory_cited_ratio(&self) -> Option<f32> {
        let with_evidence = self.with_evidence();
        if with_evidence == 0 {
            return None;
        }
        // 按**立场**数，而不是按证据条数：一条立场引用三条记忆不该被算成三次命中。
        Some(self.beliefs_citing_memories as f32 / with_evidence as f32)
    }

    /// 档位分布，只列出非零项，供人读渲染。
    #[must_use]
    pub fn tier_rows(&self) -> Vec<(BeliefSource, usize)> {
        BELIEF_SOURCE_TIERS
            .into_iter()
            .zip(self.by_tier)
            .filter(|(_, count)| *count > 0)
            .collect()
    }
}

/// 统计一批立场的证据来源。见 [`BeliefEvidenceSummary`]。
#[must_use]
pub fn summarize_belief_evidence(beliefs: &[Belief]) -> BeliefEvidenceSummary {
    let mut summary = BeliefEvidenceSummary {
        beliefs: beliefs.len(),
        ..BeliefEvidenceSummary::default()
    };
    for belief in beliefs {
        if belief.evidence_refs().is_empty() {
            summary.without_evidence += 1;
            continue;
        }
        let mut cited_a_memory = false;
        for reference in belief.evidence_refs() {
            summary.evidence += 1;
            match reference.kind() {
                EvidenceKind::Event(_) => summary.events += 1,
                EvidenceKind::Message(_) => summary.messages += 1,
                EvidenceKind::Memory(_) => {
                    summary.memories += 1;
                    cited_a_memory = true;
                }
                EvidenceKind::Episode(_) => summary.episodes += 1,
                EvidenceKind::Seed => summary.seeds += 1,
            }
            // 反查档位：可靠度是那个函数的唯一输出，所以对上号就是那一档。
            match BELIEF_SOURCE_TIERS
                .iter()
                .position(|source| reliability_of(*source) == reference.reliability())
            {
                Some(index) => summary.by_tier[index] += 1,
                None => summary.custom_tier += 1,
            }
        }
        if cited_a_memory {
            summary.beliefs_citing_memories += 1;
        }
    }
    summary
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
///
/// # 哪些条目真的有生产者（2026-09 核对，改表前先看这一段）
///
/// 这张表曾经有四个条目在生产路径上从没被读过——"值写好了、没人用"。现在逐个有主：
///
/// | 来源 | 生产路径 |
/// |---|---|
/// | `Seed` | `seeded_beliefs()`：启动时补齐的人设基础看法 |
/// | `Conversation` | `observe_event` 的 `MessageReceived` → `ReflectionEvent.evidence_source`；会话回写成的记忆被引用时 |
/// | `Experience` | **情节升格成的记忆**（`promoted_memory`，来源 `MindSource::Experience`）被反思引用为证据时 |
/// | `Reflection` | `observe_event` 的 `MessageCollisionDetected`；来源未知的记忆（历史行） |
/// | `Inference` | `[[INTERACTION_CUES]]` 的 mind 候选提案 |
/// | `ToolResult` | **还没有**（见下） |
///
/// `ToolResult` 不是漏了，是没有诚实的落点：工具结果归 world model，全仓库不存在
/// "工具结果 → belief 证据"这条路，今天也没有任何写入点会把记忆标成
/// `MindSource::ToolResult`。要接只能凭空造一条设计上不存在的通路。
///
/// 记忆这一路的档次口径在 [`evidence_tier_of_memory_source`]（含"来源未知"必须落到
/// 最保守那一档的理由）。
/// 一条**记忆**的来源 → 它被引用为证据时算哪一档。
///
/// 记忆与看法是两套类型（`memory::Memory` 带的是 `MindSource`），所以中间要有一处
/// 明确的口径，而不是在两个调用点各写一份 match。
///
/// `None`（未知：历史行、手工改过的行）落到 [`BeliefSource::Reflection`]——那张表里
/// 最保守的"她自己的加工"档（0.55）。**绝不许落到 `Conversation`**：那会把一条来源
/// 不明的记忆当成"用户明说"（0.9），等于把元数据的缺失变成证据强度。
///
/// `Admin` 与"用户明说"同档：口径同 `consolidation::interest_evidence_source`
/// （Admin 与 Seed / Conversation 都算 `ExplicitUserInfo`）。
#[must_use]
pub const fn evidence_tier_of_memory_source(source: Option<MindSource>) -> BeliefSource {
    match source {
        None => BeliefSource::Reflection,
        Some(MindSource::Seed) => BeliefSource::Seed,
        Some(MindSource::Experience) => BeliefSource::Experience,
        Some(MindSource::Conversation) => BeliefSource::Conversation,
        Some(MindSource::ToolResult) => BeliefSource::ToolResult,
        Some(MindSource::Reflection) => BeliefSource::Reflection,
        Some(MindSource::Inference) => BeliefSource::Inference,
        Some(MindSource::Admin) => BeliefSource::Conversation,
    }
}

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
    /// 这条提案说的是评价性立场还是事实性判断。
    ///
    /// 只对**创建**（`Upsert`）有意义：更新已有看法时以已存的那条为准，
    /// 见 `Consolidation::prepare_belief`。缺省 `Stance`，与加这个维度之前一致。
    #[serde(default)]
    pub nature: BeliefNature,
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
