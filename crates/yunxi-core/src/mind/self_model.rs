//! SelfModel：**关于"我自己"的长期与动态认知**。
//!
//! 它回答的是"**我是什么样的人**"，而不是"我此刻在想什么"。分成两半，两半的变化
//! 速度差一个数量级：
//!
//! | | 是什么 | 谁会改它 |
//! |---|---|---|
//! | [`SelfIdentity`] | 她是谁（名字、存在形式、几条固定标记） | **没有人**。证据改不动它；三个装配路径都只 `clone` |
//! | `SelfBelief` | 她**到现在为止**觉得自己是什么样，带 value + confidence + evidence + updated_at | 新证据。按四要素修订，不覆盖 |
//!
//! # 它**不是** Thought
//!
//! 这两个类型最容易被混成一件东西，界线写在下面（也是 [`crate::thought`] 那一侧的
//! 镜像）：
//!
//! | | SelfModel（这里） | [`crate::Thought`] |
//! |---|---|---|
//! | 回答 | **我是什么样的人** | **我此刻在想什么** |
//! | 时间尺度 | 长期（身份不变，信念慢慢修） | 暂时（有显著度、有寿命，会死） |
//! | 怎么产生 | 由经验**巩固**而来（[`crate::mind::Consolidation`]） | 由已有状态**折**出来（纯函数，不经模型） |
//! | 活多久 | 跟着她的整个存在 | 几分钟到几小时（[`crate::Thought::is_alive_at`]） |
//! | 通向哪里 | 人格分量 → 表达判定 | 念头 → 工作记忆 → 注意 →（可能）表达 |
//!
//! 一条红线：**不要**再造第二套 `thought` / `self_belief` / `reflection` 同义结构。
//! 要表达"她当前的自我感觉"，用 Thought；要表达"她认为自己是怎样的人"，改
//! `SelfBelief`。两者互相**不能替代**，也都不是模型的自由文本。
//!
//! # 它怎么出去
//!
//! `SelfBelief` 故意**不经 `mind` 门面导出**：对外只有
//! [`crate::mind::SelfModelSnapshot`]，信念在里面以 `(陈述, 值, 置信度)` 的元组形式
//! 出去。也就是说"她对自己的看法"这件事，外面看得到**读数**、看不到**类型**。

use super::common::{
    MAX_MIND_TEXT_BYTES, MAX_MIND_TEXT_CHARS, MindSource, MindValidationError, SCHEMA_VERSION,
    validate_label, validate_mind_text, validate_unit,
};
use crate::GoalId;
use crate::confidence::{
    ConfidenceEvidence, ConfidenceRevision, ConfidenceTrail, ConfidenceTuning, EvidenceSource,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const MAX_SELF_TRAITS: usize = 8;
pub const MAX_SELF_LIMITATIONS: usize = 16;
pub const MAX_SELF_LONG_TERM_GOALS: usize = 16;
/// 她最多同时持有多少条关于自己的看法。
pub const MAX_SELF_BELIEFS: usize = 16;
/// 一条自我看法最多挂多少条证据。
pub const MAX_SELF_BELIEF_EVIDENCE: usize = 16;

/// **动态自我认知的五个面向。**
///
/// 与 [`SelfIdentity`] 的分工是这个阶段的核心：identity 是"她是谁"（稳定、由人格
/// 与配置决定、证据改动不了它）；自我看法是"她到现在为止觉得自己是什么样"
/// （由经历形成、带把握、会被新证据修正）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfBeliefDimension {
    /// 她能不能做成一类事："我不擅长解释复杂概念"。
    Capability,
    /// 她偏好什么："我更喜欢夜里说话"。
    Preference,
    /// 她的行事倾向："我一急就容易抢话"。
    Tendency,
    /// 关于自己在别人眼里是什么样："他们觉得我话不多"。
    SocialBelief,
    /// 关于她自己的一般看法："我是个较真的人"。
    SelfBelief,
}

impl SelfBeliefDimension {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Capability => "capability",
            Self::Preference => "preference",
            Self::Tendency => "tendency",
            Self::SocialBelief => "social_belief",
            Self::SelfBelief => "self_belief",
        }
    }
}

/// **一条自我看法的来源**——题面点名的五类，封闭清单。
///
/// 每一类都折到 [`crate::confidence::EvidenceSource`]（共用的证据词汇与权重表），
/// 所以"这条看法有多硬"不需要在这里再写第二份权重：**一份权重，一个 owner**。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfBeliefSource {
    /// 她自己的经历（做过、试过、失败过）。
    Experience,
    /// 预测与现实对不上：她原本以为自己会怎样。
    PredictionError,
    /// 被召回的记忆。
    Memory,
    /// 别人的反馈：夸她、纠正她、嫌弃她。
    SocialFeedback,
    /// 目标的结果：做成了 / 没做成。
    GoalOutcome,
}

impl SelfBeliefSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Experience => "experience",
            Self::PredictionError => "prediction_error",
            Self::Memory => "memory",
            Self::SocialFeedback => "social_feedback",
            Self::GoalOutcome => "goal_outcome",
        }
    }

    /// 折到共用的证据来源。
    ///
    /// 口径：**别人当面说的，按"明说"算**（最硬的一档）；她自己的经历与记忆是
    /// "观察"（记忆是反复看见，比一次观察重）；预测落空按落空算；目标的结果是
    /// 现实对她那次判断的确认。
    #[must_use]
    pub const fn evidence_source(self) -> EvidenceSource {
        match self {
            Self::SocialFeedback => EvidenceSource::ExplicitUserInfo,
            Self::Memory => EvidenceSource::RepeatedEvidence,
            Self::PredictionError => EvidenceSource::PredictionError,
            Self::GoalOutcome => EvidenceSource::PredictionSuccess,
            Self::Experience => EvidenceSource::Observation,
        }
    }
}

/// 一条落在这条自我看法上的证据。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SelfBeliefEvidence {
    source: SelfBeliefSource,
    reliability: f32,
    magnitude: f32,
    supports: bool,
    observed_at: DateTime<Utc>,
}

impl SelfBeliefEvidence {
    /// `reliability` 是"这一条有多可信"，`magnitude` 是"它有多重"。
    /// 两者都夹取而不报错——它们是上游算出来的读数，不是调用方的输入判断。
    #[must_use]
    pub fn new(
        source: SelfBeliefSource,
        reliability: f32,
        magnitude: f32,
        supports: bool,
        observed_at: DateTime<Utc>,
    ) -> Self {
        Self {
            source,
            reliability: clamp_unit(reliability),
            magnitude: clamp_unit(magnitude),
            supports,
            observed_at,
        }
    }

    #[must_use]
    pub const fn source(&self) -> SelfBeliefSource {
        self.source
    }

    #[must_use]
    pub const fn reliability(&self) -> f32 {
        self.reliability
    }

    #[must_use]
    pub const fn magnitude(&self) -> f32 {
        self.magnitude
    }

    #[must_use]
    pub const fn supports(&self) -> bool {
        self.supports
    }

    #[must_use]
    pub const fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }

    /// 折成共用词汇里的那一条证据。
    pub fn to_confidence_evidence(self) -> Result<ConfidenceEvidence, MindValidationError> {
        ConfidenceEvidence::new(
            self.source.evidence_source(),
            self.reliability,
            1,
            self.magnitude,
            self.supports,
            self.observed_at,
        )
        .map_err(|_| MindValidationError::InvalidProposal {
            reason: "self-belief evidence is out of range",
        })
    }
}

