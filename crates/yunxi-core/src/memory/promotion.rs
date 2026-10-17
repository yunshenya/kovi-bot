//! 情节 → 长期记忆的升格。
//!
//! # 这一层为什么必须存在
//!
//! `yunxi-core` 里一直有**两个互不相通的仓库**：
//!
//! - [`EpisodeStore`](crate::mind::EpisodeStore)：`Consolidation` 反思之后追加的**情节**，
//!   带 `salience` / `emotional_weight` / `unresolved`，一个进程里越攒越多；
//! - [`MemoryStore`](crate::MemoryStore)：她真正会**回忆**起来的东西，由
//!   `recall` 按相关性取出来进提示词。
//!
//! `MindServices` 里没有 memory 端口，`memory.rs` 里没有一处提到 `Episode`——
//! 所以攒下来的情节**永远不会**变成她能想起来的记忆。用户 §10 要的是
//! "事件 → 注意 → 显著度 → 编码 → 记忆 → 固化"，而在此之前链条在"固化"
//! 那一步断掉了：`memory.rs` 的编码判据只管"这一轮值不值得记一条"，
//! 管不到"攒下来的情节该不该升格"。
//!
//! # 边界
//!
//! 判断归 Core（[`promote_episodes`]，纯函数、可脱离数据库单测），
//! **写库归调用方**（[`promote_episodes_into`] 走 `MemoryStore` 端口，
//! 由宿主的反思节奏决定什么时候跑）。这和 [`crate::EncodingStrength`]
//! 那半边是同一条分工：Core 决定记什么、记多重，宿主负责落库的时机与事务。

use crate::MemoryStore;
use crate::memory::{
    EncodingEvidence, EncodingStrength, EncodingTuning, Memory, MemoryDraft, MemoryKind,
    MemoryQuery, MemoryScope, MemoryValidationError,
};
use crate::mind::{Episode, EpisodeId, MindScope, MindSource};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 一次升格最多产出几条长期记忆。
///
/// 它是**每轮反思的价钱**：升格出来的东西会进召回池、会在之后的每一轮里竞争
/// 提示词的位置。一次反思灌进去十几条，等于用一次反思把之后几天的上下文稀释掉。
pub const MAX_EPISODE_PROMOTIONS: usize = 4;

/// 二手结论（反思、推断）的新颖度。
///
/// 口径：**亲身经历的才算新事。** 一段情节若来自反思或推断，它是她已经消化过
/// 一轮的结论，不再是新信息；来自`Seed`/`Admin` 的更是别人给的。区别对待它们
/// 是为了让"她真的经历了什么"压过"她想过什么"。
pub const DERIVED_EPISODE_NOVELTY: f32 = 0.5;

/// 已经了结的情节，相关性还剩多少。
///
/// 口径：**了结不等于无关**——"昨天把那个 bug 修掉了"仍然值得记住，
/// 只是不如"那件事还没下文"那么拽她。0.4 与
/// [`crate::EncodingTuning`] 的门槛（0.34）配合，意味着**只有结的情节仍然
/// 能靠显著度与情绪跨过门槛**，而不是靠"未了结"这一项。
pub const SETTLED_EPISODE_RELEVANCE: f32 = 0.4;

/// 升格时调用方知道、而情节本身不携带的东西。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EpisodePromotionContext {
    /// 这段情节里的人对她有多要紧，`0..=1`。
    ///
    /// 由调用方从关系状态折出来——它比"涉及几个人"准得多：
    /// "和三个陌生人吵了一架"与"和她在意的人聊了很久"不该一样重。
    pub relationship_weight: f32,
}

impl Default for EpisodePromotionContext {
    fn default() -> Self {
        Self {
            relationship_weight: 0.5,
        }
    }
}

