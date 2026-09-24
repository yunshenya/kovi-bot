use crate::TraceContext;
use crate::mind::{
    AgendaItem, AgendaItemId, AgendaSource, AgendaStatus, AgendaSubject, Belief, BeliefId,
    BeliefNature, BeliefOperation, BeliefSource, BeliefUpdateProposal, Episode, EvidenceRef,
    Interest, InterestId, MindReasonTag, MindScope, MindServices, MindStoreError,
    MindValidationError, OpenQuestion, OpenQuestionId, OpenQuestionStatus, Preference,
    PreferenceId, PreferenceSource, ReflectionProposal,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceOperation {
    Upsert,
    Reinforce,
    Weaken,
}

/// **一条偏好的提案：方向由模型读，走多远由证据定。**
///
/// 在此之前，幅度是宿主里的三个常数（`valence ±0.1` / `intensity 0.05` /
/// `confidence 0.05`）加上一个上限——"她有多喜欢"这件事与"凭什么这么觉得"完全
/// 无关：一条她自己反复体验过的事，和模型顺口猜的一句，推动力一模一样。
///
/// 现在提案带的是**证据**（来源 + 可靠度 + 条数 + 方向）与**方向**，真的走多远由
/// [`Consolidation::prepare`] 按证据质量算（见 `preference_push_of`）。
///
/// **方向就是 `valence_delta` 的符号，不是操作名**：负读数就是"她不喜欢"，落在一条
/// 已经存在的正向偏好上时那一步是**往下走**；`Weaken` 是唯一例外，它明说减弱、强制为负
/// （见 `preference_direction`）。宿主按同一个符号把证据标成 `Supports` / `Contradicts`
/// （`plugins/model/src/yunxi/mind_runtime.rs`），两边说的因此是同一件事。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreferenceUpdateProposal {
    pub operation: PreferenceOperation,
    pub preference_id: Option<PreferenceId>,
    pub expected_version: Option<u64>,
    pub subject: String,
    /// 模型读到的方向与相对幅度（"他喜欢这个"为正）。真正落多少由证据质量缩放。
    pub valence_delta: f32,
    pub source: PreferenceSource,
    /// 凭什么这么觉得。**空的一律推不动任何东西**——与 belief 同一条规矩：
    /// 没有出处的提议不该改变她的偏好。
    #[serde(default)]
    pub evidence_refs: Vec<EvidenceRef>,
}

