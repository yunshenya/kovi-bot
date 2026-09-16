//! Host-side projection into the platform-neutral Core proactive model.
//!
//! 这一层只做一件事：把"她此刻的状态 + 这个人的关系 + 最近的记忆锚点"折成 Core 的
//! `ProactiveCandidate`，然后交给 Core 的 `ProactiveSystem` 决定要不要开口。
//!
//! **它不碰任何存储**，输入全是已经解析好作用域的 Core 投影类型（
//! `yunxi::peer_context`）：这样"读哪个字段才是真相"只有一处答案，而这个函数
//! 可以在没有数据库的情况下被单测覆盖。

use crate::config::MotiveScoringConfig;
use crate::yunxi::bot_state::BotPersonality;
use crate::yunxi::peer_context::{MessageAnchor, RelationSnapshot};
use chrono::{DateTime, Local};
use yunxi_core::{
    MemoryKind, MotiveCriterion, PersonId, ProactiveCandidate, ProactiveContext, ProactiveDecision,
    ProactiveOpportunity, ProactiveSystem, ProactiveTuning, ProactiveValidationError,
};

const MAX_PROJECTED_MEMORIES: usize = 16;
const MINIMUM_SALIENCE: u8 = 45;

/// 把配置里的判据表折成 Core 的纯数据。
///
/// 这是**配置 → Core 的唯一入口**：阈值只有一个答案（配置），而 Core 仍然不读配置、
/// 可以脱离配置文件被单测覆盖。
#[must_use]
pub(crate) fn tuning_from(scoring: &MotiveScoringConfig) -> ProactiveTuning {
    ProactiveTuning::new(
        MotiveCriterion::new(scoring.follow_up_salience(), scoring.follow_up_divisor()),
        scoring.follow_up_base(),
        MotiveCriterion::new(scoring.check_in_salience(), scoring.check_in_divisor()),
        MotiveCriterion::new(scoring.react_salience(), scoring.react_divisor()),
        MotiveCriterion::new(scoring.share_salience(), scoring.share_divisor()),
        MotiveCriterion::new(scoring.curiosity_salience(), scoring.curiosity_divisor()),
    )
}

/// 当前生效配置的判据表。
#[must_use]
pub(crate) fn configured_tuning() -> ProactiveTuning {
    tuning_from(crate::config::get().proactive().motive_scoring())
}

/// 主动判据要的这个人的状态。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PeerSignals {
    /// 关系等级 0..=10（由 Core 的信任维度反投影，用于打分）。
    pub(crate) relationship_level: u8,
    /// 最近一次私下互动；`None`＝从没私下聊过。
    pub(crate) last_private_interaction: Option<DateTime<Local>>,
}

impl PeerSignals {
    /// 从 Core 的关系快照 + 事实推导出的最近互动时间组装。
    #[must_use]
    pub(crate) fn new(
        relation: RelationSnapshot,
        last_private_interaction: Option<DateTime<Local>>,
    ) -> Self {
        Self {
            relationship_level: relation.relationship_level,
            last_private_interaction,
        }
    }
}