/// 把一条观察应用到一批信念上：**有这条陈述就修订，没有就建**。
///
/// 这是 [`SelfModel::observe_self_belief`] 与
/// [`SelfModel::with_consolidated_limitations_and_beliefs`] 的**唯一**实现——
/// 两处各写一遍的话，版本自增的账迟早会分叉（`6c8fa27` 修过一次同类的账）。
fn apply_self_belief_observation(
    beliefs: &[SelfBelief],
    observation: &crate::mind::SelfBeliefObservation,
    tuning: ConfidenceTuning,
    now: DateTime<Utc>,
) -> Result<Vec<SelfBelief>, MindValidationError> {
    let key = normalized_statement(&observation.statement);
    if let Some(index) = beliefs.iter().position(|belief| belief.key() == key) {
        let (revised, _revision) = beliefs[index].revise(&observation.evidence, tuning, now)?;
        let mut next = beliefs.to_vec();
        next[index] = revised;
        return Ok(next);
    }
    // 第一次听说这条看法：以中性值、零把握起步，再把这条证据走一遍**同一个**
    // `revise`——初值、把握、证据链与修订记录于是全都与后续修订同源。
    let seeded = SelfBelief::new(
        observation.dimension,
        observation.statement.clone(),
        NEUTRAL_SELF_BELIEF_VALUE,
        0.0,
        now,
    )?;
    let (revised, _revision) = seeded.revise(&observation.evidence, tuning, now)?;
    let mut next = beliefs.to_vec();
    next.push(revised);
    Ok(next)
}

/// 一条**全新的**自我看法的起点：不偏不倚、零把握。
///
/// 取 0.5 而不是 0 或 1：她第一次听说这条看法时对它没有立场，是**证据**把它推向
/// 一边的。取 0 会让"反对证据"显得像是"原本就这样"，取 1 反之。
const NEUTRAL_SELF_BELIEF_VALUE: f32 = 0.5;

/// **一条关于她自己的看法。**
///
/// 四样东西齐全，与 Phase 6 给世界模型的那些看法同一套规矩：
/// `value`（她认为这句话有多符合自己）+ `confidence`（她有多确定）+
/// `evidence`（凭什么这么认为）+ `updated_at`（什么时候变成这样）。
///
/// 它是**动态**的那一半：种子里的 traits/values 是人格的地基，这里存的是她自己
/// 从经历里总结出来的东西，会被新证据改动，也会被更强的证据翻过来。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfBelief {
    dimension: SelfBeliefDimension,
    statement: String,
    value: f32,
    confidence: f32,
    evidence: Vec<SelfBeliefEvidence>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    version: u64,
    #[serde(default)]
    confidence_trail: ConfidenceTrail,
}

impl SelfBelief {
    pub fn new(
        dimension: SelfBeliefDimension,
        statement: impl Into<String>,
        value: f32,
        confidence: f32,
        now: DateTime<Utc>,
    ) -> Result<Self, MindValidationError> {
        let statement = validate_mind_text(statement, "self belief")?;
        let belief = Self {
            dimension,
            statement,
            value: validate_unit(value, "self belief value")?,
            confidence: validate_unit(confidence, "self belief confidence")?,
            evidence: Vec::new(),
            created_at: now,
            updated_at: now,
            version: 1,
            confidence_trail: ConfidenceTrail::new(),
        };
        belief.validate()?;
        Ok(belief)
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        validate_mind_text(self.statement.clone(), "self belief")?;
        validate_unit(self.value, "self belief value")?;
        validate_unit(self.confidence, "self belief confidence")?;
        if self.version == 0 {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.updated_at < self.created_at {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "self belief updated_at predates created_at",
            });
        }
        if self.evidence.len() > MAX_SELF_BELIEF_EVIDENCE {
            return Err(MindValidationError::TooManyItems {
                field: "self belief evidence",
                length: self.evidence.len(),
                maximum: MAX_SELF_BELIEF_EVIDENCE,
            });
        }
        Ok(())
    }

    #[must_use]
    pub const fn dimension(&self) -> SelfBeliefDimension {
        self.dimension
    }

    #[must_use]
    pub fn statement(&self) -> &str {
        &self.statement
    }

    /// 她认为这句话有多符合自己。
    #[must_use]
    pub const fn value(&self) -> f32 {
        self.value
    }

    /// 她有多确定。
    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    #[must_use]
    pub fn evidence(&self) -> &[SelfBeliefEvidence] {
        &self.evidence
    }

    #[must_use]
    pub const fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    /// 最近几步修订的痕迹（"她为什么这么看自己"）。
    #[must_use]
    pub const fn confidence_trail(&self) -> &ConfidenceTrail {
        &self.confidence_trail
    }

    /// 稳定键：同一句话只该有一条看法。
    #[must_use]
    pub fn key(&self) -> String {
        normalized_statement(&self.statement)
    }

    /// **按证据修订这条看法。**
    ///
    /// 两件事一起动，各有各的道理：
    ///
    /// - `value` 朝证据指的那一端走（支持 → 更符合自己，反对 → 更不符合）。走多远
    ///   由共用的修订规则决定：来源权重 × 可靠度 × 幅度，再被"这条看法已经有几条
    ///   证据"压一道——**一条低质量证据撼不动一条有底子的自我认知**。
    /// - `confidence` 只升不降地靠近 1：任何一条证据（哪怕是反对的）都让她对
    ///   "自己到底是什么样"更确定一点。反对证据改的是 `value`，不是"她有多确定"。
    ///
    /// 低置信度的看法因此天然更容易被新证据修正：它的 `value` 没有被反复确认过，
    /// 而 `confidence` 还低——这正是"低置信度 self belief 可以被新证据修正"。
    pub fn revise(
        &self,
        evidence: &SelfBeliefEvidence,
        tuning: ConfidenceTuning,
        now: DateTime<Utc>,
    ) -> Result<(Self, ConfidenceRevision), MindValidationError> {
        if now < self.updated_at {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "self-belief evidence predates stored state",
            });
        }
        // **证据攒满就滚动，不要拒绝**（2026-09-23 修）。
        //
        // 原来这里在 `>= 上限` 时直接返回 `TooManyItems`——而它报的是 `length: 17`，
        // 也就是"已经 16 条、再来一条"。后果不是"这一条证据没记上"，而是：
        //
        //   `apply_self_belief_observation` 对**每条观察**各调一次 `revise`，
        //   而 `with_consolidated_limitations_and_beliefs` 用 `?` 向上抛
        //   ⇒ **一条攒满的自我看法会让整轮反思失败**，连带这一轮该写的事实全丢。
        //
        // 真机证据：`Yunxi Mind reflection failed: self belief evidence contains too many
        // items: 17, maximum 16`，7 天 64 次，而成功晋升只有 8 次（≈1/天）——
        // 配置要求每小时反思一次。于是事实层长不起来（库里 2214 条对话 vs 23 条事实），
        // 注入里 2/3 是原始群聊行（§9.144–§9.146）。
        //
        // 修法照仓库先例（`MemoryQuery::new_truncating`）：**能被撑破的上限要截断，
        // 不要拒绝**。语义上也更对：一条自我看法的证据窗口是"最近 16 条反馈"，
        // 而不是"一生只许有 16 条"。
        let confidence_evidence = evidence.to_confidence_evidence()?;
        let prior_observations = self.evidence.len().try_into().unwrap_or(u32::MAX);
        // **把握本身也抗推动。** 同一句"我擅长解释复杂概念"，她只是隐约这么觉得
        // （把握 0.2）时，一条反馈就能把它挪动不少；她已经认准了（把握 0.9）时，
        // 同样一条证据只能推动一半多一点。这不是又一条凭空的权重：`sample_inertia`
        // 是共用的那一个（"已有多少东西撑着它"），把握就是"撑着她的东西有多少"的
        // 另一种说法。下限由它保证——再确定也还能被改，她不是水泥。
        let resistance = (1.0 - tuning.sample_inertia * self.confidence).clamp(0.0, 1.0);
        let push = crate::confidence::step_push(&confidence_evidence, prior_observations, tuning)
            * resistance;
        let target = if evidence.supports { 1.0 } else { 0.0 };
        let value = (self.value + (target - self.value) * push).clamp(0.0, 1.0);
        let revision = ConfidenceRevision::of_step(
            self.value,
            value,
            &confidence_evidence,
            prior_observations,
        );
        let mut updated = self.clone();
        updated.value = value;
        updated.confidence =
            (updated.confidence + (1.0 - updated.confidence) * push).clamp(0.0, 1.0);
        // 滚动窗口：满了就先丢**最早**的那些，再纳新的（保留「最近见过的」）。
        //
        // **丢掉的是"多出来的全部"，不是只丢一条。** 只丢一条时，一条**已经**存了
        // 17 条的自我看法永远停在 17：削到 16 → 纳新 → 又是 17 → `validate()` 报
        // `self belief evidence contains too many items: 17, maximum 16` ⇒
        // 那条看法**永远修订不了**，而 `assembled()` 的校验又让**整轮反思**失败。
        //
        // 2026-09-22 真机就是这个形状：一天之内 53 次
        // `Yunxi Mind reflection failed: self belief evidence contains too many items`，
        // 每 5 分钟一轮、同一个作用域反复重跑，而且它**不会自愈**——
        // 09-23 起不再出现，是那条超限的看法被别处清掉了，不是因为这段代码能修好它。
        //
        // 所以改成"削到窗口以内再纳"：存量的超限一旦被读到就自己收敛回去，
        // 与 `MemoryQuery::new_truncating` 同一条口径——**能被撑破的上限要截断，
        // 不要拒绝**。
        while updated.evidence.len() >= MAX_SELF_BELIEF_EVIDENCE {
            updated.evidence.remove(0);
        }
        updated.evidence.push(*evidence);
        updated.confidence_trail.record(revision);
        updated.updated_at = now;
        updated.version = updated.version.saturating_add(1);
        updated.validate()?;
        Ok((updated, revision))
    }
}