impl EpisodePromotionContext {
    pub fn new(relationship_weight: f32) -> Result<Self, EpisodePromotionError> {
        if !relationship_weight.is_finite() || !(0.0..=1.0).contains(&relationship_weight) {
            return Err(EpisodePromotionError::OutOfRange {
                field: "relationship_weight",
            });
        }
        Ok(Self {
            relationship_weight,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EpisodePromotionError {
    #[error("episode promotion context `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
    #[error("episode {episode_id} cannot become a memory: {reason}")]
    NotEncodable {
        episode_id: EpisodeId,
        reason: String,
    },
    #[error("promoting episodes failed: {0}")]
    Store(String),
}

/// 一条升格结果：哪段情节、折出来的判据、以及它该长成的那条记忆草稿。
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodePromotion {
    episode_id: EpisodeId,
    memory: MemoryDraft,
    strength: EncodingStrength,
}

impl EpisodePromotion {
    #[must_use]
    pub const fn episode_id(&self) -> EpisodeId {
        self.episode_id
    }

    #[must_use]
    pub const fn memory(&self) -> &MemoryDraft {
        &self.memory
    }

    #[must_use]
    pub const fn strength(&self) -> EncodingStrength {
        self.strength
    }
}

/// 把一段情节折成"值不值得变成长期记忆"的证据。
///
/// 映射原则是**每个字段只用一次、各得其所**：
///
/// | 情节 | 证据 |
/// |---|---|
/// | `salience` | `attention`——她当时注意到多少 |
/// | `\|emotional_weight\|` | `emotional_intensity`——这件事有多响 |
/// | `unresolved` | `relevance`——**还没了结的事与她的当下相关**；了结的按 [`SETTLED_EPISODE_RELEVANCE`] 算 |
/// | `source` | `novelty`——亲身经历的才算新事，反思与推断是二手的 |
/// | `participants` | `relationship_weight` 的**下界**（涉及别人总比纯私事多一分分量）|
///
/// 两项**恒为定值**，而且是有意的：
///
/// - `prediction_error = 0`：情节不携带预期误差。那是
///   [`crate::ExpectationLedger`] 的事，强行在这里编一个只会变成第二个真相。
/// - `repetition = 0`：**重复折扣在情节这一层是错的。** 它存在的理由是别把
///   同一句闲聊记成四条记忆；而情节已经是一次固化的产物，"同一件事被反复
///   记起"通常说明它**更**要紧，不是更不值得记。同一批里的重复由
///   [`promote_episodes`] 按摘要分组去重处理，而不是靠惩罚强度。
#[must_use]
pub fn episode_evidence(episode: &Episode, context: EpisodePromotionContext) -> EncodingEvidence {
    let participants = u32::try_from(episode.participants().len()).unwrap_or(u32::MAX);
    let social_weight = (participants as f32 / 3.0).clamp(0.0, 1.0);
    EncodingEvidence {
        attention: episode.salience().clamp(0.0, 1.0),
        novelty: match episode.source() {
            MindSource::Experience | MindSource::Conversation | MindSource::ToolResult => 1.0,
            MindSource::Reflection | MindSource::Inference => DERIVED_EPISODE_NOVELTY,
            MindSource::Seed | MindSource::Admin => DERIVED_EPISODE_NOVELTY,
        },
        emotional_intensity: episode.emotional_weight().abs().clamp(0.0, 1.0),
        relevance: if episode.unresolved() {
            1.0
        } else {
            SETTLED_EPISODE_RELEVANCE
        },
        prediction_error: 0.0,
        relationship_weight: context
            .relationship_weight
            .max(social_weight)
            .clamp(0.0, 1.0),
        repetition: 0,
    }
}

/// 一条情节升格之后该长成什么样。
///
/// 类别固定是 [`MemoryKind::Event`]（它是**发生过的事**，不是偏好也不是档案），
/// 作用域沿用情节自己的；正文就是情节摘要——`Episode` 的摘要上限与
/// `MemoryDraft` 的正文上限本来就是同一组数（8192 字节 / 4096 字符）。
pub fn promoted_memory(
    episode: &Episode,
    strength: EncodingStrength,
) -> Result<MemoryDraft, EpisodePromotionError> {
    let draft = MemoryDraft::new(
        memory_scope_of(episode.scope()),
        MemoryKind::Event,
        episode.summary(),
        episode.occurred_at(),
    )
    .and_then(|draft| {
        let mut tags = vec!["episode".to_owned()];
        if let Some(context) =
            crate::memory::context_tag_for_memory_scope(memory_scope_of(episode.scope()))
        {
            tags.push(context.to_owned());
        }
        draft.with_tags(tags)
    })
    .map_err(
        |error: MemoryValidationError| EpisodePromotionError::NotEncodable {
            episode_id: episode.id(),
            reason: error.to_string(),
        },
    )?
    // **情节的身份就是来源**：一条情节是她把几段经历固化成的一段"发生过的事"，
    // 所以它变成记忆时，来源毫无歧义地是 `Experience`（"真的发生过，但她的解读
    // 可能有偏差"）。这一档日后被引用为证据时值 0.7，不是来源不明的那一档。
    .with_source(MindSource::Experience);
    strength
        .apply(draft)
        .map_err(|error| EpisodePromotionError::NotEncodable {
            episode_id: episode.id(),
            reason: error.to_string(),
        })?
        .ok_or(EpisodePromotionError::NotEncodable {
            episode_id: episode.id(),
            reason: "判据没有通过编码门槛，不该走到这里".to_owned(),
        })
}

#[must_use]
pub fn memory_scope_of(scope: MindScope) -> MemoryScope {
    match scope {
        MindScope::Global => MemoryScope::Global,
        MindScope::Person { person_id } => MemoryScope::Person(person_id),
        MindScope::Conversation { conversation_id } => MemoryScope::Conversation(conversation_id),
    }
}

/// 从一批情节里挑出**最值得**升格的那几条。纯函数，不碰任何 store。
///
/// 同一批里摘要相同的几条**先归成一条**——它们说的是同一件事，升格四次就是
/// 四条重复的记忆。留下的那一条取其中分量最重的（同分按 id 定序，让结果可复现）。
/// 跨批次的重复由写入前的查重挡（见 [`promote_episodes_into`]）。
pub fn promote_episodes(
    episodes: &[Episode],
    context: EpisodePromotionContext,
    tuning: EncodingTuning,
    limit: usize,
) -> Result<Vec<EpisodePromotion>, EpisodePromotionError> {
    let limit = limit.min(MAX_EPISODE_PROMOTIONS);
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut promotions = Vec::new();
    for episode in deduplicated(episodes) {
        let evidence = episode_evidence(episode, context);
        let strength = EncodingStrength::compute(evidence, tuning);
        if !strength.admits() {
            continue;
        }
        promotions.push(EpisodePromotion {
            episode_id: episode.id(),
            memory: promoted_memory(episode, strength)?,
            strength,
        });
    }
    // 同分时按情节 id 定序，让结果可复现。
    promotions.sort_by(|left, right| {
        right
            .strength
            .strength()
            .total_cmp(&left.strength.strength())
            .then_with(|| left.episode_id.cmp(&right.episode_id))
    });
    promotions.truncate(limit);
    Ok(promotions)
}

/// 同一批里摘要相同的只留分量最重的那一条。
fn deduplicated(episodes: &[Episode]) -> Vec<&Episode> {
    let mut kept: Vec<&Episode> = Vec::new();
    for episode in episodes {
        let key = summary_key(episode.summary());
        match kept
            .iter_mut()
            .find(|existing| summary_key(existing.summary()) == key)
        {
            Some(existing) => {
                let better = episode.salience() > existing.salience()
                    || (episode.salience() == existing.salience() && episode.id() < existing.id());
                if better {
                    *existing = episode;
                }
            }
            None => kept.push(episode),
        }
    }
    kept
}

/// 摘要的规范化键，只用来判"这是不是同一件事"。
fn summary_key(summary: &str) -> String {
    crate::mind::normalized_key(summary)
}

/// 把挑出来的情节真的写成长期记忆。
///
/// **这是 Core 唯一一处通过 [`MemoryStore`] 写记忆的地方**，而它仍然遵守
/// "Core 决定记什么、不作主张"的分工：写什么、写多重完全是
/// [`promote_episodes`] 算出来的，这个函数只负责查重与落库。
///
/// 查重是**写入前**的一次召回：同一作用域里已经有一条同样正文的记忆，
/// 就不再升格。没有它，同一段情节会在每次反思之后被重新写一遍，
/// 而召回池的名额是有限的。
///
/// 一条情节写不进去（正文越界之类）会**中断整趟并报错**，而不是被跳过：
/// 静默跳过会让"为什么她没记住那件事"变成一个查不出来的问题。
pub async fn promote_episodes_into(
    episodes: &[Episode],
    store: &dyn MemoryStore,
    context: EpisodePromotionContext,
    tuning: EncodingTuning,
    limit: usize,
) -> Result<Vec<EpisodePromotion>, EpisodePromotionError> {
    let candidates = promote_episodes(episodes, context, tuning, limit)?;
    let mut written = Vec::new();
    for promotion in candidates {
        if already_remembered(store, promotion.memory()).await? {
            continue;
        }
        store
            .remember(promotion.memory())
            .await
            .map_err(|error| EpisodePromotionError::Store(error.to_string()))?;
        written.push(promotion);
    }
    Ok(written)
}

async fn already_remembered(
    store: &dyn MemoryStore,
    draft: &MemoryDraft,
) -> Result<bool, EpisodePromotionError> {
    let query = MemoryQuery::new_truncating(draft.scope(), draft.content(), 8);
    let recalled = store
        .recall(&query)
        .await
        .map_err(|error| EpisodePromotionError::Store(error.to_string()))?;
    Ok(recalled
        .iter()
        .any(|memory| same_content(memory, draft.content())))
}

fn same_content(memory: &Memory, content: &str) -> bool {
    memory.content().trim() == content.trim()
}

/// 一条情节的"发生时间"，供调用方按时间窗挑选候选。
#[must_use]
pub fn episodes_since(episodes: &[Episode], since: DateTime<Utc>) -> Vec<Episode> {
    episodes
        .iter()
        .filter(|episode| episode.occurred_at() >= since)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mind::Episode;

    fn episode(
        summary: &str,
        salience: f32,
        emotional_weight: f32,
        unresolved: bool,
        participants: usize,
    ) -> Episode {
        Episode::new(
            EpisodeId::new(),
            MindScope::Person {
                person_id: crate::PersonId::new(),
            },
            (0..participants).map(|_| crate::PersonId::new()).collect(),
            Vec::new(),
            summary,
            salience,
            emotional_weight,
            unresolved,
            MindSource::Experience,
            Utc::now(),
            Utc::now(),
        )
        .expect("valid episode")
    }

    fn tuning() -> EncodingTuning {
        EncodingTuning::default()
    }

    /// **平铺直叙的一天不该自动变成长期记忆。**
    #[test]
    fn a_mundane_episode_is_not_promoted() {
        let dull = episode("今天下午在群里闲聊了几句", 0.2, 0.0, false, 0);
        let promotions = promote_episodes(
            std::slice::from_ref(&dull),
            EpisodePromotionContext::default(),
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .expect("valid batch");
        assert!(
            promotions.is_empty(),
            "没什么分量的一天不该被记住：{promotions:?}"
        );
    }

    /// **有分量、还没了结的经历必须被升格**，而且落库之后是一条能回忆起来的记忆。
    #[test]
    fn an_unfinished_and_felt_experience_becomes_a_memory() {
        let heavy = episode("她说要辞职，但还没决定", 0.9, -0.8, true, 1);
        let promotions = promote_episodes(
            std::slice::from_ref(&heavy),
            EpisodePromotionContext::new(0.8).expect("valid"),
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .expect("valid batch");
        let promotion = promotions.first().expect("这段经历该被记住");
        assert_eq!(promotion.episode_id(), heavy.id());
        assert_eq!(promotion.memory().kind(), MemoryKind::Event);
        assert_eq!(promotion.memory().content(), heavy.summary());
        assert_eq!(
            promotion.memory().scope(),
            memory_scope_of(heavy.scope()),
            "作用域必须跟着情节走"
        );
        assert!(promotion.memory().importance() > 0);
        assert!(promotion.memory().tags().contains(&"episode".to_owned()));
        assert!(
            promotion
                .memory()
                .tags()
                .contains(&crate::CONTEXT_DIRECT_TAG.to_owned()),
            "person-scoped episode should record context: {:?}",
            promotion.memory().tags()
        );
        assert!(
            promotion
                .memory()
                .tags()
                .iter()
                .all(|tag| !tag.starts_with(crate::SPEAKER_TAG_PREFIX)),
            "promotion must not invent a speaker: {:?}",
            promotion.memory().tags()
        );
    }

    /// 同一个作用域的情节折出来的记忆必须能通过 `MemoryDraft` 的校验——
    /// 也就是说它是一条**真的写得进去**的记忆，不是个中间产物。
    #[test]
    fn a_promoted_draft_is_a_valid_memory() {
        let heavy = episode("他说下周把东西寄过来", 0.8, 0.6, true, 2);
        let promotions = promote_episodes(
            &[heavy],
            EpisodePromotionContext::default(),
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .expect("valid batch");
        let draft = promotions.first().expect("该被记住").memory().clone();
        draft.validate().expect("升格出来的草稿必须自洽");
        crate::Memory::from_draft(crate::MemoryId::new(), &draft, Utc::now())
            .expect("升格出来的草稿必须能变成一条记忆");
        // **来源必须标成 Experience。** 不标的话这条记忆日后被引用时会落到"来源不明"
        // 那一档；标错的后果更直接——它决定证据强度（0.7 还是保守档）。
        assert_eq!(
            draft.source(),
            Some(crate::MindSource::Experience),
            "情节升格成的记忆，来源就是她自己的经历"
        );
    }

    /// **同一件事被写成四条情节，只升格成一条记忆。**
    ///
    /// 不是"惩罚到不记"——情节已经是一次固化的产物，同一件事反复出现通常说明
    /// 它更要紧。去重发生在分组，而不是发生在强度上。
    #[test]
    fn the_same_experience_never_becomes_four_memories() {
        let once = episode("他终于把那份材料发过来了", 0.8, 0.7, true, 1);
        let four_times: Vec<Episode> = (0..4)
            .map(|_| episode("他终于把那份材料发过来了", 0.8, 0.7, true, 1))
            .collect();
        let context = EpisodePromotionContext::default();

        let single = promote_episodes(
            std::slice::from_ref(&once),
            context,
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .expect("valid batch");
        let repeated = promote_episodes(&four_times, context, tuning(), MAX_EPISODE_PROMOTIONS)
            .expect("valid batch");

        assert_eq!(repeated.len(), 1, "四条同摘要的情节只能升格成一条记忆");
        assert_eq!(single.len(), 1);
        assert_eq!(
            repeated[0].strength().strength(),
            single[0].strength().strength(),
            "去重不该顺手把强度也削掉"
        );
    }

    /// 同一批里去重时留下的是**分量最重**的那条，不是最先出现的那条。
    #[test]
    fn deduplication_keeps_the_heaviest_of_a_group() {
        let light = episode("同一件事，但记得轻", 0.4, 0.1, false, 1);
        let heavy = episode("同一件事，但记得轻", 0.95, 0.9, true, 1);
        let promotions = promote_episodes(
            &[light, heavy.clone()],
            EpisodePromotionContext::default(),
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .expect("valid batch");
        assert_eq!(promotions.len(), 1);
        assert_eq!(promotions[0].episode_id(), heavy.id());
    }

    /// 一趟最多升格这么几条，而且按分量从重到轻取。
    #[test]
    fn a_pass_is_bounded_and_takes_the_heaviest_first() {
        let mut batch = Vec::new();
        for index in 0..12 {
            batch.push(episode(
                &format!("第 {index} 件有分量的事，各有各的细节"),
                0.5 + (index as f32) * 0.04,
                0.9,
                true,
                2,
            ));
        }
        let promotions = promote_episodes(
            &batch,
            EpisodePromotionContext::default(),
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .expect("valid batch");
        assert_eq!(promotions.len(), MAX_EPISODE_PROMOTIONS);
        for window in promotions.windows(2) {
            assert!(
                window[0].strength().strength() >= window[1].strength().strength(),
                "必须从重到轻"
            );
        }
    }

    /// 上限之外要多少都给不出来：一次反思不能把之后几天的上下文一次灌满。
    #[test]
    fn the_limit_cannot_be_raised_past_the_bound() {
        let heavy = episode("一件很重的事", 1.0, 1.0, true, 3);
        let batch = vec![heavy; 1];
        let promotions = promote_episodes(
            &batch,
            EpisodePromotionContext::default(),
            tuning(),
            MAX_EPISODE_PROMOTIONS + 100,
        )
        .expect("valid batch");
        assert!(promotions.len() <= MAX_EPISODE_PROMOTIONS);
        let none = promote_episodes(&batch, EpisodePromotionContext::default(), tuning(), 0)
            .expect("valid batch");
        assert!(none.is_empty(), "limit=0 就是这一趟不升格");
    }

    #[test]
    fn the_context_is_validated_instead_of_trusted() {
        assert!(EpisodePromotionContext::new(0.5).is_ok());
        assert!(matches!(
            EpisodePromotionContext::new(f32::NAN),
            Err(EpisodePromotionError::OutOfRange { .. })
        ));
        assert!(matches!(
            EpisodePromotionContext::new(1.5),
            Err(EpisodePromotionError::OutOfRange { .. })
        ));
    }

    #[test]
    fn scopes_survive_the_promotion() {
        let global = Episode::new(
            EpisodeId::new(),
            MindScope::Global,
            Vec::new(),
            Vec::new(),
            "全局的一件事，值得记住",
            0.9,
            0.9,
            true,
            MindSource::Reflection,
            Utc::now(),
            Utc::now(),
        )
        .expect("valid episode");
        assert_eq!(memory_scope_of(global.scope()), MemoryScope::Global);
        // 情节自己的模式版本由 `Episode` 管；这里只确认升格不改它。
        assert_eq!(global.summary(), "全局的一件事，值得记住");
    }

    /// 会往返的记忆 store（只实现升格这条路用到的两个方法）。
    #[derive(Default)]
    struct RecordingMemoryStore {
        written: std::sync::Mutex<Vec<MemoryDraft>>,
        existing: std::sync::Mutex<Vec<Memory>>,
    }

    impl RecordingMemoryStore {
        fn with_existing(memories: Vec<Memory>) -> Self {
            Self {
                written: std::sync::Mutex::new(Vec::new()),
                existing: std::sync::Mutex::new(memories),
            }
        }

        fn written(&self) -> Vec<MemoryDraft> {
            self.written.lock().expect("written lock").clone()
        }
    }

    impl MemoryStore for RecordingMemoryStore {
        fn remember<'a>(
            &'a self,
            draft: &'a MemoryDraft,
        ) -> crate::platform::ports::MemoryStoreFuture<'a, Memory> {
            Box::pin(async move {
                self.written
                    .lock()
                    .expect("written lock")
                    .push(draft.clone());
                Memory::from_draft(crate::MemoryId::new(), draft, Utc::now()).map_err(|error| {
                    crate::MemoryStoreError::InvalidRequest {
                        reason: error.to_string(),
                    }
                })
            })
        }

        fn recall<'a>(
            &'a self,
            _query: &'a MemoryQuery,
        ) -> crate::platform::ports::MemoryStoreFuture<'a, Vec<Memory>> {
            Box::pin(async move { Ok(self.existing.lock().expect("existing lock").clone()) })
        }

        fn forget(
            &self,
            _scope: MemoryScope,
            _id: crate::MemoryId,
        ) -> crate::platform::ports::MemoryStoreFuture<'_, bool> {
            Box::pin(async { Ok(false) })
        }
    }

    /// **升格真的写进长期记忆**——这是"经历 → 记忆"这条链的最后一环。
    #[tokio::test]
    async fn promotion_writes_what_it_promised() {
        let store = RecordingMemoryStore::default();
        let heavy = episode("她说要辞职，但还没决定", 0.9, -0.8, true, 1);
        let written = promote_episodes_into(
            std::slice::from_ref(&heavy),
            &store,
            EpisodePromotionContext::new(0.8).expect("valid"),
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .await
        .expect("升格不该失败");
        assert_eq!(written.len(), 1);
        let drafts = store.written();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].content(), heavy.summary());
        assert_eq!(drafts[0].kind(), MemoryKind::Event);
    }

    /// 已经在长期记忆里的那件事，不再升格第二遍。
    #[test]
    fn an_already_remembered_experience_is_not_written_again() {
        // 用同一条摘要先造一条"已有的记忆"，升格时必须被查重挡住。
        let heavy = episode("她说要辞职，但还没决定", 0.9, -0.8, true, 1);
        let promotions = promote_episodes(
            std::slice::from_ref(&heavy),
            EpisodePromotionContext::new(0.8).expect("valid"),
            tuning(),
            MAX_EPISODE_PROMOTIONS,
        )
        .expect("valid batch");
        let existing =
            Memory::from_draft(crate::MemoryId::new(), promotions[0].memory(), Utc::now())
                .expect("valid memory");
        let store = RecordingMemoryStore::with_existing(vec![existing]);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let written = runtime
            .block_on(promote_episodes_into(
                &[heavy],
                &store,
                EpisodePromotionContext::new(0.8).expect("valid"),
                tuning(),
                MAX_EPISODE_PROMOTIONS,
            ))
            .expect("升格不该失败");
        assert!(written.is_empty(), "已经在记忆里的事不该被再写一遍");
        assert!(store.written().is_empty());
    }

    /// 时间窗挑选：只升格这一段时间里发生的情节。
    #[test]
    fn episodes_since_filters_by_occurrence() {
        let now = Utc::now();
        let old = Episode::new(
            EpisodeId::new(),
            MindScope::Global,
            Vec::new(),
            Vec::new(),
            "很久以前的一件事",
            0.9,
            0.9,
            true,
            MindSource::Experience,
            now - chrono::Duration::days(30),
            now - chrono::Duration::days(30),
        )
        .expect("valid episode");
        let fresh = Episode::new(
            EpisodeId::new(),
            MindScope::Global,
            Vec::new(),
            Vec::new(),
            "刚刚发生的一件事",
            0.9,
            0.9,
            true,
            MindSource::Experience,
            now,
            now,
        )
        .expect("valid episode");
        let window = episodes_since(&[old, fresh.clone()], now - chrono::Duration::hours(1));
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].id(), fresh.id());
    }
}