pub(crate) fn project_private_opportunity(
    person_id: PersonId,
    peer: &PeerSignals,
    personality: &BotPersonality,
    memories: &[MessageAnchor],
    mind_salience: u8,
    now: DateTime<Local>,
    system_load: u8,
    tuning: ProactiveTuning,
) -> Result<Option<ProactiveOpportunity>, ProactiveValidationError> {
    let mut signals = project_signals(memories, now);
    signals.memory_salience = signals.memory_salience.max(mind_salience);
    let idle_hours = peer
        .last_private_interaction
        .map(|last| now.signed_duration_since(last).num_hours().max(0))
        .unwrap_or(0)
        .min(i64::from(u16::MAX)) as u16;
    let candidate = ProactiveCandidate::new(
        person_id,
        peer.relationship_level.min(10) * 10,
        personality.curiosity_level.min(10) * 10,
        signals.memory_salience,
        signals.recent_event_salience,
        idle_hours,
    )?;
    let social_energy = ((u16::from(personality.energy_level.min(10))
        + u16::from(personality.social_confidence.min(10)))
        * 5) as u8;
    let context = ProactiveContext::new(social_energy, system_load, MINIMUM_SALIENCE)?;

    match ProactiveSystem.decide_with(context, &[candidate], tuning)? {
        ProactiveDecision::ReachOut(opportunity) => Ok(Some(opportunity)),
        ProactiveDecision::Silent(_) => Ok(None),
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ProjectedSignals {
    memory_salience: u8,
    recent_event_salience: u8,
}

fn project_signals(memories: &[MessageAnchor], now: DateTime<Local>) -> ProjectedSignals {
    let mut signals = ProjectedSignals::default();
    for memory in memories
        .iter()
        .take(MAX_PROJECTED_MEMORIES)
        .filter(|memory| is_grounded_memory(memory))
    {
        // Core 的重要度是 0..=100，而 `ProactiveCandidate` 的刻度是 0..=100——
        // legacy 那套是 0..=10 再 ×10，迁移时重要度已经 ×10，所以这里不再乘。
        let importance = memory.importance.min(100);
        signals.memory_salience = signals.memory_salience.max(importance);
        let age_hours = now
            .signed_duration_since(memory.occurred_at)
            .num_hours()
            .max(0);
        if age_hours <= 72 {
            let type_bonus = u8::from(matches!(memory.kind, MemoryKind::Event)) * 20;
            signals.recent_event_salience = signals
                .recent_event_salience
                .max(importance.saturating_add(type_bonus).min(100));
        }
    }
    signals
}

/// 一条记忆够不够"有据可依"去支撑一次主动开口。
///
/// 三条排除：她自己主动发出去的开场白（`proactive` 标签，不是新事实）、不是对话/事件的
/// 记录（档案与事实是语气材料，不是"刚才发生了什么"）、太短或就是她自己的话。
fn is_grounded_memory(memory: &MessageAnchor) -> bool {
    if memory.proactive || !matches!(memory.kind, MemoryKind::Conversation | MemoryKind::Event) {
        return false;
    }
    let content = memory.content.trim();
    content.chars().count() >= 8 && !content.starts_with("芸汐:") && !content.starts_with("芸汐：")
}

#[cfg(test)]
mod tests {
    use super::{MotiveScoringConfig, PeerSignals, project_private_opportunity};
    use crate::yunxi::bot_state::BotPersonality;
    use crate::yunxi::peer_context::{MessageAnchor, RelationSnapshot};
    use chrono::{Duration, Local};
    use yunxi_core::{MemoryKind, PersonId, ProactiveMotive, ProactiveTuning};

    fn personality() -> BotPersonality {
        BotPersonality {
            current_mood: "neutral".to_string(),
            mood_intensity: 5,
            energy_level: 7,
            social_confidence: 7,
            curiosity_level: 8,
            last_mood_change: Local::now(),
            personality_traits: Vec::new(),
        }
    }

    fn peer(now: chrono::DateTime<Local>) -> PeerSignals {
        PeerSignals::new(
            RelationSnapshot {
                relationship_level: 7,
                trust: 6.0 / 9.0,
                familiarity: 0.5,
                affinity: 0.3,
            },
            Some(now - Duration::hours(24)),
        )
    }

    fn memory(now: chrono::DateTime<Local>, content: &str, importance: u8) -> MessageAnchor {
        MessageAnchor {
            content: content.to_string(),
            occurred_at: now - Duration::hours(24),
            importance,
            tags: Vec::new(),
            kind: MemoryKind::Conversation,
            proactive: false,
        }
    }

    #[test]
    fn natural_language_content_does_not_override_structured_signal_type() {
        let now = Local::now();
        let opportunity = project_private_opportunity(
            PersonId::new(),
            &peer(now),
            &personality(),
            &[memory(now, "这两天工作太累了，有点忙不过来", 50)],
            0,
            now,
            0,
            ProactiveTuning::default(),
        )
        .expect("valid projection")
        .expect("grounded opportunity");
        assert_eq!(opportunity.motive(), ProactiveMotive::Share);
    }

    #[test]
    fn profile_without_grounded_memory_stays_silent() {
        let now = Local::now();
        assert!(
            project_private_opportunity(
                PersonId::new(),
                &peer(now),
                &personality(),
                &[],
                0,
                now,
                0,
                ProactiveTuning::default(),
            )
            .expect("valid projection")
            .is_none()
        );
    }

    #[test]
    fn active_mind_salience_can_ground_a_candidate_while_shadow_cannot() {
        let now = Local::now();
        let person_id = PersonId::new();
        let shadow = project_private_opportunity(
            person_id,
            &peer(now),
            &personality(),
            &[],
            0,
            now,
            0,
            ProactiveTuning::default(),
        )
        .expect("valid shadow projection");
        let active = project_private_opportunity(
            person_id,
            &peer(now),
            &personality(),
            &[],
            80,
            now,
            0,
            ProactiveTuning::default(),
        )
        .expect("valid active projection");

        assert!(shadow.is_none());
        assert!(active.is_some());
    }

    /// 她自己主动发出去的开场白不是"新事实"，不能拿它给自己找下一个开口理由。
    #[test]
    fn her_own_proactive_lines_cannot_ground_a_new_reach_out() {
        let now = Local::now();
        let mut anchor = memory(now, "主动发起话题: 今天天气不错呀", 60);
        anchor.proactive = true;
        assert!(
            project_private_opportunity(
                PersonId::new(),
                &peer(now),
                &personality(),
                &[anchor],
                0,
                now,
                0,
                ProactiveTuning::default(),
            )
            .expect("valid projection")
            .is_none()
        );
    }

    /// 配置默认值必须与 Core 的默认判据表逐项一致。
    ///
    /// 这是"判据只是从常量搬进配置、没有顺手改行为"的判据：两边一旦漂移，行为会在
    /// 没人察觉的情况下改变（配置默认值赢，而代码常量看起来还是"原值"）。
    #[test]
    fn config_defaults_match_the_core_default_tuning() {
        assert_eq!(
            super::tuning_from(&MotiveScoringConfig::default()),
            ProactiveTuning::default()
        );
    }
}