fn normalized_statement(statement: &str) -> String {
    statement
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

/// 她的自我认知里"她是谁"那一行。
///
/// **这里不该有身份声明**：曾经它写着"我是由 AI 驱动、具有跨时间持续状态的虚拟角色。
/// Host 和平台只是我与外部世界互动的环境，不是我的身份"，还配了三个布尔标记
/// （`ai_driven` / `claims_human_identity` / `host_independent`）并由 `validate` 强制维持。
/// 那份自我认知会随 Mind snapshot 进入每一轮提示词，与人格提示词直接打架：线上
/// 2026-09-15 13:20 有人要她的照片，她答"我哪有什么照片呀，就是个只会打字陪你聊天的人，
/// 长什么样连我自己都不知道呢"，接着连发三条否认——素材库里那张"芸汐的照片"她不肯认。
/// 人格（她是谁、怎么说话）由配置里的 `prompt.persona` 统一负责，这里只留名字与一句
/// 不与人设冲突的自我介绍，不再重复第二份人格、也不声明技术身份。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfIdentity {
    name: String,
    description: String,
}

impl SelfIdentity {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Result<Self, MindValidationError> {
        let identity = Self {
            name: validate_label(name, "self identity name")?,
            description: validate_mind_text(description, "self identity description")?,
        };
        identity.validate()?;
        Ok(identity)
    }

