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
    AffectStore, MemoryKind, MotiveCriterion, PersonId, ProactiveCandidate, ProactiveContext,
    ProactiveTuning, ProactiveValidationError,
};

const MAX_PROJECTED_MEMORIES: usize = 16;
/// "值得主动打扰一个人"的显著度门槛。
///
/// 2026-09-19 从 45 降到 38：两条表达路径（主动开口 / 回话）合流成同一套
/// [`yunxi_core::ExpressionWeights`] 之后，显著度的刻度换成了**冲动本身**
/// （`impulse × 100`）。旧公式里"有据可依 +20"与"闲了很久 +20"是两个平摊的
/// 加项，加权平均按权重把它们折了进去，于是同一个候选在新刻度上系统性偏低
/// 约 10 分。门槛跟着刻度搬——而不是把权重往回调去复刻旧的合成分。
///
/// 线上的锚点：到点的跟进约 53、关怀约 52、回应约 45、分享约 41、好奇约 40。
const MINIMUM_SALIENCE: u8 = 38;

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

/// 情境好奇与人设好奇的合成：**加权，不是相加**。
///
/// 为什么人设只能拿两成：人设值对所有候选人相同、没有分辨力。把它直接当
/// `curiosity` 分数时，"情绪一抖门就翻面"——生产 `curiosity_level = 6`
/// （×10 = 60 < 门限 75）本来永远不成立，而 mood=`curious` 会给它 **+2**
/// （`mood_system`），于是 80 ≥ 75，开不开门完全由一次情绪抖动决定（2026-09-16
/// 生产实测）。
///
/// 0.8/0.2 的判据是**结构性的，不是调出来的**：门限默认 75，而人设单独最高只给
/// 20 分，所以它永远不可能自己打开这一支（`personality_alone_never_opens_the_curiosity_gate`
/// 把这条钉住）。反过来，**只靠情境**要过线需要 ≈94；而 `affect.curiosity` 的可达上限
/// 约 87（目标值 = 0.5 + 0.24 问句 + 0.08 明确请求 + 0.05 附件，再按 0.08 的速率逼近），
/// 所以现实里能开门的是"情境接近上限 + 常人设"（87 + 6 → 82）。这一支本来就该难得开
/// 一次，真要更常开，应该调门限而不是把情境权重调低。
#[must_use]
fn blend_curiosity(situational: u8, personality_level: u8) -> u8 {
    let situational = u16::from(situational.min(100));
    let personality = u16::from(personality_level.min(10)) * 10;
    ((situational * 8 + personality * 2 + 5) / 10).min(100) as u8
}

/// 情境好奇 = max(这个人此刻的 `affect.curiosity` × 100，他名下未解问题/好奇的强度)。
///
/// 取 max 而不是相加：两者说的是同一件事的两面（"她此刻多想知道点什么"），相加会把
/// 同一份好奇数两遍。affect 读不到就按 0 处理——打分不该因为一次读取失败把这条链路
/// 带崩（`#删除我的数据` 之后没有 affect 行的人正是这种情形）。
pub(crate) async fn situational_curiosity(person_id: PersonId, mind_open_curiosity: u8) -> u8 {
    let from_affect = match crate::yunxi::affect_store() {
        Some(store) => match store.get(person_id).await {
            Ok(affect) => (affect.curiosity.clamp(0.0, 1.0) * 100.0).round() as u8,
            Err(error) => {
                kovi::log::debug!("Yunxi situational curiosity read failed: {error}");
                0
            }
        },
        None => 0,
    };
    from_affect.max(mind_open_curiosity.min(100))
}

/// 当前生效配置的判据表。
#[must_use]
pub(crate) fn configured_tuning() -> ProactiveTuning {
    tuning_from(crate::config::get().proactive().motive_scoring())
}

/// **宿主自己那两道全局闸门的读数**（只读快照，不改状态）。
///
/// 全局冷却与当日配额是部署级的限频（跨所有人），与 Core 按作用域记的冷却/配额
/// 是两个维度：前者归宿主（它才有那份持久化账本），后者归 Executive。把读数
/// 送进判定，是为了让"这一轮没开口"的理由在 Core 那边成为结构化输出，而不是
/// 消失在宿主的一段提前 return 里。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostGateReadings {
    pub(crate) cooldown_active: bool,
    pub(crate) daily_limit_reached: bool,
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