impl PreferenceUpdateProposal {
    pub fn validate(&self) -> Result<(), MindValidationError> {
        crate::mind::common::validate_mind_text(
            self.subject.clone(),
            "preference proposal subject",
        )?;
        crate::mind::common::validate_signed_unit(
            self.valence_delta,
            "preference proposal valence delta",
        )?;
        for reference in &self.evidence_refs {
            reference.validate()?;
        }
        if self.evidence_refs.len() > crate::mind::common::MAX_RELATED_IDS {
            return Err(MindValidationError::TooManyItems {
                field: "preference proposal evidence",
                length: self.evidence_refs.len(),
                maximum: crate::mind::common::MAX_RELATED_IDS,
            });
        }
        if self.expected_version == Some(0) {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.operation != PreferenceOperation::Upsert && self.preference_id.is_none() {
            return Err(MindValidationError::InvalidProposal {
                reason: "preference mutation requires an existing id",
            });
        }
        Ok(())
    }

    /// 带上它凭什么成立。
    #[must_use]
    pub fn with_evidence(mut self, evidence_refs: Vec<EvidenceRef>) -> Self {
        self.evidence_refs = evidence_refs;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterestOperation {
    Upsert,
    Activate,
    Decay,
}

/// **一条兴趣的提案：方向由证据定，走多远也由证据定。**
///
/// 与偏好同一条改动：`activation_delta: 0.2` / `affinity_delta: 0.03` 两个宿主常数
/// 没了——激活与长期好感各自能走多远，由证据质量乘上
/// [`ConsolidationConfig`] 里的满量程决定。支持与反对的证据各按各的方向推：
/// 同一件事反复在她面前**以负面**出现，兴趣会真的降下去。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterestUpdateProposal {
    pub operation: InterestOperation,
    pub interest_id: Option<InterestId>,
    pub expected_version: Option<u64>,
    pub topic: String,
    /// 这一次看到的内容对她有多新（`0..=1`）。它是"这次的内容新不新"的读数，
    /// 不是"这个兴趣整体有多新"——后者由 [`Interest::activate`] 朝它移动。
    pub novelty: f32,
    pub source: crate::mind::MindSource,
    /// 凭什么这么觉得。**空的一律推不动任何东西**（`Decay` 除外——那是时间做的，
    /// 不需要谁批准）。
    #[serde(default)]
    pub evidence_refs: Vec<EvidenceRef>,
}

impl InterestUpdateProposal {
    pub fn validate(&self) -> Result<(), MindValidationError> {
        crate::mind::common::validate_mind_text(self.topic.clone(), "interest proposal topic")?;
        crate::mind::common::validate_unit(self.novelty, "interest proposal novelty")?;
        for reference in &self.evidence_refs {
            reference.validate()?;
        }
        if self.evidence_refs.len() > crate::mind::common::MAX_RELATED_IDS {
            return Err(MindValidationError::TooManyItems {
                field: "interest proposal evidence",
                length: self.evidence_refs.len(),
                maximum: crate::mind::common::MAX_RELATED_IDS,
            });
        }
        if self.expected_version == Some(0) {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.operation != InterestOperation::Upsert && self.interest_id.is_none() {
            return Err(MindValidationError::InvalidProposal {
                reason: "interest mutation requires an existing id",
            });
        }
        Ok(())
    }

    /// 带上它凭什么成立。
    #[must_use]
    pub fn with_evidence(mut self, evidence_refs: Vec<EvidenceRef>) -> Self {
        self.evidence_refs = evidence_refs;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenQuestionOperation {
    Upsert,
    Resolve,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenQuestionUpdateProposal {
    pub operation: OpenQuestionOperation,
    pub question_id: Option<OpenQuestionId>,
    pub expected_version: Option<u64>,
    pub scope: MindScope,
    pub question: String,
    pub related_beliefs: Vec<BeliefId>,
    pub salience: f32,
}

impl OpenQuestionUpdateProposal {
    pub fn validate(&self) -> Result<(), MindValidationError> {
        crate::mind::common::validate_mind_text(self.question.clone(), "open-question proposal")?;
        crate::mind::common::validate_unit(self.salience, "open-question proposal salience")?;
        if self.related_beliefs.len() > crate::mind::common::MAX_RELATED_IDS {
            return Err(MindValidationError::TooManyItems {
                field: "open-question proposal related beliefs",
                length: self.related_beliefs.len(),
                maximum: crate::mind::common::MAX_RELATED_IDS,
            });
        }
        if self.expected_version == Some(0) {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.operation != OpenQuestionOperation::Upsert && self.question_id.is_none() {
            return Err(MindValidationError::InvalidProposal {
                reason: "open-question mutation requires an existing id",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgendaOperation {
    Activate,
    Defer,
    Resolve,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgendaUpdateProposal {
    pub operation: AgendaOperation,
    pub item_id: Option<AgendaItemId>,
    pub expected_version: Option<u64>,
    pub scope: MindScope,
    pub subject: AgendaSubject,
    pub salience: f32,
    pub activation: f32,
    pub stability: f32,
    pub source: AgendaSource,
    pub defer_until: Option<DateTime<Utc>>,
}

impl AgendaUpdateProposal {
    pub fn validate(&self) -> Result<(), MindValidationError> {
        crate::mind::common::validate_unit(self.salience, "agenda proposal salience")?;
        crate::mind::common::validate_unit(self.activation, "agenda proposal activation")?;
        crate::mind::common::validate_unit(self.stability, "agenda proposal stability")?;
        if self.expected_version == Some(0) {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.operation == AgendaOperation::Defer && self.defer_until.is_none() {
            return Err(MindValidationError::InvalidProposal {
                reason: "agenda defer proposal requires defer_until",
            });
        }
        if self.operation != AgendaOperation::Defer && self.defer_until.is_some() {
            return Err(MindValidationError::InvalidProposal {
                reason: "only agenda defer proposals may set defer_until",
            });
        }
        if matches!(
            self.operation,
            AgendaOperation::Resolve | AgendaOperation::Drop
        ) && self.item_id.is_none()
        {
            return Err(MindValidationError::InvalidProposal {
                reason: "terminal agenda proposal requires an existing id",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConsolidationConfig {
    pub max_belief_delta: f32,
    pub max_preference_delta: f32,
    /// 一次兴趣激活最多抬多少**激活度**。
    pub max_interest_activation_delta: f32,
    /// 一次兴趣激活最多抬多少**长期好感**（比激活度小一个量级：好感是慢变量）。
    pub max_interest_affinity_delta: f32,
    /// 兴趣的两档衰减半衰期。时间做的事，不需要谁的批准，但需要有个名字。
    pub interest: crate::mind::interest::InterestTuning,
    /// 证据质量的判据表（与 belief 共用同一张 [`crate::ConfidenceTuning`]）。
    pub confidence: crate::ConfidenceTuning,
    pub max_updates_per_reflection: usize,
}

/// 存储层校验计划时用的宽松界。
///
/// 分工：**策略**上限由 [`Consolidation::prepare`] 按 `ConsolidationConfig` 钳制，
/// 存储层只保证"形状与绝对量级不出格"。所以这里必须**不小于**任何合法策略配置——否则
/// 存储层会拒掉策略层刚刚允许的计划（那种失败会表现为"整批反思无故回滚"）。
/// 内存后端与 Postgres 后端共用这一个来源，免得两边各写一份、慢慢漂移。
#[must_use]
pub fn storage_validation_config() -> ConsolidationConfig {
    ConsolidationConfig {
        max_belief_delta: 1.0,
        max_preference_delta: 1.0,
        max_interest_activation_delta: 1.0,
        max_interest_affinity_delta: 1.0,
        interest: crate::mind::interest::InterestTuning::default(),
        confidence: crate::ConfidenceTuning::default(),
        max_updates_per_reflection: 128,
    }
}

impl Default for ConsolidationConfig {
    fn default() -> Self {
        Self {
            max_belief_delta: 0.2,
            max_preference_delta: 0.1,
            // 满量程：证据足够硬时激活度一次可以走 0.5、好感 0.05。真的走多远由
            // 证据质量缩放（见 `interest_push`），这两个数只是各自的**天花板**。
            max_interest_activation_delta: 0.5,
            max_interest_affinity_delta: 0.05,
            interest: crate::mind::interest::InterestTuning::default(),
            confidence: crate::ConfidenceTuning::default(),
            max_updates_per_reflection: 32,
        }
    }
}

impl ConsolidationConfig {
    pub fn validate(self) -> Result<(), MindValidationError> {
        crate::mind::common::validate_unit(self.max_belief_delta, "maximum belief delta")?;
        crate::mind::common::validate_unit(self.max_preference_delta, "maximum preference delta")?;
        crate::mind::common::validate_unit(
            self.max_interest_activation_delta,
            "maximum interest activation delta",
        )?;
        crate::mind::common::validate_unit(
            self.max_interest_affinity_delta,
            "maximum interest affinity delta",
        )?;
        self.interest.validate()?;
        // 判据表本身的问题如实报出来：它决定"证据能推动多远"，悄悄退回默认值
        // 等于让调用方以为自己的配置生效了。
        self.confidence
            .validate()
            .map_err(|error| MindValidationError::InvalidProposal {
                reason: match error {
                    crate::ConfidenceError::OutOfRange { .. } => {
                        "confidence tuning value is out of range"
                    }
                    crate::ConfidenceError::EvidenceOutOfRange { .. } => {
                        "confidence evidence value is out of range"
                    }
                    crate::ConfidenceError::NoObservations => {
                        "confidence evidence needs at least one observation"
                    }
                },
            })?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MindUpsert<T> {
    pub value: T,
    pub expected_version: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsolidationPlan {
    pub base_mind_version: u64,
    pub beliefs: Vec<MindUpsert<Belief>>,
    pub preferences: Vec<MindUpsert<Preference>>,
    pub interests: Vec<MindUpsert<Interest>>,
    pub open_questions: Vec<MindUpsert<OpenQuestion>>,
    pub agenda: Vec<MindUpsert<AgendaItem>>,
    pub episodes: Vec<Episode>,
    pub reason_tags: Vec<MindReasonTag>,
    pub created_at: DateTime<Utc>,
    pub trace: TraceContext,
}

impl ConsolidationPlan {
    pub fn validate(&self, config: ConsolidationConfig) -> Result<(), MindValidationError> {
        config.validate()?;
        let update_count = self.beliefs.len()
            + self.preferences.len()
            + self.interests.len()
            + self.open_questions.len()
            + self.agenda.len()
            + self.episodes.len();
        if update_count > config.max_updates_per_reflection {
            return Err(MindValidationError::TooManyItems {
                field: "consolidation updates",
                length: update_count,
                maximum: config.max_updates_per_reflection,
            });
        }
        for upsert in &self.beliefs {
            upsert.value.validate()?;
        }
        for upsert in &self.preferences {
            upsert.value.validate()?;
        }
        for upsert in &self.interests {
            upsert.value.validate()?;
        }
        for upsert in &self.open_questions {
            upsert.value.validate()?;
        }
        for upsert in &self.agenda {
            upsert.value.validate()?;
        }
        for episode in &self.episodes {
            episode.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsolidationResult {
    pub applied_updates: usize,
    pub new_mind_version: u64,
}

#[derive(Debug, Error)]
pub enum ConsolidationError {
    #[error(transparent)]
    Validation(#[from] MindValidationError),
    #[error(transparent)]
    Store(#[from] MindStoreError),
    #[error("reflection snapshot is stale: expected mind version {expected}, actual {actual}")]
    StaleSnapshot { expected: u64, actual: u64 },
    #[error("proposal scope does not match the stored record")]
    ScopeMismatch,
}

#[derive(Debug, Clone, Copy)]
pub struct Consolidation {
    config: ConsolidationConfig,
}

impl Consolidation {
    pub fn new(config: ConsolidationConfig) -> Result<Self, MindValidationError> {
        config.validate()?;
        Ok(Self { config })
    }

    #[must_use]
    pub const fn config(&self) -> ConsolidationConfig {
        self.config
    }

    pub async fn prepare(
        &self,
        services: &MindServices,
        proposal: &ReflectionProposal,
    ) -> Result<ConsolidationPlan, ConsolidationError> {
        proposal.validate()?;
        let current_version = services.consolidation.current_version().await?;
        if current_version != proposal.base_snapshot_version {
            return Err(ConsolidationError::StaleSnapshot {
                expected: proposal.base_snapshot_version,
                actual: current_version,
            });
        }

        let mut plan = ConsolidationPlan {
            base_mind_version: current_version,
            beliefs: Vec::new(),
            preferences: Vec::new(),
            interests: Vec::new(),
            open_questions: Vec::new(),
            agenda: Vec::new(),
            episodes: proposal.episodes.clone(),
            reason_tags: proposal.reason_tags.clone(),
            created_at: proposal.proposed_at,
            trace: proposal.trace,
        };

        for episode in &plan.episodes {
            ensure_scope(proposal.scope, episode.scope())?;
        }
        for update in &proposal.belief_updates {
            let existing = if let Some(id) = update.belief_id {
                services.beliefs.get(id).await?
            } else {
                services
                    .beliefs
                    .find_by_key(
                        update.scope,
                        &crate::mind::common::normalized_key(&update.proposition),
                    )
                    .await?
            };
            let upsert = self.prepare_belief(update, existing, proposal.proposed_at)?;
            ensure_scope(proposal.scope, upsert.value.scope())?;
            plan.beliefs.push(upsert);
        }
        for update in &proposal.preference_updates {
            let existing = if let Some(id) = update.preference_id {
                services.preferences.get(id).await?
            } else {
                services
                    .preferences
                    .find_by_key(&crate::mind::common::normalized_key(&update.subject))
                    .await?
            };
            plan.preferences.push(self.prepare_preference(
                update,
                existing,
                proposal.proposed_at,
            )?);
        }
        for update in &proposal.interest_updates {
            let existing = if let Some(id) = update.interest_id {
                services.interests.get(id).await?
            } else {
                services
                    .interests
                    .find_by_key(&crate::mind::common::normalized_key(&update.topic))
                    .await?
            };
            plan.interests
                .push(self.prepare_interest(update, existing, proposal.proposed_at)?);
        }
        for update in &proposal.open_question_updates {
            let existing = if let Some(id) = update.question_id {
                services.open_questions.get(id).await?
            } else {
                services
                    .open_questions
                    .find_open_by_key(
                        update.scope,
                        &crate::mind::common::normalized_key(&update.question),
                    )
                    .await?
            };
            if let Some(upsert) =
                self.prepare_open_question(update, existing, proposal.proposed_at)?
            {
                ensure_scope(proposal.scope, upsert.value.scope())?;
                plan.open_questions.push(upsert);
            }
        }
        for update in &proposal.agenda_updates {
            let existing = if let Some(id) = update.item_id {
                services.agenda.get(id).await?
            } else {
                services
                    .agenda
                    .find_active_by_key(update.scope, &update.subject.dedupe_key())
                    .await?
            };
            if let Some(upsert) = self.prepare_agenda(update, existing, proposal.proposed_at)? {
                ensure_scope(proposal.scope, upsert.value.scope())?;
                plan.agenda.push(upsert);
            }
        }

        plan.validate(self.config)?;
        Ok(plan)
    }

    pub async fn consolidate(
        &self,
        services: &MindServices,
        proposal: &ReflectionProposal,
    ) -> Result<ConsolidationResult, ConsolidationError> {
        let plan = self.prepare(services, proposal).await?;
        Ok(services.consolidation.apply(&plan).await?)
    }

    fn prepare_belief(
        &self,
        proposal: &BeliefUpdateProposal,
        existing: Option<Belief>,
        now: DateTime<Utc>,
    ) -> Result<MindUpsert<Belief>, ConsolidationError> {
        proposal.validate()?;
        let prior_evidence = existing
            .as_ref()
            .map_or(0, |belief| belief.evidence_refs_len());
        // **nature 以已存的那条为准，提案只在创建时说了算。**
        //
        // 若听提案的，模型在第二次被挑战时只要把一条事实重新说成"这只是我的立场"，
        // 就能让它走回"被反对就更稳固"那一支——那正好是这处缺口要堵的路。
        let nature = existing
            .as_ref()
            .map_or(proposal.nature, crate::Belief::nature);
        let (directed_delta, stability_delta) = stance_deltas(
            proposal,
            nature,
            self.config.max_belief_delta,
            prior_evidence,
            now,
        );
        match existing {
            Some(existing) => {
                check_expected(
                    "belief",
                    existing.id().to_string(),
                    proposal.expected_version,
                    existing.version(),
                )?;
                if existing.scope() != proposal.scope
                    || existing.proposition_key()
                        != crate::mind::common::normalized_key(&proposal.proposition)
                {
                    return Err(ConsolidationError::ScopeMismatch);
                }
                let expected = existing.version();
                // 批次时间可能早于这条记录上次更新的时间，按"不早于已存状态"取，
                // 否则整批反思会因为这一条而失败（Interest 那边早就这么做了）。
                let effective_at = now.max(existing.updated_at());
                // 更新时也要能设有效期：立场被合并掉、或她改了主意之后，旧的那条必须
                // 真正退休。原实现只在创建时写 valid_until，更新时直接忽略它，
                // 于是 belief 只增不减——"容量上限"就成了永久堵死的墙。
                //
                // 走 `apply_update` 而不是 `apply_delta` + `retired_at`：存储层的契约
                // 是"每次 upsert 恰好 expected + 1"，两步会自增两次版本，于是每一次
                // "改主意"都被 VersionConflict 打回、整批反思一起回滚（2026-09-15）。
                // P8 的那条裁决规则：被强证据反复挑战、且这次掉完已经站不住的看法，
                // 由 Core 记上有效期让它退休（模型显式给了有效期的，按模型的来）。
                let retiring = proposal.operation == BeliefOperation::Contradict
                    && overturns(
                        &existing,
                        evidence_discount(proposal, prior_evidence, now),
                        directed_delta,
                    );
                let valid_until = if retiring {
                    Some(effective_at)
                } else {
                    proposal.valid_until
                };
                let value = existing.apply_update(
                    directed_delta,
                    stability_delta,
                    &proposal.evidence_refs,
                    effective_at,
                    valid_until,
                )?;
                Ok(MindUpsert {
                    value,
                    expected_version: Some(expected),
                })
            }
            None => {
                if proposal.operation != BeliefOperation::Upsert {
                    return Err(MindStoreError::NotFound {
                        kind: "belief",
                        id: proposal
                            .belief_id
                            .map_or_else(|| "dedupe-key".to_owned(), |id| id.to_string()),
                    }
                    .into());
                }
                let value = Belief::new(
                    proposal.belief_id.unwrap_or_default(),
                    proposal.scope,
                    proposal.proposition.clone(),
                    (0.5 + directed_delta).clamp(0.0, 1.0),
                    (0.25 + stability_delta).clamp(0.0, 1.0),
                    proposal.source,
                    proposal.evidence_refs.clone(),
                    proposal.valid_until,
                    now,
                )?
                .with_nature(nature);
                Ok(MindUpsert {
                    value,
                    expected_version: None,
                })
            }
        }
    }

    fn prepare_preference(
        &self,
        proposal: &PreferenceUpdateProposal,
        existing: Option<Preference>,
        now: DateTime<Utc>,
    ) -> Result<MindUpsert<Preference>, ConsolidationError> {
        proposal.validate()?;
        // **方向由读数定，走多远由证据定。** 三个增量乘同一个 `push`：
        // 一条只值 0.03 的证据不会因为她"读到了"就把偏好推动满量程；而往哪边走
        // 由 `proposal.valence_delta` 的符号说了算（`Weaken` 除外，它明说是减弱），
        // 证据只负责距离——见 [`preference_direction`]。
        let direction = preference_direction(proposal);
        let push = preference_push_of(proposal, existing.as_ref(), now, direction);
        let scale = self.config.max_preference_delta;
        let valence_delta = direction * proposal.valence_delta.abs().min(scale) * push;
        let intensity_delta = direction * scale * push;
        let confidence_delta = scale * push;
        match existing {
            Some(existing) => {
                check_expected(
                    "preference",
                    existing.id().to_string(),
                    proposal.expected_version,
                    existing.version(),
                )?;
                if existing.subject_key() != crate::mind::common::normalized_key(&proposal.subject)
                {
                    return Err(ConsolidationError::ScopeMismatch);
                }
                let expected = existing.version();
                // 批次时间可能早于这条记录上次更新的时间，按"不早于已存状态"取，
                // 否则整批反思会因为这一条而失败（Interest 那边早就这么做了）。
                let effective_at = now.max(existing.updated_at());
                let value = existing.apply_delta(
                    valence_delta.clamp(-scale, scale),
                    intensity_delta.clamp(-scale, scale),
                    confidence_delta.clamp(-scale, scale),
                    effective_at,
                )?;
                Ok(MindUpsert {
                    value,
                    expected_version: Some(expected),
                })
            }
            None => {
                if proposal.operation != PreferenceOperation::Upsert {
                    return Err(MindStoreError::NotFound {
                        kind: "preference",
                        id: proposal
                            .preference_id
                            .map_or_else(|| "dedupe-key".to_owned(), |id| id.to_string()),
                    }
                    .into());
                }
                let value = Preference::new(
                    proposal.preference_id.unwrap_or_default(),
                    proposal.subject.clone(),
                    valence_delta.clamp(-scale, scale),
                    // 强度是**无符号**的读数："强烈地不喜欢"与"强烈地喜欢"都是强度高。
                    // 负读数算出来的 `intensity_delta` 是负的，这里的 `abs()` 是有意的
                    //（照原样传会撞上 `validate_unit` 的下界，整批反思一起回滚）；
                    // 方向已经在 `valence` 那一格上表达过了。
                    intensity_delta.abs().min(scale),
                    (PREFERENCE_PRIOR_CONFIDENCE + confidence_delta).clamp(0.0, 1.0),
                    PREFERENCE_PRIOR_STABILITY,
                    proposal.source,
                    now,
                )?;
                Ok(MindUpsert {
                    value,
                    expected_version: None,
                })
            }
        }
    }

    fn prepare_interest(
        &self,
        proposal: &InterestUpdateProposal,
        existing: Option<Interest>,
        now: DateTime<Utc>,
    ) -> Result<MindUpsert<Interest>, ConsolidationError> {
        proposal.validate()?;
        match existing {
            Some(existing) => {
                check_expected(
                    "interest",
                    existing.id().to_string(),
                    proposal.expected_version,
                    existing.version(),
                )?;
                if existing.topic_key() != crate::mind::common::normalized_key(&proposal.topic) {
                    return Err(ConsolidationError::ScopeMismatch);
                }
                let expected = existing.version();
                // 批次时间可能早于这条兴趣上次更新的时间，按"不早于已存状态"取，
                // 否则整批反思会因为这一条而失败。
                let effective_at = existing.operation_time(now);
                let value = match proposal.operation {
                    // **衰减是时间做的，不需要谁批准**：证据质量在这一支上不参与。
                    InterestOperation::Decay => {
                        existing.decay(effective_at, self.config.interest)?
                    }
                    InterestOperation::Upsert | InterestOperation::Activate => {
                        let (activation, affinity) =
                            self.interest_movement(proposal, Some(&existing), now);
                        existing.activate(
                            activation,
                            affinity,
                            proposal.novelty,
                            // novelty 朝这一次的读数走多远＝证据质量（取绝对值：
                            // 朝哪边走是激活度的事，novelty 只问"走多远"）。
                            // 一条没出处的提议不该把"这个兴趣有多新"重置成它说的数。
                            self.interest_push(proposal, Some(&existing), now).abs(),
                            effective_at,
                        )?
                    }
                };
                Ok(MindUpsert {
                    value,
                    expected_version: Some(expected),
                })
            }
            None => {
                if proposal.operation != InterestOperation::Upsert {
                    return Err(MindStoreError::NotFound {
                        kind: "interest",
                        id: proposal
                            .interest_id
                            .map_or_else(|| "dedupe-key".to_owned(), |id| id.to_string()),
                    }
                    .into());
                }
                let (activation, affinity) = self.interest_movement(proposal, None, now);
                let value = Interest::new(
                    proposal.interest_id.unwrap_or_default(),
                    proposal.topic.clone(),
                    activation.max(0.0),
                    affinity.max(0.0),
                    proposal.novelty,
                    proposal.source,
                    now,
                )?;
                Ok(MindUpsert {
                    value,
                    expected_version: None,
                })
            }
        }
    }

    /// 这一次激活往两边各推多少：**支持与反对各按各的方向算，取净值。**
    ///
    /// 同一件事反复在她面前以负面出现时，反对证据的净推力会让兴趣真的降下去
    /// ——在此之前它只会升（`activate` 的两个增量都是正的常数）。
    fn interest_movement(
        &self,
        proposal: &InterestUpdateProposal,
        existing: Option<&Interest>,
        now: DateTime<Utc>,
    ) -> (f32, f32) {
        let activation =
            self.interest_push(proposal, existing, now) * self.config.max_interest_activation_delta;
        let affinity =
            self.interest_push(proposal, existing, now) * self.config.max_interest_affinity_delta;
        (activation, affinity)
    }

    /// 这一次提案里的证据能推动多远（`-1..=1`，负数表示反对占优）。
    fn interest_push(
        &self,
        proposal: &InterestUpdateProposal,
        existing: Option<&Interest>,
        now: DateTime<Utc>,
    ) -> f32 {
        net_evidence_push(
            &proposal.evidence_refs,
            interest_evidence_source(proposal.source),
            interest_prior_inertia(existing),
            self.config.confidence,
            now,
        )
    }

    fn prepare_open_question(
        &self,
        proposal: &OpenQuestionUpdateProposal,
        existing: Option<OpenQuestion>,
        now: DateTime<Utc>,
    ) -> Result<Option<MindUpsert<OpenQuestion>>, ConsolidationError> {
        proposal.validate()?;
        match existing {
            Some(existing) => {
                check_expected(
                    "open_question",
                    existing.id().to_string(),
                    proposal.expected_version,
                    existing.version(),
                )?;
                if existing.scope() != proposal.scope
                    || existing.question_key()
                        != crate::mind::common::normalized_key(&proposal.question)
                {
                    return Err(ConsolidationError::ScopeMismatch);
                }
                let expected = existing.version();
                // 批次时间可能早于这条记录上次更新的时间，按"不早于已存状态"取，
                // 否则整批反思会因为这一条而失败（Interest 那边早就这么做了）。
                let effective_at = now.max(existing.updated_at());
                let value = match proposal.operation {
                    OpenQuestionOperation::Upsert => existing.refresh(
                        proposal.related_beliefs.clone(),
                        proposal.salience,
                        effective_at,
                    )?,
                    OpenQuestionOperation::Resolve => {
                        existing.transition(OpenQuestionStatus::Resolved, now)?
                    }
                    OpenQuestionOperation::Drop => {
                        existing.transition(OpenQuestionStatus::Dropped, now)?
                    }
                };
                if value.version() == expected {
                    return Ok(None);
                }
                Ok(Some(MindUpsert {
                    value,
                    expected_version: Some(expected),
                }))
            }
            None => {
                if proposal.operation != OpenQuestionOperation::Upsert {
                    return Err(MindStoreError::NotFound {
                        kind: "open_question",
                        id: proposal
                            .question_id
                            .map_or_else(|| "dedupe-key".to_owned(), |id| id.to_string()),
                    }
                    .into());
                }
                let value = OpenQuestion::new(
                    proposal.question_id.unwrap_or_default(),
                    proposal.scope,
                    proposal.question.clone(),
                    proposal.related_beliefs.clone(),
                    proposal.salience,
                    now,
                )?;
                Ok(Some(MindUpsert {
                    value,
                    expected_version: None,
                }))
            }
        }
    }

    /// 与 `prepare_open_question` 同规矩：`transition` 打到已经处于目标状态的议程
    /// 上时不会涨版本，这种"已经满足了"的提案要跳过，否则整批反思会被存储层的
    /// `expected + 1` 判据打回。
    fn prepare_agenda(
        &self,
        proposal: &AgendaUpdateProposal,
        existing: Option<AgendaItem>,
        now: DateTime<Utc>,
    ) -> Result<Option<MindUpsert<AgendaItem>>, ConsolidationError> {
        proposal.validate()?;
        match existing {
            Some(existing) => {
                check_expected(
                    "agenda",
                    existing.id().to_string(),
                    proposal.expected_version,
                    existing.version(),
                )?;
                if existing.scope() != proposal.scope
                    || existing.subject().dedupe_key() != proposal.subject.dedupe_key()
                {
                    return Err(ConsolidationError::ScopeMismatch);
                }
                let expected = existing.version();
                // 这个类型本来就有 `operation_time`，只是这里没用。
                let effective_at = existing.operation_time(now);
                let value = match proposal.operation {
                    AgendaOperation::Activate => {
                        existing.activate(proposal.activation, effective_at)?
                    }
                    AgendaOperation::Defer => existing.defer(
                        proposal
                            .defer_until
                            .ok_or(MindValidationError::InvalidProposal {
                                reason: "agenda defer proposal requires defer_until",
                            })?,
                        now,
                    )?,
                    AgendaOperation::Resolve => existing.transition(AgendaStatus::Resolved, now)?,
                    AgendaOperation::Drop => existing.transition(AgendaStatus::Dropped, now)?,
                };
                if value.version() == expected {
                    return Ok(None);
                }
                Ok(Some(MindUpsert {
                    value,
                    expected_version: Some(expected),
                }))
            }
            None => {
                if proposal.operation != AgendaOperation::Activate {
                    return Err(MindStoreError::NotFound {
                        kind: "agenda",
                        id: proposal
                            .item_id
                            .map_or_else(|| "dedupe-key".to_owned(), |id| id.to_string()),
                    }
                    .into());
                }
                let value = AgendaItem::new(
                    proposal.item_id.unwrap_or_default(),
                    proposal.scope,
                    proposal.subject.clone(),
                    proposal.salience,
                    proposal.activation,
                    proposal.stability,
                    proposal.source,
                    now,
                )?;
                Ok(Some(MindUpsert {
                    value,
                    expected_version: None,
                }))
            }
        }
    }
}

/// 新偏好落库时的起点置信度。
///
/// 与 belief 的 `0.5` 不同，这里给 **0.4**：偏好是"她喜欢什么"，比"事情是什么样"
/// 更需要她自己的经历来支撑——一条刚记下的偏好不该顶着中位数到处影响判断。
const PREFERENCE_PRIOR_CONFIDENCE: f32 = 0.4;
/// 新偏好的起点稳定性（0.25，与 belief 同档：都是"刚形成、还没被时间验过"）。
const PREFERENCE_PRIOR_STABILITY: f32 = 0.25;
/// 她已经有多确定，就在多大程度上抵抗新证据。
///
/// `1.0` 意味着一条完全确定的偏好推不动，`0.5` 是"确定时只走一半"。取 0.5：
/// 已经形成的偏好抗单条证据，但**永远不是搬不动**——她不是水泥。
const PREFERENCE_CONFIDENCE_INERTIA: f32 = 0.5;

/// **这一次读数把这条偏好推向哪一边**（`-1.0` 或 `1.0`）。
///
/// 方向来自**读数本身**，不来自操作名。原来的实现只看 `Weaken`，其余一律 `+1.0`，
/// 而全仓没有任何一处构造 `Weaken`（宿主只建 `Upsert`，见
/// `plugins/model/src/yunxi/mind_runtime.rs`）——于是方向恒为正，再乘上取过绝对值的
/// `valence_delta`，模型读到的"他不喜欢加班"（`valence_delta < 0`）会被写成一条
/// **正向**偏好，强度和置信度还一起往上走。那是符号被反转，不是排序误差。
///
/// 两条规矩：
/// 1. `Weaken` 是明说的"减弱"，**强制为负**——它给的 `valence_delta` 是幅度，不是方向；
/// 2. 其余按读数的符号，负读数就是"她不喜欢"——包括落在一条已经存在的正向偏好上，
///    那一步应当是**往下走**。
///
/// `valence_delta == 0.0` 算正向：那是一次没有方向的读数，`valence` 这一格本来就走
/// 不动（`0.0 * push`），方向只影响同批的强度与置信度，与改动前一致。
fn preference_direction(proposal: &PreferenceUpdateProposal) -> f32 {
    if proposal.operation == PreferenceOperation::Weaken || proposal.valence_delta < 0.0 {
        -1.0
    } else {
        1.0
    }
}

/// 这一次偏好提案能推动多远（`0..=1`）。
///
/// 四条规矩，与 belief 那边同源但不同形：
///
/// 1. **没有证据就是 0**：模型可以提议，但"她喜不喜欢"不因为一次没有出处的提议
///    而改变。
/// 2. **她自己改主意不需要批准**（[`PreferenceSource::DeliberateChange`]，与
///    `BeliefOperation::Retract` 同一条规矩）——那是她的决定，不是关于世界的证据。
/// 3. **证据要站在读数这一边**：这里算的是"读数这一边的证据净胜多少"，反对占优时
///    落回 0。原来这里对净值取绝对值，于是**反对它的证据反而成了推动力**——与方向
///    那处是同一个"把符号丢掉"的错误，只是深了一层（见 `net_evidence_push`：它的
///    正方向是"偏好成立"，所以要乘 `direction` 换算到读数这一边）。
/// 4. **已经形成的偏好抗单条证据**：起点置信度越高，这一步走得越短
///    （[`PREFERENCE_CONFIDENCE_INERTIA`]）。
fn preference_push_of(
    proposal: &PreferenceUpdateProposal,
    existing: Option<&Preference>,
    now: DateTime<Utc>,
    direction: f32,
) -> f32 {
    if proposal.source == PreferenceSource::DeliberateChange {
        return 1.0;
    }
    // `supports` 与 [`preference_direction`] 同源：问的是"这次读数站在哪一边"，而不是
    // "操作名听起来像不像支持"。它决定哪一侧的证据被数进来，也决定 `Reflection` 这类
    // 来源算"反复看见"还是"预测落空"。
    let supports = direction > 0.0;
    let prior = existing.map_or(0.0, |preference| {
        preference.confidence() * PREFERENCE_CONFIDENCE_INERTIA
    });
    let net = net_evidence_push(
        &proposal.evidence_refs,
        preference_evidence_source(proposal.source, supports),
        prior,
        crate::ConfidenceTuning::default(),
        now,
    );
    (net * direction).max(0.0)
}

/// 偏好这一行的来源 → 这次修订算哪一类证据。
///
/// 与 belief 那张表同一条口径：被人告诉的按"用户明说"算，她自己经历过的按
/// "观察"算，反思是二次加工、要攒到两条以上才算"反复看见"。`Seed` 是身份地基，
/// 与"她本来就是这样"同级。
#[must_use]
pub(crate) fn preference_evidence_source(
    source: PreferenceSource,
    supports: bool,
) -> crate::EvidenceSource {
    match source {
        PreferenceSource::Seed | PreferenceSource::DeliberateChange => {
            crate::EvidenceSource::ExplicitUserInfo
        }
        PreferenceSource::Experience => crate::EvidenceSource::Observation,
        PreferenceSource::Reflection => {
            if supports {
                crate::EvidenceSource::RepeatedEvidence
            } else {
                crate::EvidenceSource::PredictionError
            }
        }
    }
}

/// 兴趣这一行的来源 → 这次修订算哪一类证据（口径同 [`preference_evidence_source`]）。
#[must_use]
pub(crate) fn interest_evidence_source(source: crate::mind::MindSource) -> crate::EvidenceSource {
    match source {
        crate::mind::MindSource::Seed
        | crate::mind::MindSource::Admin
        | crate::mind::MindSource::Conversation => crate::EvidenceSource::ExplicitUserInfo,
        crate::mind::MindSource::ToolResult => crate::EvidenceSource::Observation,
        crate::mind::MindSource::Experience | crate::mind::MindSource::Reflection => {
            crate::EvidenceSource::RepeatedEvidence
        }
        crate::mind::MindSource::Inference => crate::EvidenceSource::Observation,
    }
}

/// 这一条兴趣已经有多确定（`0..=1`）：激活度与长期好感各占一半。
fn interest_prior_inertia(existing: Option<&Interest>) -> f32 {
    existing.map_or(0.0, |interest| {
        ((interest.activation() + interest.long_term_affinity()) / 2.0).clamp(0.0, 1.0)
    })
}

/// **证据的净推力**：支持的那一份减去反对的那一份（`-1..=1`）。
///
/// 两条方向各自按 [`crate::confidence::step_push`] 算质量（来源权威 × 可靠度 ×
/// 条数 × 样本阻尼），再相减——"有人喜欢"与"有人讨厌"同时出现时，净效果是两者的
/// 差，而不是后到的那条说了算。`prior_inertia` 是"她已经有多确定"。
fn net_evidence_push(
    evidence_refs: &[EvidenceRef],
    source: crate::EvidenceSource,
    prior_inertia: f32,
    tuning: crate::ConfidenceTuning,
    now: DateTime<Utc>,
) -> f32 {
    let push_for = |supports: bool| {
        crate::mind::belief::evidence_of(evidence_refs, source, supports, now)
            .map_or(0.0, |evidence| {
                crate::confidence::step_push(&evidence, 0, tuning)
            })
    };
    let net = push_for(true) - push_for(false);
    (net * (1.0 - prior_inertia.clamp(0.0, 1.0))).clamp(-1.0, 1.0)
}

fn ensure_scope(expected: MindScope, actual: MindScope) -> Result<(), ConsolidationError> {
    if expected == actual {
        Ok(())
    } else {
        Err(ConsolidationError::ScopeMismatch)
    }
}

/// 挑战强到什么程度才算"够格推翻"（`0..=1`，与 `evidence_push_of` 同尺度）。
const OVERTURN_EVIDENCE_FLOOR: f32 = 0.6;

/// 掉完之后还剩多少置信度才算"已经站不住了"（`0..=1`）。
const OVERTURN_CONFIDENCE_FLOOR: f32 = 0.2;

/// 至少已经被挑战过一次（这一次算第二次）才允许推翻。
const OVERTURN_MIN_CONTRADICTIONS: u32 = 1;

/// 这条看法是不是**该退休了**（P8 新增的裁决规则，刻意收得很窄）。
///
/// 补的是既有机制的一个缺口：`Contradict` 每次只让置信度掉
/// [`CHALLENGE_CONFIDENCE_DAMPING`]（25%）并抬高稳定性，于是"被反对到只剩一丝置信度"
/// 的看法会一直活着——它不再是她的看法，却还占着一条 belief、还在进提示词。这条规则给它
/// 一个了结：记上有效期（"到这儿为止"），让它退出她的活看法。
///
/// 三道闸门缺一不可，理由分别是：
/// - **证据够强**（`discount ≥ 0.6`）：否则那只是"有人这么说"，不是"她是错的"；
/// - **已被挑战过**（`contradiction_count ≥ 1`，这一次算第二次）：一次反对只该动摇她；
/// - **这次掉完只剩 ≤ 0.2**：置信度还高说明她仍然站得住，退休就是替她改主意。
///
/// 既有语义一个都没改：`Contradict` 仍然是"轻微动摇但更稳固"，只是当它反复落在同一条
/// 已经站不住的看法上时，那条看法会被了结——**被挑战 ≠ 被说服**仍然成立，被说服的是
/// "这条已经不该再算她的看法"。
pub(crate) fn overturns(existing: &Belief, discount: f32, directed_delta: f32) -> bool {
    existing.contradiction_count() >= OVERTURN_MIN_CONTRADICTIONS
        && discount >= OVERTURN_EVIDENCE_FLOOR
        && (existing.confidence() + directed_delta).max(0.0) <= OVERTURN_CONFIDENCE_FLOOR
}

/// 被挑战时置信度只掉这么多（相对提案给出的幅度）。
///
/// 立场被反对一次就大幅动摇的话，它会随"最近谁跟她聊得多"漂移——那是迎合，不是立场。
/// 原来的实现让 [`BeliefOperation::Contradict`] 按满幅下调，`confidence` 从 0.5 起步时
/// 被反对三次就归零。
///
/// **只对评价性立场成立**：它衡量的是"有人不同意"值多少，而"有人不同意"对一条
/// 事实性判断不构成任何东西——见 [`BeliefNature::Fact`] 那一支。
const CHALLENGE_CONFIDENCE_DAMPING: f32 = 0.25;

/// 被挑战过还坚持，这个看法才更"是她的"：稳定性上升。
///
/// **同样只对评价性立场成立**。对事实性判断，"被反对之后更难推翻"正是要修的那处
/// 反逻辑：稳定性进 `belief_score`（召回排序里占 0.15），于是越被反驳的事实越容易被
/// 想起来——那不是坚持，那是把"我说过"当成"我对"。
const CHALLENGE_STABILITY_GAIN: f32 = 0.05;

/// 把提案折算成真正写进 belief 的两个增量。
///
/// 关键区别是**被挑战 ≠ 被说服**：`Contradict` 只表示"有人不同意 / 出现了相反说法"，
/// 正确的反应是轻微动摇但更稳固；只有 `Retract`（她自己改了主意，或明确被论据说服）
/// 才按满幅下调。改主意本身是人格的一部分，不该被当成需要纠正的错误。
pub(crate) fn stance_deltas(
    proposal: &BeliefUpdateProposal,
    nature: BeliefNature,
    max_delta: f32,
    prior_evidence: usize,
    now: DateTime<Utc>,
) -> (f32, f32) {
    let stability = proposal.stability_delta;
    // **幅度由模型提，尺度由证据定。** 在此之前模型说"改 0.2"就改 0.2——一条
    // 可靠度 0.2 的猜测与三条互相印证的直述推动力完全一样，`reliability` 存了却
    // 从没人读。现在这一步按证据质量（来源 × 可靠度 × 条数）再被"这件事已经有
    // 多少证据"压一道，走得动的比例就是 `push`。
    //
    // 唯一的例外是 `Retract`：**改主意是她自己的决定，不是关于世界的证据**，
    // 不需要谁批准，所以不打这个折。
    let discount = evidence_discount(proposal, prior_evidence, now);
    let (confidence, stability) = match (nature, proposal.operation) {
        // **事实被反对 = 证据不支持它，那就按证据走。**
        //
        // 既不打"只是有人不同意"那一折（那是评价性立场的口径），也不涨稳定性：一条
        // 事实被推翻之后变得**更难推翻**，正是这处缺口原来的样子。掉多少仍由证据强度
        // （`discount`）决定，不是按满幅——"有人这么说"依然不等于"她是错的"。
        //
        // 稳定性取 `min(0.0)` 而不是原样透传：提案里的 `stability_delta` 是
        // `stance_update` 写死的 `0.02`（一条通用默认值），照传就等于"被反对一次、
        // 稳固一点"，只是幅度小些。事实这一支只允许它**降**，不允许它涨。
        (BeliefNature::Fact, BeliefOperation::Contradict) => (
            -(proposal.confidence_delta.abs().max(0.01) * discount),
            stability.min(0.0),
        ),
        // 评价性立场维持原样：轻微动摇 + 更稳固。
        (_, BeliefOperation::Contradict) => (
            -(proposal.confidence_delta.abs().max(0.01) * CHALLENGE_CONFIDENCE_DAMPING * discount),
            stability.max(CHALLENGE_STABILITY_GAIN),
        ),
        (_, BeliefOperation::Reinforce) => (proposal.confidence_delta.abs() * discount, stability),
        (_, BeliefOperation::Retract) => (-proposal.confidence_delta.abs().max(0.01), stability),
        (_, BeliefOperation::Upsert) => (proposal.confidence_delta * discount, stability),
    };
    (
        confidence.clamp(-max_delta, max_delta),
        stability.clamp(-max_delta, max_delta),
    )
}

/// 这次提案里的证据能把这几个数推动多远（`0..=1`）。
///
/// 唯一的例外是 `Retract`：**改主意是她自己的决定，不是关于世界的证据**，不需要谁批准。
fn evidence_discount(
    proposal: &BeliefUpdateProposal,
    prior_evidence: usize,
    now: DateTime<Utc>,
) -> f32 {
    match proposal.operation {
        BeliefOperation::Retract => 1.0,
        BeliefOperation::Reinforce | BeliefOperation::Contradict | BeliefOperation::Upsert => {
            evidence_push_of(proposal, prior_evidence, now)
        }
    }
}

/// 这次提案里的证据能推动多远（`0..=1`）。
///
/// **没有方向对得上的证据就是 0**：模型可以提议，但"她有多信"这件事不会因为
/// 一次没有出处的提议而改变——这正是"置信度必须有来源"在 belief 上的落地。
/// `Neutral` 的证据两边都算，它本来就没站边。
fn evidence_push_of(
    proposal: &BeliefUpdateProposal,
    prior_evidence: usize,
    now: DateTime<Utc>,
) -> f32 {
    // 方向由"这次提案要把这个数推向哪一边"决定，而不是只看操作名：
    // `Upsert` 带负数增量时它就是在反驳，证据也得是反驳的那些。
    let supports = match proposal.operation {
        BeliefOperation::Reinforce => true,
        BeliefOperation::Contradict => false,
        BeliefOperation::Upsert | BeliefOperation::Retract => proposal.confidence_delta >= 0.0,
    };
    let Some(evidence) = crate::mind::belief::evidence_of(
        &proposal.evidence_refs,
        crate::mind::belief::evidence_source_of(proposal.source, supports),
        supports,
        now,
    ) else {
        return 0.0;
    };
    crate::confidence::step_push(
        &evidence,
        prior_evidence.try_into().unwrap_or(u32::MAX),
        crate::ConfidenceTuning::default(),
    )
}

fn check_expected(
    kind: &'static str,
    id: String,
    expected: Option<u64>,
    actual: u64,
) -> Result<(), MindStoreError> {
    if let Some(expected) = expected
        && expected != actual
    {
        return Err(MindStoreError::VersionConflict {
            kind,
            id,
            expected,
            actual,
        });
    }
    Ok(())
}

#[allow(dead_code)]
fn _sources_are_intentionally_distinct(_: BeliefSource, _: PreferenceSource) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mind::{EvidenceKind, EvidencePolarity, InMemoryMindStore, MindServices};
    use chrono::TimeZone as _;
    use std::sync::Arc;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 17, 12, 0, 0)
            .single()
            .expect("fixed test timestamp")
    }

    fn services() -> MindServices {
        MindServices::from_store(Arc::new(InMemoryMindStore::new()))
    }

    fn evidence(polarity: EvidencePolarity, reliability: f32) -> EvidenceRef {
        EvidenceRef::new(
            EvidenceKind::Event(crate::EventId::new()),
            polarity,
            reliability,
            now(),
        )
        .expect("valid evidence")
    }

    /// 一个只带这一条偏好更新、作用域为全局的反思提案。
    async fn proposal_with(
        services: &MindServices,
        update: PreferenceUpdateProposal,
    ) -> ReflectionProposal {
        ReflectionProposal {
            base_snapshot_version: services
                .consolidation
                .current_version()
                .await
                .expect("mind version"),
            scope: MindScope::Global,
            episodes: Vec::new(),
            belief_updates: Vec::new(),
            preference_updates: vec![update],
            interest_updates: Vec::new(),
            open_question_updates: Vec::new(),
            agenda_updates: Vec::new(),
            reason_tags: Vec::new(),
            proposed_at: now(),
            trace: TraceContext::root(crate::EventId::new()),
        }
    }

    async fn prepare(
        services: &MindServices,
        update: PreferenceUpdateProposal,
    ) -> ConsolidationPlan {
        let proposal = proposal_with(services, update).await;
        Consolidation::new(ConsolidationConfig::default())
            .expect("consolidation")
            .prepare(services, &proposal)
            .await
            .expect("bounded plan")
    }

    /// **负读数必须落成一条负偏好。**
    ///
    /// 这是宿主真实走过的路：`valence_delta_milli` 允许 `-100..=100` 的非零负数，
    /// `mind_runtime` 按它的符号把证据标成 `Contradicts`——"他不喜欢加班"就是它。
    /// 在此之前这条读数会被写成 `valence > 0`：方向只看 `Weaken`，而全仓没有任何一处
    /// 构造它，于是方向恒为 `+1.0`，再乘上取过绝对值的读数——**符号被反转**。
    #[tokio::test]
    async fn a_negative_reading_creates_a_negative_preference() {
        let services = services();
        let plan = prepare(
            &services,
            PreferenceUpdateProposal {
                operation: PreferenceOperation::Upsert,
                preference_id: None,
                expected_version: None,
                subject: "加班".to_owned(),
                valence_delta: -0.1,
                source: PreferenceSource::Experience,
                evidence_refs: vec![evidence(EvidencePolarity::Contradicts, 0.9)],
            },
        )
        .await;
        let preference = &plan.preferences[0].value;
        assert!(
            preference.valence() < 0.0,
            "负读数该落成负偏好，实际是 {}",
            preference.valence()
        );
        // 强度是无符号的："强烈地不喜欢"也是强度高——负号只落在 `valence` 上。
        assert!(
            preference.intensity() > 0.0,
            "有证据的负读数仍然要有强度：{}",
            preference.intensity()
        );
    }

    /// **负读数落在一条已经存在的正向偏好上，必须把它往下推。**
    ///
    /// 与创建那一条是两回事：这里的错法不是"符号反了"，而是"该降的降不下去"——
    /// 方向恒为正时，同一条"他不喜欢加班"的证据会把一条已经存在的偏好继续往上抬。
    #[tokio::test]
    async fn a_negative_reading_moves_an_existing_positive_preference_down() {
        let services = services();
        let existing = Preference::new(
            PreferenceId::new(),
            "加班",
            0.6,
            0.5,
            PREFERENCE_PRIOR_CONFIDENCE,
            PREFERENCE_PRIOR_STABILITY,
            PreferenceSource::Experience,
            now(),
        )
        .expect("valid preference");
        services
            .preferences
            .put(&existing, None)
            .await
            .expect("preference put");
        let plan = prepare(
            &services,
            PreferenceUpdateProposal {
                operation: PreferenceOperation::Upsert,
                preference_id: Some(existing.id()),
                expected_version: Some(existing.version()),
                subject: "加班".to_owned(),
                valence_delta: -0.1,
                source: PreferenceSource::Experience,
                evidence_refs: vec![evidence(EvidencePolarity::Contradicts, 0.9)],
            },
        )
        .await;
        let updated = &plan.preferences[0].value;
        assert!(
            updated.valence() < existing.valence(),
            "负读数该把它往下推：{} -> {}",
            existing.valence(),
            updated.valence()
        );
        // 强度也一起降：方向错的时候它跟 `valence` 一起往上走，那正是这条用例盯的形状。
        //（一次读数只走得动这一步——`-0.1` 的读数乘证据质量推不过零点，这是对的。）
        assert!(
            updated.intensity() < existing.intensity(),
            "负读数该把它往下推：强度 {} -> {}",
            existing.intensity(),
            updated.intensity()
        );
    }

    /// **反对这次读数的证据推不动它，更不能反过来当成推动力。**
    ///
    /// `net_evidence_push` 的正方向是"偏好成立"，所以这里要乘上方向换算到读数这一边
    /// 再取正那半。原来对净值取绝对值，等于让反对这次读数的证据按同一份力量把它推向
    /// 它反对的方向——与方向那处是同一个"把符号丢掉"的错误，只是深了一层。
    #[tokio::test]
    async fn evidence_against_the_reading_does_not_move_the_preference() {
        let services = services();
        let plan = prepare(
            &services,
            PreferenceUpdateProposal {
                operation: PreferenceOperation::Upsert,
                preference_id: None,
                expected_version: None,
                subject: "加班".to_owned(),
                valence_delta: 0.1,
                source: PreferenceSource::Experience,
                evidence_refs: vec![evidence(EvidencePolarity::Contradicts, 0.9)],
            },
        )
        .await;
        let preference = &plan.preferences[0].value;
        assert_eq!(
            preference.valence(),
            0.0,
            "正读数配反证据时，净推力落在读数这一边是负的，距离就该是 0"
        );
        assert_eq!(preference.intensity(), 0.0, "走不动就没有强度");
    }
}