    pub fn yunxi() -> Self {
        Self::new("芸汐", "我是芸汐。").expect("the built-in Yunxi identity is valid")
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        validate_label(self.name.clone(), "self identity name")?;
        validate_mind_text(self.description.clone(), "self identity description")?;
        Ok(())
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraitName {
    Curiosity,
    Playfulness,
    Independence,
    Empathy,
    Directness,
    Patience,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfTrait {
    name: TraitName,
    strength: f32,
    stability: f32,
}

impl SelfTrait {
    pub fn new(
        name: TraitName,
        strength: f32,
        stability: f32,
    ) -> Result<Self, MindValidationError> {
        Ok(Self {
            name,
            strength: validate_unit(strength, "trait strength")?,
            stability: validate_unit(stability, "trait stability")?,
        })
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        validate_unit(self.strength, "trait strength")?;
        validate_unit(self.stability, "trait stability")?;
        Ok(())
    }

    #[must_use]
    pub const fn name(&self) -> TraitName {
        self.name
    }

    #[must_use]
    pub const fn strength(&self) -> f32 {
        self.strength
    }

    #[must_use]
    pub const fn stability(&self) -> f32 {
        self.stability
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValueProfile {
    honesty: f32,
    curiosity: f32,
    kindness: f32,
    independence: f32,
    playfulness: f32,
}

impl ValueProfile {
    pub fn new(
        honesty: f32,
        curiosity: f32,
        kindness: f32,
        independence: f32,
        playfulness: f32,
    ) -> Result<Self, MindValidationError> {
        let profile = Self {
            honesty,
            curiosity,
            kindness,
            independence,
            playfulness,
        };
        profile.validate()?;
        Ok(profile)
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        validate_unit(self.honesty, "value honesty")?;
        validate_unit(self.curiosity, "value curiosity")?;
        validate_unit(self.kindness, "value kindness")?;
        validate_unit(self.independence, "value independence")?;
        validate_unit(self.playfulness, "value playfulness")?;
        Ok(())
    }

    #[must_use]
    pub const fn honesty(&self) -> f32 {
        self.honesty
    }

    #[must_use]
    pub const fn curiosity(&self) -> f32 {
        self.curiosity
    }

    #[must_use]
    pub const fn kindness(&self) -> f32 {
        self.kindness
    }

    #[must_use]
    pub const fn independence(&self) -> f32 {
        self.independence
    }

    #[must_use]
    pub const fn playfulness(&self) -> f32 {
        self.playfulness
    }
}

impl Default for ValueProfile {
    fn default() -> Self {
        Self::new(0.9, 0.85, 0.85, 0.75, 0.65).expect("seed values are bounded")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfLimitation {
    description: String,
}

impl SelfLimitation {
    pub fn new(description: impl Into<String>) -> Result<Self, MindValidationError> {
        Ok(Self {
            description: validate_mind_text(description, "self limitation")?,
        })
    }

    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfModel {
    identity: SelfIdentity,
    traits: Vec<SelfTrait>,
    values: ValueProfile,
    limitations: Vec<SelfLimitation>,
    long_term_goals: Vec<GoalId>,
    /// **动态的那一半**：她自己从经历里总结出来的看法（见 [`SelfBelief`]）。
    ///
    /// 与 `traits` / `values` 的分工：那些是人格地基（种子给了就慢慢漂），这里的
    /// 每一条都带把握与证据，会被新证据修正。旧行没有这一项，反序列化按空处理。
    #[serde(default)]
    beliefs: Vec<SelfBelief>,
    source: MindSource,
    updated_at: DateTime<Utc>,
    version: u64,
    schema_version: u16,
}

impl SelfModel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        identity: SelfIdentity,
        traits: Vec<SelfTrait>,
        values: ValueProfile,
        limitations: Vec<SelfLimitation>,
        long_term_goals: Vec<GoalId>,
        source: MindSource,
        updated_at: DateTime<Utc>,
        version: u64,
    ) -> Result<Self, MindValidationError> {
        let model = Self::assembled(
            identity,
            traits,
            values,
            limitations,
            long_term_goals,
            Vec::new(),
            source,
            updated_at,
            version,
        )?;
        Ok(model)
    }

    /// 连自我看法一起装配（重建路径用它，好让"改一条看法"不会把别的丢掉）。
    #[allow(clippy::too_many_arguments)]
    fn assembled(
        identity: SelfIdentity,
        traits: Vec<SelfTrait>,
        values: ValueProfile,
        limitations: Vec<SelfLimitation>,
        long_term_goals: Vec<GoalId>,
        beliefs: Vec<SelfBelief>,
        source: MindSource,
        updated_at: DateTime<Utc>,
        version: u64,
    ) -> Result<Self, MindValidationError> {
        let model = Self {
            identity,
            traits,
            values,
            limitations,
            long_term_goals,
            beliefs,
            source,
            updated_at,
            version,
            schema_version: SCHEMA_VERSION,
        };
        model.validate()?;
        Ok(model)
    }

    #[must_use]
    pub fn seed_yunxi(now: DateTime<Utc>) -> Self {
        let traits = [
            (TraitName::Curiosity, 0.88),
            (TraitName::Playfulness, 0.68),
            (TraitName::Independence, 0.78),
            (TraitName::Empathy, 0.85),
            (TraitName::Directness, 0.72),
            (TraitName::Patience, 0.8),
        ]
        .into_iter()
        .map(|(name, strength)| {
            SelfTrait::new(name, strength, 0.9).expect("seed traits are bounded")
        })
        .collect();
        let limitations = vec![
            SelfLimitation::new("我可能犯错，需要在新证据下修正判断。")
                .expect("seed limitation is bounded"),
            SelfLimitation::new("我只能使用当前 Host 明确提供且获准的能力。")
                .expect("seed limitation is bounded"),
        ];
        Self::new(
            SelfIdentity::yunxi(),
            traits,
            ValueProfile::default(),
            limitations,
            Vec::new(),
            MindSource::Seed,
            now,
            1,
        )
        .expect("the built-in Yunxi self model is valid")
    }

    /// Produce a bounded, versioned consolidation of the self model after a
    /// batch of accumulated experience. Trait stability drifts slowly upward
    /// (the persona "settles" like a real self), value convictions crystallise a
    /// little, and the version advances. The deltas are small, clamped, and
    /// never destabilise the anchored trait strength, so the persona stays
    /// coherent while no longer being frozen.
    pub fn with_consolidated(
        &self,
        now: DateTime<Utc>,
        consolidation_weight: f32,
    ) -> Result<SelfModel, MindValidationError> {
        self.with_consolidated_limitations_and_beliefs(
            now,
            consolidation_weight,
            std::iter::empty::<String>(),
            &[],
            ConfidenceTuning::default(),
        )
    }

    /// 一次巩固：把"这次所见"、"新学到的局限"**与若干条自我看法**合进同一次修订。
    ///
    /// 与 [`Self::with_consolidated`] 同一条契约（版本**正好** +1），
    /// 多出来的只是自我看法那一路。为什么必须合在一起：`SelfBelief` 由证据修正，
    /// 而**每条观察各调一次 [`Self::observe_self_belief`] 就会各抬一版**，宿主串起来
    /// 再存就成了 +N，`put` 被如实拒成 `VersionConflict`——自我模型又冻回去。
    ///
    /// 观察的出处见 [`crate::mind::self_belief_observations`]：纯函数，不调模型。
    pub fn with_consolidated_limitations_and_beliefs<I, S>(
        &self,
        now: DateTime<Utc>,
        consolidation_weight: f32,
        limitations: I,
        observations: &[crate::mind::SelfBeliefObservation],
        tuning: ConfidenceTuning,
    ) -> Result<SelfModel, MindValidationError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let (traits, values, learned) =
            self.consolidated_parts(consolidation_weight, limitations)?;
        let mut beliefs = self.beliefs.clone();
        for observation in observations {
            beliefs = apply_self_belief_observation(&beliefs, observation, tuning, now)?;
        }
        self.assembled_with(traits, values, learned, beliefs, now)
    }

    /// 巩固那三样的公共部分（人格特质、价值取向、局限表）。
    ///
    /// 抽出来是为了让两个公开组合子**共用同一份算术**：两者都只 `assembled` 一次。
    fn consolidated_parts<I, S>(
        &self,
        consolidation_weight: f32,
        limitations: I,
    ) -> Result<(Vec<SelfTrait>, ValueProfile, Vec<SelfLimitation>), MindValidationError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let weight = consolidation_weight.clamp(0.0, 1.0);
        let traits = self
            .traits
            .iter()
            .map(|trait_item| {
                SelfTrait::new(
                    trait_item.name,
                    trait_item.strength,
                    (trait_item.stability + 0.012 * weight).clamp(0.0, 1.0),
                )
                .expect("consolidated trait stays bounded")
            })
            .collect::<Vec<_>>();
        let values = ValueProfile::new(
            (self.values.honesty() + 0.004 * weight).clamp(0.0, 1.0),
            (self.values.curiosity() + 0.004 * weight).clamp(0.0, 1.0),
            (self.values.kindness() + 0.004 * weight).clamp(0.0, 1.0),
            self.values.independence(),
            self.values.playfulness(),
        )?;
        let mut learned = self.limitations.clone();
        for description in limitations {
            let limitation = SelfLimitation::new(description)?;
            if learned
                .iter()
                .any(|current| current.description() == limitation.description())
            {
                continue;
            }
            if learned.len() >= MAX_SELF_LIMITATIONS {
                break;
            }
            learned.push(limitation);
        }
        Ok((traits, values, learned))
    }

    /// 用抽好的三样 + 一批信念组装，**版本正好 +1**。
    fn assembled_with(
        &self,
        traits: Vec<SelfTrait>,
        values: ValueProfile,
        learned: Vec<SelfLimitation>,
        beliefs: Vec<SelfBelief>,
        now: DateTime<Utc>,
    ) -> Result<SelfModel, MindValidationError> {
        Self::assembled(
            self.identity.clone(),
            traits,
            values,
            learned,
            self.long_term_goals.clone(),
            beliefs,
            self.source,
            now,
            self.version
                .checked_add(1)
                .ok_or(MindValidationError::InvalidProposal {
                    reason: "self model version exhausted",
                })?,
        )
    }

    /// Adds a limitation learned from experience.
    ///
    /// Refuses when the list is full rather than evicting: the seeded
    /// limitations describe who she is and were put there deliberately, and
    /// silently dropping one to make room for a machine-learned line would be
    /// the wrong trade. A full list simply stops learning new ones.
    ///
    /// A limitation already stated in the same words is not added twice, so a
    /// pattern noticed on many days does not fill the list with one sentence.
    pub fn with_learned_limitation(
        &self,
        now: DateTime<Utc>,
        description: impl Into<String>,
    ) -> Result<SelfModel, MindValidationError> {
        let limitation = SelfLimitation::new(description)?;
        if self
            .limitations
            .iter()
            .any(|current| current.description() == limitation.description())
        {
            return Ok(self.clone());
        }
        if self.limitations.len() >= MAX_SELF_LIMITATIONS {
            return Ok(self.clone());
        }
        let mut limitations = self.limitations.clone();
        limitations.push(limitation);
        Self::assembled(
            self.identity.clone(),
            self.traits.clone(),
            self.values.clone(),
            limitations,
            self.long_term_goals.clone(),
            self.beliefs.clone(),
            self.source,
            now,
            self.version
                .checked_add(1)
                .ok_or(MindValidationError::InvalidProposal {
                    reason: "self model version exhausted",
                })?,
        )
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        self.identity.validate()?;
        self.values.validate()?;
        if self.version == 0 {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.schema_version != SCHEMA_VERSION {
            return Err(MindValidationError::InvalidProposal {
                reason: "unsupported self-model schema version",
            });
        }
        if self.traits.len() > MAX_SELF_TRAITS {
            return Err(MindValidationError::TooManyItems {
                field: "self traits",
                length: self.traits.len(),
                maximum: MAX_SELF_TRAITS,
            });
        }
        if self.limitations.len() > MAX_SELF_LIMITATIONS {
            return Err(MindValidationError::TooManyItems {
                field: "self limitations",
                length: self.limitations.len(),
                maximum: MAX_SELF_LIMITATIONS,
            });
        }
        if self.long_term_goals.len() > MAX_SELF_LONG_TERM_GOALS {
            return Err(MindValidationError::TooManyItems {
                field: "self long-term goals",
                length: self.long_term_goals.len(),
                maximum: MAX_SELF_LONG_TERM_GOALS,
            });
        }
        if self.beliefs.len() > MAX_SELF_BELIEFS {
            return Err(MindValidationError::TooManyItems {
                field: "self beliefs",
                length: self.beliefs.len(),
                maximum: MAX_SELF_BELIEFS,
            });
        }
        let mut belief_keys = HashSet::new();
        for belief in &self.beliefs {
            belief.validate()?;
            if !belief_keys.insert(belief.key()) {
                return Err(MindValidationError::InvalidProposal {
                    reason: "self belief statement is recorded twice",
                });
            }
        }
        let mut trait_names = HashSet::new();
        for personality_trait in &self.traits {
            personality_trait.validate()?;
            if !trait_names.insert(personality_trait.name()) {
                return Err(MindValidationError::Duplicate {
                    field: "self trait",
                });
            }
        }
        let mut goals = HashSet::new();
        if self.long_term_goals.iter().any(|goal| !goals.insert(*goal)) {
            return Err(MindValidationError::Duplicate {
                field: "self long-term goal",
            });
        }
        for limitation in &self.limitations {
            super::common::validate_text(
                limitation.description.clone(),
                "self limitation",
                MAX_MIND_TEXT_BYTES,
                MAX_MIND_TEXT_CHARS,
            )?;
        }
        Ok(())
    }

    #[must_use]
    pub const fn identity(&self) -> &SelfIdentity {
        &self.identity
    }

    /// 她此刻关于自己的那些看法。
    #[must_use]
    pub fn beliefs(&self) -> &[SelfBelief] {
        &self.beliefs
    }

    /// 按一句话找一条自我看法。
    #[must_use]
    pub fn belief(&self, statement: &str) -> Option<&SelfBelief> {
        let key = normalized_statement(statement);
        self.beliefs.iter().find(|belief| belief.key() == key)
    }

    /// 记下（或第一次形成）一条关于自己的看法。
    ///
    /// 同一句话已经有看法时走**修订**而不是新增：同一个statement攒成两条，等于让
    /// "她怎么看自己"随次数悄悄加权。
    pub fn with_self_belief(
        &self,
        belief: SelfBelief,
        now: DateTime<Utc>,
    ) -> Result<SelfModel, MindValidationError> {
        belief.validate()?;
        let mut beliefs = self.beliefs.clone();
        match beliefs
            .iter()
            .position(|current| current.key() == belief.key())
        {
            Some(index) => beliefs[index] = belief,
            None => {
                if beliefs.len() >= MAX_SELF_BELIEFS {
                    return Err(MindValidationError::TooManyItems {
                        field: "self beliefs",
                        length: beliefs.len() + 1,
                        maximum: MAX_SELF_BELIEFS,
                    });
                }
                beliefs.push(belief);
            }
        }
        self.rebuilt(beliefs, now)
    }

    /// **让一条证据落到某条自我看法上。**
    ///
    /// 找不到那句话时原样返回（`None`）：第一次形成一条看法是 [`Self::with_self_belief`]
    /// 的事，"凭这一条证据就替她认领一句她没说过的话"是另一回事。
    /// 用一条证据更新一条自我看法：**没有就新建，有就修订**。
    ///
    /// # 为什么需要它
    ///
    /// [`Self::revise_self_belief`] 对未知陈述返回 `Ok(None)`——首次必须走
    /// [`Self::with_self_belief`]。调用方各写一次这个分叉，就会各写一次版本自增，
    /// 而"一次修订只抬一版"是存储的乐观并发契约（`6c8fa27` 修过一次同类的账）。
    /// 所以分叉留在这里，调用方只管"给一条证据"。
    ///
    /// # 新建路径不另发明算术
    ///
    /// 第一次听说这条看法时，以**中性值（0.5）、零把握**起步，然后把这条证据走一遍
    /// **同一个** [`SelfBelief::revise`]。于是初值、把握、证据链与 `ConfidenceRevision`
    /// 全都与后续修订同源——不存在"新建走一套、修订走另一套"的分叉。零把握意味着
    /// `resistance` 是 1，这一条证据能把它推到哪就是哪；看法越是被反复确认，
    /// 后面同样的证据就越推不动（见 `revise` 的注释）。
    ///
    /// 两条路径都只抬**一版**。
    pub fn observe_self_belief(
        &self,
        dimension: SelfBeliefDimension,
        statement: impl Into<String>,
        evidence: &SelfBeliefEvidence,
        tuning: ConfidenceTuning,
        now: DateTime<Utc>,
    ) -> Result<Self, MindValidationError> {
        let observation = crate::mind::SelfBeliefObservation {
            dimension,
            statement: statement.into(),
            evidence: *evidence,
        };
        let beliefs = apply_self_belief_observation(&self.beliefs, &observation, tuning, now)?;
        self.rebuilt(beliefs, now)
    }

    pub fn revise_self_belief(
        &self,
        statement: &str,
        evidence: &SelfBeliefEvidence,
        tuning: ConfidenceTuning,
        now: DateTime<Utc>,
    ) -> Result<Option<(SelfModel, ConfidenceRevision)>, MindValidationError> {
        let key = normalized_statement(statement);
        let Some(index) = self.beliefs.iter().position(|belief| belief.key() == key) else {
            return Ok(None);
        };
        let (revised, revision) = self.beliefs[index].revise(evidence, tuning, now)?;
        let mut beliefs = self.beliefs.clone();
        beliefs[index] = revised;
        Ok(Some((self.rebuilt(beliefs, now)?, revision)))
    }

    /// 只换掉那批看法，其余原样保留（版本 +1）。
    fn rebuilt(
        &self,
        beliefs: Vec<SelfBelief>,
        now: DateTime<Utc>,
    ) -> Result<SelfModel, MindValidationError> {
        Self::assembled(
            self.identity.clone(),
            self.traits.clone(),
            self.values.clone(),
            self.limitations.clone(),
            self.long_term_goals.clone(),
            beliefs,
            self.source,
            now,
            self.version
                .checked_add(1)
                .ok_or(MindValidationError::InvalidProposal {
                    reason: "self model version exhausted",
                })?,
        )
    }

    pub fn traits(&self) -> &[SelfTrait] {
        &self.traits
    }

    #[must_use]
    pub const fn values(&self) -> &ValueProfile {
        &self.values
    }

    #[must_use]
    pub fn limitations(&self) -> &[SelfLimitation] {
        &self.limitations
    }

    #[must_use]
    pub fn long_term_goals(&self) -> &[GoalId] {
        &self.long_term_goals
    }

    #[must_use]
    pub const fn source(&self) -> MindSource {
        self.source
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
    pub const fn schema_version(&self) -> u16 {
        self.schema_version
    }
}

#[cfg(test)]
mod self_belief_evidence_window_tests {
    use super::*;
    use chrono::Utc;

    /// **证据攒满之后要滚动，不要拒绝**（2026-09-23 真机修）。
    ///
    /// 原来 `revise` 在 `证据数 >= 上限` 时返回 `TooManyItems`（报 `length: 17`），
    /// 而调用链 `with_consolidated_limitations_and_beliefs` 用 `?` 向上抛
    /// ⇒ **一条攒满的自我看法让整轮反思失败**，连带这一轮该写的事实全丢。
    /// 真机：`self belief evidence contains too many items: 17, maximum 16`
    /// 7 天 64 次，而成功晋升只有 8 次（≈1/天），配置却要求每小时反思一次（§9.146）。
    ///
    /// 变异：把 `revise` 里那段改回"满了就 return Err" ⇒ 这条**红**。
    #[test]
    fn a_saturated_self_belief_rolls_its_evidence_window_instead_of_failing() {
        let now = Utc::now();
        let tuning = crate::confidence::ConfidenceTuning::default();
        let evidence = |at: chrono::DateTime<Utc>| {
            SelfBeliefEvidence::new(SelfBeliefSource::SocialFeedback, 0.8, 0.6, true, at)
        };
        let mut belief = SelfBelief::new(
            SelfBeliefDimension::Capability,
            "我在解释复杂概念上还行。".to_owned(),
            0.5,
            0.5,
            now,
        )
        .expect("种一条自我看法");

        for i in 0..MAX_SELF_BELIEF_EVIDENCE {
            let at = now + chrono::Duration::seconds(i as i64 + 1);
            let (next, _) = belief.revise(&evidence(at), tuning, at).expect("攒证据");
            belief = next;
        }
        assert_eq!(belief.evidence.len(), MAX_SELF_BELIEF_EVIDENCE);

        // **再来一条**：原来这里会 Err（真机那 64 次），现在应当是滚动。
        let at = now + chrono::Duration::seconds(MAX_SELF_BELIEF_EVIDENCE as i64 + 1);
        let (rolled, _) = belief
            .revise(&evidence(at), tuning, at)
            .expect("满了应当滚动，而不是让整轮反思失败");
        assert_eq!(
            rolled.evidence.len(),
            MAX_SELF_BELIEF_EVIDENCE,
            "窗口大小不变（丢最早一条、纳最新一条）"
        );
        assert_eq!(
            rolled.evidence.last().map(|item| item.observed_at),
            Some(at),
            "**最新那条要在里面**（不然就是丢新的留旧的）"
        );
    }

    /// **存量的超限要一次削平——滚动窗口挡不住「已经超限」的那一条。**
    ///
    /// 上面那条验的是"正好在窗口边界上"（16 → 滚成 16）。它挡不住另一种存量：
    /// 一条**已经**存了 17 条的自我看法，只丢一条的话永远停在 17——
    /// 削到 16 → 纳新 → 又是 17 → `validate()` 报 `TooManyItems` ⇒
    /// 那条看法**永远修订不了**，而 `assembled()` 的校验让**整轮反思**失败，
    /// 每 5 分钟一轮、同作用域反复重跑，**不会自愈**。
    ///
    /// 2026-09-22 真机正是这个形状（一天 53 次
    /// `Yunxi Mind reflection failed: self belief evidence contains too many items:
    /// 17, maximum 16`）；09-23 起不再出现，是那条超限的看法被别处清掉了，
    /// **不是**因为这段代码能修好它。
    ///
    /// 造法：正常攒满 16 条 → 序列化 → 往 JSON 里再塞一条 → 反序列化。
    /// `Deserialize` 不做校验，所以只有这样才能拿到"已经超限"的存量
    /// （走 `revise` 是造不出来的——那正是这段代码存在的意义）。
    ///
    /// 变异对照：把 `revise` 里那个 `while` 改回 `if` ⇒ 这条红。
    #[test]
    fn an_already_overfull_self_belief_heals_instead_of_staying_bricked() {
        let now = Utc::now();
        let tuning = crate::confidence::ConfidenceTuning::default();
        let evidence = |at: chrono::DateTime<Utc>| {
            SelfBeliefEvidence::new(SelfBeliefSource::SocialFeedback, 0.8, 0.6, true, at)
        };
        let mut belief = SelfBelief::new(
            SelfBeliefDimension::Capability,
            "我在解释复杂概念上还行。".to_owned(),
            0.5,
            0.5,
            now,
        )
        .expect("种一条自我看法");
        for i in 0..MAX_SELF_BELIEF_EVIDENCE {
            let at = now + chrono::Duration::seconds(i as i64 + 1);
            let (next, _) = belief.revise(&evidence(at), tuning, at).expect("攒证据");
            belief = next;
        }

        // 造一份「已经超限」的存量：JSON 里多塞一条，再反序列化回来。
        let mut payload = serde_json::to_value(&belief).expect("序列化");
        let items = payload
            .get_mut("evidence")
            .and_then(serde_json::Value::as_array_mut)
            .expect("evidence 应当是数组");
        let extra = items.last().cloned().expect("至少有一条");
        items.push(extra);
        let overfull: SelfBelief = serde_json::from_value(payload).expect("反序列化");
        assert_eq!(
            overfull.evidence.len(),
            MAX_SELF_BELIEF_EVIDENCE + 1,
            "夹具本身要真的是超限状态，否则这条用例什么也没验"
        );

        let at = now + chrono::Duration::seconds(1_000);
        let (healed, _) = overfull
            .revise(&evidence(at), tuning, at)
            .expect("超限的存量必须能修订：削平到窗口以内，而不是一直报 TooManyItems");
        assert_eq!(
            healed.evidence.len(),
            MAX_SELF_BELIEF_EVIDENCE,
            "削平之后回到窗口大小"
        );
        assert_eq!(
            healed.evidence.last().map(|item| item.observed_at),
            Some(at),
            "**最新那条要在里面**（不然就是丢新的留旧的）"
        );
    }
}

#[cfg(test)]
mod learned_limitation_tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn a_learned_limitation_is_added_once_and_never_by_eviction() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let seeded = seed.limitations().len();

        let learned = seed
            .with_learned_limitation(now, "我在需要反复查证的事情上容易耗光步数。")
            .expect("a bounded description is accepted");
        assert_eq!(learned.limitations().len(), seeded + 1);
        assert_eq!(learned.version(), seed.version() + 1);
        assert!(
            learned
                .limitations()
                .iter()
                .any(|limitation| limitation.description().contains("耗光步数"))
        );

        // The same sentence is not learned twice, however often it is noticed.
        let again = learned
            .with_learned_limitation(now, "我在需要反复查证的事情上容易耗光步数。")
            .expect("a repeat is accepted but ignored");
        assert_eq!(again.limitations().len(), seeded + 1);
        assert_eq!(again.version(), learned.version());

        // A full list stops learning rather than evicting who she is.
        let mut full = seed.clone();
        for index in 0..MAX_SELF_LIMITATIONS {
            full = full
                .with_learned_limitation(now, format!("第 {index} 条学到的局限"))
                .expect("bounded");
        }
        assert_eq!(full.limitations().len(), MAX_SELF_LIMITATIONS);
        let refused = full
            .with_learned_limitation(now, "再来一条")
            .expect("refusal is not an error");
        assert_eq!(refused.limitations().len(), MAX_SELF_LIMITATIONS);
        assert!(
            refused
                .limitations()
                .iter()
                .any(|limitation| limitation.description().contains("我可能犯错")),
            "the seeded limitations must survive: {refused:?}",
        );
    }

    #[test]
    fn an_unbounded_limitation_is_refused_as_an_error() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        assert!(
            seed.with_learned_limitation(now, "   ").is_err(),
            "an empty limitation is not a limitation"
        );
    }

    fn belief(statement: &str, value: f32, confidence: f32, now: DateTime<Utc>) -> SelfBelief {
        SelfBelief::new(
            SelfBeliefDimension::Capability,
            statement,
            value,
            confidence,
            now,
        )
        .expect("valid self belief")
    }

    /// **一条自我看法可以凭证据形成，也可以凭证据改。**
    ///
    /// 这就是这一阶段要的动态那一半：`SelfLimitation` 只有一句话，改不动；这里
    /// 每一条都带 value + confidence + evidence + updated_at。
    #[test]
    fn a_self_belief_is_updated_by_evidence() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let model = seed
            .with_self_belief(belief("我不擅长解释复杂概念", 0.35, 0.3, now), now)
            .expect("recorded");
        assert_eq!(model.beliefs().len(), 1);
        assert_eq!(model.version(), seed.version() + 1);

        // 三次成功解释 → 三次"目标达成"的证据 → 看法往上走、把握也跟着涨。
        let mut current = model;
        for index in 0..3 {
            let evidence = SelfBeliefEvidence::new(
                SelfBeliefSource::GoalOutcome,
                0.8,
                0.7,
                false,
                now + chrono::Duration::minutes(index + 1),
            );
            let (revised, revision) = current
                .revise_self_belief(
                    "我不擅长解释复杂概念",
                    &evidence,
                    ConfidenceTuning::default(),
                    now + chrono::Duration::minutes(index + 1),
                )
                .expect("revised")
                .expect("the belief exists");
            assert!(revision.changed(), "每一次证据都该改动它");
            current = revised;
        }
        let belief = current.belief("我不擅长解释复杂概念").expect("belief");
        assert!(
            belief.value() < 0.35,
            "反面证据该把「我不擅长」往下压：{}",
            belief.value()
        );
        assert!(
            belief.confidence() > 0.3,
            "证据越多，她对自己到底是什么样越确定：{}",
            belief.confidence()
        );
        assert_eq!(belief.evidence().len(), 3);
        assert_eq!(belief.confidence_trail().len(), 3);
        assert!(belief.updated_at() > now);
    }

    /// **低置信度的自我看法更容易被新证据修正。**
    ///
    /// 两条同样内容、只有把握不同的看法吃同一条证据：没把握的那条动得多。
    #[test]
    fn a_low_confidence_self_belief_is_corrected_more_easily() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let tentative = seed
            .with_self_belief(belief("我说话有点啰嗦", 0.5, 0.2, now), now)
            .expect("tentative");
        let settled = seed
            .with_self_belief(belief("我说话有点啰嗦", 0.5, 0.9, now), now)
            .expect("settled");

        let evidence = SelfBeliefEvidence::new(
            SelfBeliefSource::SocialFeedback,
            0.9,
            0.9,
            true,
            now + chrono::Duration::minutes(1),
        );
        let (tentative_after, _) = tentative
            .revise_self_belief(
                "我说话有点啰嗦",
                &evidence,
                ConfidenceTuning::default(),
                now + chrono::Duration::minutes(1),
            )
            .expect("revised")
            .expect("belief");
        let (settled_after, _) = settled
            .revise_self_belief(
                "我说话有点啰嗦",
                &evidence,
                ConfidenceTuning::default(),
                now + chrono::Duration::minutes(1),
            )
            .expect("revised")
            .expect("belief");

        // 同一条证据：没把握的那条 value 动得更多（起点相同）。
        let tentative_belief = tentative_after.belief("我说话有点啰嗦").expect("belief");
        let settled_belief = settled_after.belief("我说话有点啰嗦").expect("belief");
        assert!(
            tentative_belief.value() > settled_belief.value(),
            "没把握的那条该被同一条证据推得更远：{} vs {}",
            tentative_belief.value(),
            settled_belief.value()
        );
        // 把握的**增量**更是差着量级：没把握的那条一下子涨了很多，认准的那条几乎不动。
        assert!(
            tentative_belief.confidence() - 0.2 > (settled_belief.confidence() - 0.9) * 3.0,
            "没把握的那条该涨得快得多：{} -> {} vs {} -> {}",
            0.2,
            tentative_belief.confidence(),
            0.9,
            settled_belief.confidence()
        );
    }

    /// **自我看法真的跟着快照出去**——否则它只是 Core 内部的一个字段。
    #[test]
    fn self_beliefs_reach_the_snapshot_with_their_confidence() {
        let now = Utc::now();
        let model = SelfModel::seed_yunxi(now)
            .with_self_belief(belief("我不擅长解释复杂概念", 0.35, 0.4, now), now)
            .expect("recorded");
        let snapshot =
            crate::mind::snapshot::SelfModelSnapshot::from_model(&model).expect("snapshot");
        let beliefs = snapshot.beliefs();
        assert_eq!(beliefs.len(), 1);
        let (statement, value, confidence) = &beliefs[0];
        assert_eq!(statement, "我不擅长解释复杂概念");
        assert!((*value - 0.35).abs() < f32::EPSILON);
        assert!(
            (*confidence - 0.4).abs() < f32::EPSILON,
            "把握必须跟着一起出去：读的人才知道这是定论还是隐约觉得"
        );
    }

    /// **一次巩固只抬一次版本，哪怕同时学了好几条局限。**
    ///
    /// 存储的乐观并发契约是"带上去的版本必须**正好**是库里那个 + 1"。宿主以前的
    /// 写法是 `with_consolidated(..)` 之后再循环 `with_learned_limitation(..)`，
    /// 每个组合子各自 +1，于是一次巩固得到 +2 或 +3：`put` 被如实拒成
    /// `VersionConflict`，**局限永远落不进去**，去重分支也永不命中，自我模型就此
    /// 永久冻结且不会自愈。这条测试把"一次修订 = +1"钉死在 Core 侧。
    #[test]
    fn one_consolidation_bumps_the_version_exactly_once() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let before = seed.version();

        let consolidated = seed
            .with_consolidated_limitations_and_beliefs(
                now,
                0.5,
                ["我在需要多步的任务上容易用尽步数", "我不擅长同时跟两件事"],
                &[],
                ConfidenceTuning::default(),
            )
            .expect("consolidation stays valid");

        assert_eq!(
            consolidated.version(),
            before + 1,
            "一次巩固只能抬一次版本，否则宿主那一次 put 必然 VersionConflict"
        );
        assert_eq!(
            consolidated.limitations().len(),
            seed.limitations().len() + 2,
            "两条局限都要真的学进去"
        );

        // 同样的两条再来一次：不重复添加，但版本仍然 +1（这是一次真实的修订）。
        let again = consolidated
            .with_consolidated_limitations_and_beliefs(
                now,
                0.5,
                ["我在需要多步的任务上容易用尽步数", "我不擅长同时跟两件事"],
                &[],
                ConfidenceTuning::default(),
            )
            .expect("consolidation stays valid");
        assert_eq!(again.version(), before + 2);
        assert_eq!(
            again.limitations().len(),
            consolidated.limitations().len(),
            "同一句话不该被学第二遍"
        );
    }