/// **一次主动开口要挂在 tick 事件上的三样读数。**
///
/// 它们就是 Core 的回合做判定所需要的全部宿主侧输入（`AutonomousConversationTickEvent`
/// 上的三个字段一一对应）。以前这里打包的是 `InitiativeRequest`——那个 DTO 存在的
/// 唯一理由是喂给宿主的专用判定 API，而那条路已经并进回合、整条删掉了。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrivateReachOutReadings {
    /// 这次开口冲着谁。**私聊主动那条的落点始终是一个人**，所以它单独带着，
    /// 而不是从候选里掏（群聊那条的候选没有落点人）。
    pub(crate) person_id: PersonId,
    pub(crate) context: ProactiveContext,
    pub(crate) candidate: ProactiveCandidate,
    pub(crate) tuning: ProactiveTuning,
}

/// **一次群聊开口要挂在 tick 事件上的三样读数。**
///
/// 与私聊那份的区别只有一个：**落点是一段会话，所以没有 `person_id`**。几条读数都是
/// 这个场合的公共事实——群最近的锚点、这个群闲了多久、以及"打扰这个群要付多少代价"
/// （世界模型给的场合读数，反过面就是她在那儿自不自在）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupReachOutReadings {
    pub(crate) context: ProactiveContext,
    pub(crate) candidate: ProactiveCandidate,
    pub(crate) tuning: ProactiveTuning,
}

/// 把"这个群此刻的样子 + 它最近发生了什么"折成 Core 的读数。
///
/// `venue_comfort`（`0..=100`）是宿主的**场合读数**：世界模型说"打扰这个群要付多少
/// 代价"，它的反面就是她在这儿开口有多自在。它同时进两项——熟悉度（社交需求与陌生感）
/// 与公开暴露（这个场合有多扎眼）：对一段会话说，这两件事本来就是同一份事实的两个
/// 名字。世界模型没开、或这个群没有场景行时给 `0`（保守的那一侧：按"不好插话"算）。
///
/// 与私聊那份一样：**它只做投影**，不判定、不发模型。
#[allow(clippy::too_many_arguments)]
pub(crate) fn project_group_reach_out(
    personality: &BotPersonality,
    memories: &[MessageAnchor],
    now: DateTime<Local>,
    system_load: u8,
    gates: HostGateReadings,
    venue_comfort: u8,
    tuning: ProactiveTuning,
) -> Result<GroupReachOutReadings, ProactiveValidationError> {
    let signals = project_signals(memories, now);
    // "这个群闲了多久"＝上一条真人消息到现在；没有锚点（读不到记忆）时按 0 算——
    // "读不到"不等于"闲了很久"，宁可不动这一项。
    let idle_hours = memories
        .iter()
        .map(|memory| {
            now.signed_duration_since(memory.occurred_at)
                .num_hours()
                .max(0)
        })
        .min()
        .unwrap_or(0)
        .min(i64::from(u16::MAX)) as u16;
    let candidate = ProactiveCandidate::new(
        None,
        venue_comfort.min(100),
        blend_curiosity(0, personality.curiosity_level),
        signals.memory_salience,
        signals.recent_event_salience,
        idle_hours,
    )?
    .with_venue_comfort(venue_comfort.min(100))?;
    let social_energy = ((u16::from(personality.energy_level.min(10))
        + u16::from(personality.social_confidence.min(10)))
        * 5) as u8;
    let context = ProactiveContext::new(social_energy, system_load, MINIMUM_SALIENCE)?
        .with_global_suppression(gates.cooldown_active, gates.daily_limit_reached);
    Ok(GroupReachOutReadings {
        context,
        candidate,
        tuning,
    })
}

/// 把"这个人此刻的样子 + 他名下最近的记忆锚点"折成 Core 的读数。
///
/// **它只做投影**：不碰存储、不发模型、也不判定。判定发生在 Core 的回合里
/// （见 `docs/proactive-into-expression-plan.md` §2）——她自己的状态（情绪、人格、
/// 关系、未结之事、预期压力、念头）只有那边有，宿主这边算不出来。
///
/// 参数偏多是有意的：每一项都是调用方已经解析好的事实，平铺出来比再包一层只有
/// 字段的结构体更好读、也更好单测——同文件的 `ProactiveCandidate::new` 出于同样
/// 的理由保留了这个例外。
#[allow(clippy::too_many_arguments)]
pub(crate) fn project_private_reach_out(
    person_id: PersonId,
    peer: &PeerSignals,
    personality: &BotPersonality,
    memories: &[MessageAnchor],
    mind_salience: u8,
    situational_curiosity: u8,
    now: DateTime<Local>,
    system_load: u8,
    gates: HostGateReadings,
    tuning: ProactiveTuning,
) -> Result<PrivateReachOutReadings, ProactiveValidationError> {
    let mut signals = project_signals(memories, now);
    signals.memory_salience = signals.memory_salience.max(mind_salience);
    let idle_hours = peer
        .last_private_interaction
        .map(|last| now.signed_duration_since(last).num_hours().max(0))
        .unwrap_or(0)
        .min(i64::from(u16::MAX)) as u16;
    // **"关心一下"的读数以前从来没有人喂过。** Core 那一支的形状、门槛、校验都在，
    // 但 `wellbeing_salience` 一直是 0，于是默认 `call_motives = ["check_in"]` 里的
    // 那一项永远匹配不上——"她自己起意问候一声"这条入口整条是静默的。
    // 规则（熟悉度 × 多久没私下说话）在 Core 的 `CheckInTuning` 里，这里只给读数。
    let familiarity = peer.relationship_level.min(10) * 10;
    let wellbeing_salience = yunxi_core::CheckInTuning::default().salience(familiarity, idle_hours);
    let candidate = ProactiveCandidate::new(
        Some(person_id),
        familiarity,
        blend_curiosity(situational_curiosity, personality.curiosity_level),
        signals.memory_salience,
        signals.recent_event_salience,
        idle_hours,
    )?
    .with_wellbeing_salience(wellbeing_salience)?;
    let social_energy = ((u16::from(personality.energy_level.min(10))
        + u16::from(personality.social_confidence.min(10)))
        * 5) as u8;
    // 宿主的两道全局闸门随读数一起进判定：Core 因此能答"没开口是因为全局冷却 /
    // 当日配额"，而不是让这一轮在宿主里被提前 return 掉。
    let context = ProactiveContext::new(social_energy, system_load, MINIMUM_SALIENCE)?
        .with_global_suppression(gates.cooldown_active, gates.daily_limit_reached);
    Ok(PrivateReachOutReadings {
        person_id,
        context,
        candidate,
        tuning,
    })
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
    use super::{HostGateReadings, MotiveScoringConfig, PeerSignals, project_private_reach_out};
    use crate::yunxi::bot_state::BotPersonality;
    use crate::yunxi::peer_context::{MessageAnchor, RelationSnapshot};
    use chrono::{Duration, Local};
    use yunxi_core::{MemoryKind, PersonId, ProactiveTuning};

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
            kind: MemoryKind::Conversation,
            proactive: false,
        }
    }

    /// 一条"够重、但不新近"的锚点。
    ///
    /// 两条表达路径合流之后显著度就是冲动本身，一个记忆锚点要够得着
    /// `MINIMUM_SALIENCE` 需要它在 0..=100 上足够靠上；而 `recent_event_salience`
    /// 在 72 小时之内会跟着一起抬起来，把动机推到 `React`。需要"只有 `Share`
    /// 这一条理由成立"的测试因此要把时间拨到窗口之外。
    fn old_memory(now: chrono::DateTime<Local>, content: &str, importance: u8) -> MessageAnchor {
        MessageAnchor {
            occurred_at: now - Duration::hours(96),
            ..memory(now, content, importance)
        }
    }

    /// **投影只带事实，不带判定。**
    ///
    /// 这条以前断言的是"动机是 Share"——那是 Core 的策略结论。判定搬回 runtime
    /// 之后，宿主这一层该被钉住的是它真正负责的那件事：一条够重但不新近的记忆锚点
    /// 让 `memory_salience` 抬起来、而 `recent_event_salience` 保持为 0（72 小时
    /// 之外不算"刚发生的事"）。动机由 Core 按这些事实去挑，见 `proactive::tests`。
    #[test]
    fn projection_carries_grounding_facts_without_deciding() {
        let now = Local::now();
        let request = project_private_reach_out(
            PersonId::new(),
            &peer(now),
            &personality(),
            &[old_memory(now, "这两天工作太累了，有点忙不过来", 80)],
            0,
            0,
            now,
            0,
            HostGateReadings {
                cooldown_active: false,
                daily_limit_reached: false,
            },
            ProactiveTuning::default(),
        )
        .expect("valid projection");
        assert_eq!(request.candidate.memory_salience(), 80);
        assert_eq!(
            request.candidate.recent_event_salience(),
            0,
            "九十六小时前的锚点不是\"刚发生的事\""
        );
    }

    #[test]
    fn profile_without_grounded_memory_carries_no_signal() {
        let now = Local::now();
        let request = project_private_reach_out(
            PersonId::new(),
            &peer(now),
            &personality(),
            &[],
            0,
            0,
            now,
            0,
            HostGateReadings {
                cooldown_active: false,
                daily_limit_reached: false,
            },
            ProactiveTuning::default(),
        )
        .expect("valid projection");
        assert_eq!(request.candidate.memory_salience(), 0);
        assert_eq!(request.candidate.recent_event_salience(), 0);
        assert_eq!(request.candidate.wellbeing_salience(), 0);
    }

    #[test]
    fn active_mind_salience_reaches_the_candidate_while_shadow_does_not() {
        let now = Local::now();
        let person_id = PersonId::new();
        let project = |mind_salience: u8| {
            project_private_reach_out(
                person_id,
                &peer(now),
                &personality(),
                &[],
                mind_salience,
                0,
                now,
                0,
                HostGateReadings {
                    cooldown_active: false,
                    daily_limit_reached: false,
                },
                ProactiveTuning::default(),
            )
            .expect("valid projection")
        };
        assert_eq!(project(0).candidate.memory_salience(), 0);
        assert_eq!(project(80).candidate.memory_salience(), 80);
    }

    /// 她自己主动发出去的开场白不是"新事实"，不能拿它给自己找下一个开口理由。
    #[test]
    fn her_own_proactive_lines_ground_nothing() {
        let now = Local::now();
        let mut anchor = memory(now, "主动发起话题: 今天天气不错呀", 60);
        anchor.proactive = true;
        let request = project_private_reach_out(
            PersonId::new(),
            &peer(now),
            &personality(),
            &[anchor],
            0,
            0,
            now,
            0,
            HostGateReadings {
                cooldown_active: false,
                daily_limit_reached: false,
            },
            ProactiveTuning::default(),
        )
        .expect("valid projection");
        assert_eq!(request.candidate.memory_salience(), 0);
        assert_eq!(request.candidate.recent_event_salience(), 0);
    }

    /// **群聊那条的读数：落点是一段会话，不是某个人。**
    ///
    /// 两个判据都钉在这里：候选**没有落点人**（带着一个人会让判定把账记到某个成员头上），
    /// 以及场合读数同时进"熟悉度"与"公开场合自在一档"——对一段会话说，这两件事本来就是
    /// 同一份事实的两个名字。宿主给的 `venue_comfort` 写错方向（该给代价却给了自在）
    /// 不会报错，只会让群里开口的频率悄悄反过来。
    #[test]
    fn group_projection_has_no_landing_person_and_carries_the_venue_reading() {
        let now = Local::now();
        let memories = vec![
            old_memory(now, "群里刚说完周末要去爬山，问有没有人一起", 70),
            memory(now, "另一个话题", 20),
        ];
        let readings = super::project_group_reach_out(
            &personality(),
            &memories,
            now,
            0,
            HostGateReadings {
                cooldown_active: false,
                daily_limit_reached: false,
            },
            80,
            ProactiveTuning::default(),
        )
        .expect("valid projection");

        assert_eq!(
            readings.candidate.person_id(),
            None,
            "群聊那条的落点是一段会话，没有落点人"
        );
        assert_eq!(readings.candidate.venue_comfort(), Some(80));
        assert_eq!(
            readings.candidate.familiarity(),
            80,
            "场合读数同时进熟悉度（对一段会话说，熟不熟与好不好插话是同一件事）"
        );
        assert_eq!(
            readings.candidate.memory_salience(),
            70,
            "公开锚点进记忆显著度"
        );
        assert_eq!(
            readings.candidate.idle_hours(),
            24,
            "闲了多久＝群里最近一条锚点到现在"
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

    /// 人设（哪怕 mood=`curious` 把它从 6 抬到 8）**单独永远过不了好奇门限**。
    ///
    /// 这是"情绪一抖门就翻面"的回归判据：旧写法直接把 `curiosity_level × 10` 当分数
    /// 喂进去，于是 80 ≥ 75 就开门，开不开门完全由一次情绪抖动决定。
    #[test]
    fn personality_alone_never_opens_the_curiosity_gate() {
        let threshold = crate::config::ProactiveConfig::default()
            .motive_scoring()
            .curiosity_salience();
        for level in 0..=10_u8 {
            let blended = super::blend_curiosity(0, level);
            assert!(
                blended < threshold,
                "人设单独给到 {blended}（level={level}），不该够到门限 {threshold}"
            );
        }
        // 只靠情境要过线需要 ≈94（0.8×94 = 75.2），而 affect 的可达上限约 87——
        // 所以现实里能开门的是"情境接近上限 + 常人设"（87 + 6 → 82）。
        assert!(super::blend_curiosity(94, 0) >= threshold);
        assert!(super::blend_curiosity(87, 6) >= threshold);
        // 情境一般水平（70）配常人设也**开不了**：这一支难得开一次是有意的。
        assert!(super::blend_curiosity(70, 6) < threshold);
    }

    /// 加权而不是相加：两边都拉满也只到 100，同一份好奇不会被数两遍。
    #[test]
    fn curiosity_blend_is_weighted_not_summed() {
        assert_eq!(super::blend_curiosity(0, 0), 0);
        assert_eq!(super::blend_curiosity(100, 10), 100);
        // 情境 50、人设满分（100）→ 0.8×50 + 0.2×100 = 60，而不是 150。
        assert_eq!(super::blend_curiosity(50, 10), 60);
    }
}