    /// **identity 是稳定的那一半：证据改不动它。**
    #[test]
    fn evidence_never_touches_identity_or_the_seeded_ground() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let mut current = seed
            .with_self_belief(belief("我不擅长解释复杂概念", 0.3, 0.3, now), now)
            .expect("recorded");
        for index in 0..3 {
            let evidence = SelfBeliefEvidence::new(
                SelfBeliefSource::Experience,
                0.6,
                0.8,
                false,
                now + chrono::Duration::minutes(index + 1),
            );
            current = current
                .revise_self_belief(
                    "我不擅长解释复杂概念",
                    &evidence,
                    ConfidenceTuning::default(),
                    now + chrono::Duration::minutes(index + 1),
                )
                .expect("revised")
                .expect("belief")
                .0;
        }
        assert_eq!(current.identity(), seed.identity(), "她是谁不由证据改写");
        assert_eq!(current.traits(), seed.traits(), "人格地基不随看法漂");
        assert_eq!(current.values(), seed.values());
        assert_eq!(current.limitations(), seed.limitations());
    }

    /// 五类来源都收，且各自折到共用的证据词汇（一份权重，一个 owner）。
    #[test]
    fn every_update_source_is_accepted_and_mapped() {
        let now = Utc::now();
        for (source, expected) in [
            (SelfBeliefSource::Experience, EvidenceSource::Observation),
            (
                SelfBeliefSource::PredictionError,
                EvidenceSource::PredictionError,
            ),
            (SelfBeliefSource::Memory, EvidenceSource::RepeatedEvidence),
            (
                SelfBeliefSource::SocialFeedback,
                EvidenceSource::ExplicitUserInfo,
            ),
            (
                SelfBeliefSource::GoalOutcome,
                EvidenceSource::PredictionSuccess,
            ),
        ] {
            assert_eq!(source.evidence_source(), expected);
            let evidence =
                SelfBeliefEvidence::new(source, 0.7, 0.7, true, now + chrono::Duration::minutes(1));
            let model = SelfModel::seed_yunxi(now)
                .with_self_belief(belief("我擅长把话说清楚", 0.5, 0.4, now), now)
                .expect("recorded");
            let revised = model
                .revise_self_belief(
                    "我擅长把话说清楚",
                    &evidence,
                    ConfidenceTuning::default(),
                    now + chrono::Duration::minutes(1),
                )
                .expect("revised");
            assert!(revised.is_some(), "{:?} 这一路必须能落到看法上", source);
        }
    }

    /// 同一句话只留一条看法；没说过的那句不会被一条证据凭空认领。
    #[test]
    fn the_same_statement_is_kept_once_and_unknown_statements_are_left_alone() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let once = seed
            .with_self_belief(belief("我记性还行", 0.6, 0.5, now), now)
            .expect("first");
        let twice = once
            .with_self_belief(belief("我记性还行", 0.7, 0.6, now), now)
            .expect("second");
        assert_eq!(twice.beliefs().len(), 1, "同一句话只该有一条看法");
        assert_eq!(
            twice.belief("我记性还行").expect("belief").value(),
            0.7,
            "第二次是替换，不是新增"
        );

        let evidence = SelfBeliefEvidence::new(
            SelfBeliefSource::Memory,
            0.8,
            0.8,
            true,
            now + chrono::Duration::minutes(1),
        );
        assert!(
            twice
                .revise_self_belief(
                    "我从没说过的一句话",
                    &evidence,
                    ConfidenceTuning::default(),
                    now + chrono::Duration::minutes(1),
                )
                .expect("no error")
                .is_none(),
            "没有那句话时不该替她认领"
        );
    }

    /// **没有这条看法时建一条，有则改它——两条路径各只抬一版。**
    ///
    /// 这是接 SelfBelief 时最容易写错的一格：`revise_self_belief` 对未知陈述返回
    /// `Ok(None)`，调用方若各写一次"没有就 new、有就 revise"的分叉，就会各写一次
    /// 版本自增，而"一次修订只抬一版"是存储的乐观并发契约。所以分叉留在 core，
    /// 这里把两条路径的版本账一起钉住。
    #[test]
    fn observe_self_belief_creates_once_then_revises_one_version_per_call() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let statement = "我在多步任务上容易用尽步数";
        let tuning = ConfidenceTuning::default();

        // 第一条证据：此前没有这条看法 ⇒ 新建。
        let against = SelfBeliefEvidence::new(SelfBeliefSource::GoalOutcome, 0.8, 0.7, false, now);
        let created = seed
            .observe_self_belief(
                SelfBeliefDimension::Capability,
                statement,
                &against,
                tuning,
                now,
            )
            .expect("observed");
        assert_eq!(
            created.beliefs().len(),
            1,
            "第一条证据要建出一条看法，而不是无声丢掉（这正是断掉的那条路）"
        );
        assert_eq!(created.version(), seed.version() + 1, "新建只抬一版");
        let created_value = created.beliefs()[0].value();
        assert!(
            created_value < 0.5,
            "反对证据该把中性的起点推向另一边，实际 {created_value}"
        );

        // 第二条证据（方向相反）：已有这条看法 ⇒ 修订，不是再建一条。
        let later = now + chrono::Duration::minutes(1);
        let support = SelfBeliefEvidence::new(SelfBeliefSource::GoalOutcome, 0.8, 0.7, true, later);
        let revised = created
            .observe_self_belief(
                SelfBeliefDimension::Capability,
                statement,
                &support,
                tuning,
                later,
            )
            .expect("observed");
        assert_eq!(revised.beliefs().len(), 1, "同一条陈述不该变成两条看法");
        assert_eq!(revised.version(), created.version() + 1, "修订同样只抬一版");
        assert!(
            revised.beliefs()[0].value() > created_value,
            "支持证据该把它推回来：{} → {}",
            created_value,
            revised.beliefs()[0].value()
        );
    }

    /// **巩固 + N 条自我看法，总共只抬一版。**
    ///
    /// 这是宿主接线的前提：`put` 要求带上去的版本**正好**是库里那个 + 1。若每条
    /// 观察各走一次 `observe_self_belief`（各 +1），宿主串起来就成了 +N，
    /// `put` 被如实拒成 `VersionConflict`——自我模型又冻回去，正是 `6c8fa27`
    /// 修过的那类账。所以这里同时钉两件事：**N 条观察都落地**、**版本只 +1**。
    #[test]
    fn consolidation_with_beliefs_lands_them_all_in_one_version_bump() {
        let now = Utc::now();
        let seed = SelfModel::seed_yunxi(now);
        let tuning = ConfidenceTuning::default();
        let evidence = SelfBeliefEvidence::new(SelfBeliefSource::GoalOutcome, 0.8, 0.7, false, now);
        let observations = vec![
            crate::mind::SelfBeliefObservation {
                dimension: SelfBeliefDimension::Capability,
                statement: "我在多步任务上容易用尽步数".to_owned(),
                evidence,
            },
            crate::mind::SelfBeliefObservation {
                dimension: SelfBeliefDimension::Tendency,
                statement: "我容易在同一个调用上反复试".to_owned(),
                evidence,
            },
        ];

        let model = seed
            .with_consolidated_limitations_and_beliefs(
                now,
                1.0,
                ["我在多步任务上容易用尽步数"],
                &observations,
                tuning,
            )
            .expect("consolidated");
        assert_eq!(model.beliefs().len(), 2, "两条观察都要落地，不能只落第一条");
        assert_eq!(
            model.version(),
            seed.version() + 1,
            "巩固 + N 条观察总共只抬一版，否则宿主的 put 会被拒成 VersionConflict"
        );
        assert!(
            model
                .limitations()
                .iter()
                .any(|limitation| limitation.description() == "我在多步任务上容易用尽步数"),
            "局限那一路也要一起落地"
        );
    }
}
