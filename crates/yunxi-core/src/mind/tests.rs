use super::*;
use crate::{
    ConversationId, ConversationKind, DecisionDisposition, EventPriority, EventScope,
    MessageContent, MessageId, MessageReceivedEvent, PersonId, PlannerInput, PlannerStateSnapshot,
    ProspectiveMemoryEvent, WorldEvent, WorldEventKind,
};
use chrono::{Duration, TimeZone, Utc};
use std::sync::Arc;

fn now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 26, 12, 0, 0)
        .single()
        .expect("fixed test timestamp")
}

fn direct_event(person_id: PersonId, conversation_id: ConversationId, text: &str) -> WorldEvent {
    WorldEvent::message_received(
        EventPriority::Normal,
        MessageReceivedEvent {
            message_id: MessageId::new(),
            conversation_id,
            sender: person_id,
            content: MessageContent::text(text),
            reply_to: None,
            timestamp: now(),
            conversation_kind: ConversationKind::Direct,
            addressed_to_agent: true,
            replies_to_agent: false,
            continuation_to_agent: false,
            stop_requested: false,
            explicit_request: true,
            visible_reply_allowed: true,
        },
    )
}

fn casual_direct_event(
    person_id: PersonId,
    conversation_id: ConversationId,
    text: &str,
) -> WorldEvent {
    let WorldEventKind::MessageReceived(mut message) =
        direct_event(person_id, conversation_id, text)
            .kind()
            .clone()
    else {
        unreachable!()
    };
    message.addressed_to_agent = false;
    message.explicit_request = false;
    WorldEvent::message_received(EventPriority::Normal, message)
}

fn active_snapshot(
    beliefs: &[Belief],
    preferences: &[Preference],
    interests: &[Interest],
    questions: &[OpenQuestion],
    agenda: &[AgendaItem],
) -> MindSnapshot {
    MindSnapshot::new(
        Some(SelfModelSnapshot::from_model(&SelfModel::seed_yunxi(now())).expect("self model")),
        beliefs
            .iter()
            .map(BeliefSnapshot::try_from)
            .collect::<Result<Vec<_>, _>>()
            .expect("belief snapshots"),
        preferences
            .iter()
            .map(PreferenceSnapshot::try_from)
            .collect::<Result<Vec<_>, _>>()
            .expect("preference snapshots"),
        interests
            .iter()
            .map(InterestSnapshot::try_from)
            .collect::<Result<Vec<_>, _>>()
            .expect("interest snapshots"),
        questions
            .iter()
            .map(OpenQuestionSnapshot::try_from)
            .collect::<Result<Vec<_>, _>>()
            .expect("question snapshots"),
        agenda
            .iter()
            .map(AgendaItemSnapshot::try_from)
            .collect::<Result<Vec<_>, _>>()
            .expect("agenda snapshots"),
        Vec::new(),
        MindInfluenceMode::Active,
        1,
        now(),
    )
    .expect("active snapshot")
}

fn projected(event: WorldEvent, snapshot: MindSnapshot) -> MindDecisionProjection {
    let input = PlannerInput::new(event, PlannerStateSnapshot::empty()).with_mind(snapshot);
    let baseline = match input.event.kind() {
        WorldEventKind::MessageReceived(message)
            if message.conversation_kind == ConversationKind::Group
                && !message.addressed_to_agent
                && !message.replies_to_agent
                && !message.explicit_request =>
        {
            DecisionDisposition::Silent
        }
        _ => DecisionDisposition::Reply,
    };
    MindDecisionProjection::for_input(&input, baseline)
}

/// Core **不认识**任何宿主的命令前缀。`#` 开头的正文只是一条普通消息，它归不归
/// 可见回复回合由宿主用中性字段表达（`visible_reply_allowed`）。
///
/// 这条守的是判据泄漏：Core 曾经在两处硬编码 `starts_with('#')`（本文件所在的
/// Mind 投影与 `model/intrinsic`），而 `planner.rs` 自己声明"命令前缀由宿主在提交
/// 事件或做计划时收窄"。对第二个没有 `#` 命令的宿主（`apps/yunxi-cli` 全仓 0 处
/// `#`），`## 计划`、`#话题` 这类正常消息会被静默吞掉，宿主还没有开关能关掉它。
#[test]
fn a_hash_prefixed_message_is_not_silenced_by_core_itself() {
    let projection = projected(
        direct_event(PersonId::new(), ConversationId::new(), "#这不是命令"),
        active_snapshot(&[], &[], &[], &[], &[]),
    );
    assert_eq!(
        projection.disposition(),
        DecisionDisposition::Reply,
        "带 # 的普通消息照旧该回：前缀归宿主，Core 不按它降级"
    );

    // 宿主说"这条别回"时（中性字段），Core 仍然照办——收窄的通道没有被删掉。
    let refusal = WorldEvent::message_received(
        EventPriority::Normal,
        MessageReceivedEvent {
            message_id: MessageId::new(),
            conversation_id: ConversationId::new(),
            sender: PersonId::new(),
            content: MessageContent::text("#禁言"),
            reply_to: None,
            timestamp: now(),
            conversation_kind: ConversationKind::Direct,
            addressed_to_agent: true,
            replies_to_agent: false,
            continuation_to_agent: false,
            stop_requested: false,
            explicit_request: true,
            visible_reply_allowed: false,
        },
    );
    let projection = projected(refusal, active_snapshot(&[], &[], &[], &[], &[]));
    assert_eq!(projection.disposition(), DecisionDisposition::Silent);
}

#[test]
fn scenario_a_belief_conflict_shapes_but_does_not_override_explicit_reply() {
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "Rust 的严格类型系统总体有价值",
        0.8,
        0.8,
        BeliefSource::Experience,
        Vec::new(),
        None,
        now(),
    )
    .expect("belief");
    let projection = projected(
        direct_event(
            PersonId::new(),
            ConversationId::new(),
            "Rust 就是一坨垃圾，对吧？",
        ),
        active_snapshot(&[belief], &[], &[], &[], &[]),
    );

    assert_eq!(projection.disposition(), DecisionDisposition::Reply);
    assert!(
        !projection.would_disagree(),
        "Core does not infer opposition from phrase lists"
    );
    assert!(projection.belief_conflicts().is_empty());
    assert!(
        !projection
            .reason_tags()
            .contains(&MindReasonTag::BeliefConflict)
    );
}

#[test]
fn strong_belief_does_not_claim_disagreement_when_user_is_aligned_or_unrelated() {
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "Rust 的严格类型系统总体有价值",
        0.9,
        0.8,
        BeliefSource::Experience,
        Vec::new(),
        None,
        now(),
    )
    .expect("belief");
    let snapshot = active_snapshot(&[belief], &[], &[], &[], &[]);

    let aligned = projected(
        direct_event(
            PersonId::new(),
            ConversationId::new(),
            "我也觉得 Rust 的严格类型系统很有价值。",
        ),
        snapshot.clone(),
    );
    assert!(!aligned.would_disagree());
    assert!(
        !aligned
            .reason_tags()
            .contains(&MindReasonTag::BeliefConflict)
    );

    let unrelated = projected(
        direct_event(
            PersonId::new(),
            ConversationId::new(),
            "PostgreSQL 的错误信息有时很糟糕。",
        ),
        snapshot,
    );
    assert!(!unrelated.would_disagree());
    assert!(
        !unrelated
            .reason_tags()
            .contains(&MindReasonTag::BeliefConflict)
    );
}

#[test]
fn scenario_b_reliable_counter_evidence_can_reduce_belief_confidence() {
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "A 是当前最可靠的方案",
        0.7,
        0.6,
        BeliefSource::Experience,
        Vec::new(),
        None,
        now(),
    )
    .expect("belief");
    let counter_evidence = EvidenceRef::new(
        EvidenceKind::Event(crate::EventId::new()),
        EvidencePolarity::Contradicts,
        1.0,
        now() + Duration::minutes(1),
    )
    .expect("counter evidence");
    let revised = belief
        .apply_delta(
            -0.2,
            -0.1,
            &[counter_evidence],
            now() + Duration::minutes(1),
        )
        .expect("belief revision");

    assert!((revised.confidence() - 0.5).abs() < f32::EPSILON);
    assert!(revised.stability() < belief.stability());
    assert_eq!(revised.contradiction_count(), 1);
}

#[test]
fn self_model_consolidation_advances_version_and_settles_without_unbundling() {
    let now = Utc::now();
    let base = SelfModel::seed_yunxi(now);
    let consolidated = base
        .with_consolidated(now + chrono::Duration::days(30), 1.0)
        .expect("consolidated self model stays valid");
    assert_eq!(consolidated.version(), base.version() + 1);
    // Trait stability settles upward (persona becomes more settled), strength
    // stays anchored, and the count/set of traits is preserved.
    assert_eq!(consolidated.traits().len(), base.traits().len());
    for (before, after) in base.traits().iter().zip(consolidated.traits()) {
        assert_eq!(before.strength(), after.strength());
        assert!(after.stability() >= before.stability());
    }
    // Values crystallise slightly but stay within bounds.
    assert!(consolidated.values().honesty() >= base.values().honesty());
    assert!(consolidated.values().honesty() <= 1.0);
}

#[test]
fn scenario_c_self_model_without_belief_or_preference_does_not_invent_an_opinion() {
    let snapshot = active_snapshot(&[], &[], &[], &[], &[]);
    let projection = projected(
        direct_event(
            PersonId::new(),
            ConversationId::new(),
            "你更喜欢 A 还是 B？",
        ),
        snapshot.clone(),
    );

    assert!(snapshot.beliefs().is_empty());
    assert!(snapshot.preferences().is_empty());
    assert!(!projection.would_disagree());
    assert!(projection.reason_tags().is_empty());
    assert_eq!(projection.disposition(), DecisionDisposition::Reply);
}

#[test]
fn scenario_d_curiosity_agenda_does_not_interrupt_the_current_request() {
    let agenda = AgendaItem::new(
        AgendaItemId::new(),
        MindScope::Person {
            person_id: PersonId::new(),
        },
        AgendaSubject::Curiosity(CuriosityId::new()),
        0.95,
        0.95,
        0.5,
        AgendaSource::Curiosity,
        now(),
    )
    .expect("curiosity agenda");
    let projection = projected(
        direct_event(
            PersonId::new(),
            ConversationId::new(),
            "我最近换工作了，先帮我看下这段代码。",
        ),
        active_snapshot(&[], &[], &[], &[], &[agenda]),
    );

    assert_eq!(projection.disposition(), DecisionDisposition::Reply);
    assert_eq!(projection.reference(), None);
}

#[test]
fn scenario_e_open_loop_agenda_can_resume_during_a_natural_lull() {
    let agenda = AgendaItem::new(
        AgendaItemId::new(),
        MindScope::Conversation {
            conversation_id: ConversationId::new(),
        },
        AgendaSubject::OpenLoop(crate::OpenLoopId::new()),
        0.9,
        0.9,
        0.7,
        AgendaSource::OpenLoop,
        now(),
    )
    .expect("open-loop agenda");
    let agenda_id = agenda.id();
    let projection = projected(
        casual_direct_event(
            PersonId::new(),
            ConversationId::new(),
            "Rust 那段已经聊完了。",
        ),
        active_snapshot(&[], &[], &[], &[], &[agenda]),
    );

    assert_eq!(projection.disposition(), DecisionDisposition::ResumeAgenda);
    assert_eq!(
        projection.reference(),
        Some(MindDecisionReference::Agenda(agenda_id))
    );
    assert!(
        projection
            .reason_tags()
            .contains(&MindReasonTag::RelatedOpenLoop)
    );
}

#[test]
fn scenario_f_group_discussion_stays_silent_despite_an_active_interest() {
    let interest = Interest::new(
        InterestId::new(),
        "Rust 类型系统",
        0.95,
        0.9,
        0.8,
        MindSource::Experience,
        now(),
    )
    .expect("interest");
    let WorldEventKind::MessageReceived(mut message) = casual_direct_event(
        PersonId::new(),
        ConversationId::new(),
        "这个 Rust 类型设计挺有意思。",
    )
    .kind()
    .clone() else {
        unreachable!()
    };
    message.conversation_kind = ConversationKind::Group;
    let projection = projected(
        WorldEvent::message_received(EventPriority::Normal, message),
        active_snapshot(&[], &[], &[interest], &[], &[]),
    );

    assert_eq!(projection.disposition(), DecisionDisposition::Silent);
    assert_eq!(projection.reference(), None);
    assert!(
        projection
            .reason_tags()
            .contains(&MindReasonTag::LowSocialValue)
    );
}

#[test]
fn scenario_g_open_question_waits_for_a_natural_follow_up_turn() {
    let question = OpenQuestion::new(
        OpenQuestionId::new(),
        MindScope::Global,
        "前后说法是否指不同频率？",
        Vec::new(),
        0.8,
        now(),
    )
    .expect("open question");
    let question_id = question.id();
    let agenda = AgendaItem::new(
        AgendaItemId::new(),
        MindScope::Global,
        AgendaSubject::OpenQuestion(question_id),
        0.8,
        0.8,
        0.5,
        AgendaSource::OpenQuestion,
        now(),
    )
    .expect("open-question agenda");
    let snapshot = active_snapshot(&[], &[], &[], std::slice::from_ref(&question), &[agenda]);
    let immediate = projected(
        direct_event(
            PersonId::new(),
            ConversationId::new(),
            "先回答我当前这个问题。",
        ),
        snapshot.clone(),
    );
    let later = projected(
        casual_direct_event(
            PersonId::new(),
            ConversationId::new(),
            "刚才那个问题说完了。",
        ),
        snapshot,
    );

    assert_eq!(immediate.disposition(), DecisionDisposition::Reply);
    assert_eq!(later.disposition(), DecisionDisposition::AskQuestion);
    assert_eq!(
        later.reference(),
        Some(MindDecisionReference::OpenQuestion(question_id))
    );
    let cooling_down = projected(
        casual_direct_event(PersonId::new(), ConversationId::new(), "再聊一会儿。"),
        active_snapshot(&[], &[], &[], &[question], &[]),
    );
    assert_eq!(cooling_down.disposition(), DecisionDisposition::Reply);
}

#[test]
fn scenario_h_day_boundary_reflects_over_multiple_events_as_one_batch() {
    let event = direct_event(PersonId::new(), ConversationId::new(), "今天的第一件事");
    let recent_events = (0..3)
        .map(|offset| ReflectionEvent {
            event_id: crate::EventId::new(),
            scope: MindScope::Global,
            summary: format!("同一主题事件 {offset}"),
            salience: 0.4,
            occurred_at: now() - Duration::minutes(i64::from(offset)),
            evidence_kind: EvidenceKind::Event(crate::EventId::new()),
            evidence_source: BeliefSource::Reflection,
        })
        .collect();
    let input = ReflectionInput {
        trigger: ReflectionTrigger::DayBoundary,
        depth: ReflectionDepth::Deep,
        scope: MindScope::Global,
        recent_events,
        salient_memories: vec![ReflectionMemory {
            memory_id: crate::MemoryId::new(),
            summary: "当天相关记忆".to_owned(),
            source: Some(MindSource::Conversation),
        }],
        open_loop_summaries: Vec::new(),
        goal_summaries: vec!["完成同一主题目标".to_owned()],
        mind: MindSnapshot::empty(),
        requested_at: now(),
        trace: event.trace(),
    };

    assert!(input.validate().is_ok());
    assert!(input.should_reflect());
    assert_eq!(input.recent_events.len(), 3);
}

#[tokio::test]
async fn scenario_i_single_preference_proposal_is_clamped_by_consolidation() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("mind version");
    let event = direct_event(PersonId::new(), ConversationId::new(), "一次正向经历");
    let input = ReflectionInput {
        trigger: ReflectionTrigger::HighSalienceEvent,
        depth: ReflectionDepth::Deep,
        scope: MindScope::Global,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::new(
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            base,
            now(),
        )
        .expect("versioned snapshot"),
        requested_at: now(),
        trace: event.trace(),
    };
    let mut proposal = ReflectionProposal::empty(&input);
    proposal.preference_updates.push(PreferenceUpdateProposal {
        operation: PreferenceOperation::Upsert,
        preference_id: None,
        expected_version: None,
        subject: "严格类型系统".to_owned(),
        valence_delta: 1.0,
        source: PreferenceSource::Experience,
        evidence_refs: Vec::new(),
    });

    let plan = Consolidation::new(ConsolidationConfig::default())
        .expect("consolidation")
        .prepare(&services, &proposal)
        .await
        .expect("bounded plan");
    let preference = &plan.preferences[0].value;
    assert!(preference.valence() <= 0.1);
    assert!(preference.intensity() <= 0.1);
    assert!(preference.confidence() < 1.0);
}

/// 造一条带证据的提议：`polarity` 指方向，`reliability` 是它有多硬。
fn evidence(polarity: EvidencePolarity, reliability: f32) -> EvidenceRef {
    EvidenceRef::new(
        EvidenceKind::Event(crate::EventId::new()),
        polarity,
        reliability,
        now(),
    )
    .expect("valid evidence")
}

/// 一个只有这一条更新、作用域为全局的反思提案。
async fn global_proposal(services: &MindServices) -> ReflectionProposal {
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("mind version");
    let event = direct_event(PersonId::new(), ConversationId::new(), "经验");
    let input = ReflectionInput {
        trigger: ReflectionTrigger::HighSalienceEvent,
        depth: ReflectionDepth::Deep,
        scope: MindScope::Global,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::new(
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            base,
            now(),
        )
        .expect("versioned snapshot"),
        requested_at: now(),
        trace: event.trace(),
    };
    ReflectionProposal::empty(&input)
}

/// **没有出处的偏好提议推不动任何东西。**
///
/// 这是"偏好改成 evidence-driven"的判据：模型可以说"他喜欢这个"，但"她喜不喜欢"
/// 不会因为一次没有来源的提议而改变——与 belief 那边同一条规矩。
#[tokio::test]
async fn a_preference_without_evidence_moves_nothing() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let mut proposal = global_proposal(&services).await;
    proposal.preference_updates.push(PreferenceUpdateProposal {
        operation: PreferenceOperation::Upsert,
        preference_id: None,
        expected_version: None,
        subject: "严格类型系统".to_owned(),
        valence_delta: 1.0,
        source: PreferenceSource::Experience,
        evidence_refs: Vec::new(),
    });
    let plan = Consolidation::new(ConsolidationConfig::default())
        .expect("consolidation")
        .prepare(&services, &proposal)
        .await
        .expect("bounded plan");
    let preference = &plan.preferences[0].value;
    assert_eq!(preference.valence(), 0.0, "没有证据就没有方向");
    assert_eq!(preference.intensity(), 0.0, "没有证据就没有强度");
}

/// **有证据的偏好按证据质量走**：同样一条提议，证据硬的那次走得远。
#[tokio::test]
async fn preference_movement_follows_evidence_quality() {
    let movement = |reliability: f32| async move {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let mut proposal = global_proposal(&services).await;
        proposal.preference_updates.push(PreferenceUpdateProposal {
            operation: PreferenceOperation::Upsert,
            preference_id: None,
            expected_version: None,
            subject: "严格类型系统".to_owned(),
            valence_delta: 1.0,
            source: PreferenceSource::Experience,
            evidence_refs: vec![evidence(EvidencePolarity::Supports, reliability)],
        });
        let plan = Consolidation::new(ConsolidationConfig::default())
            .expect("consolidation")
            .prepare(&services, &proposal)
            .await
            .expect("bounded plan");
        plan.preferences[0].value.valence()
    };
    let weak = movement(0.2).await;
    let strong = movement(0.95).await;
    assert!(weak > 0.0, "弱证据也要能动一点：{weak}");
    assert!(strong > weak, "证据硬的那次该走得更远：{weak} -> {strong}");
}

/// **她自己改主意不需要谁批准**（与 `BeliefOperation::Retract` 同一条规矩）。
#[tokio::test]
async fn a_deliberate_preference_change_is_not_discounted() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let mut proposal = global_proposal(&services).await;
    proposal.preference_updates.push(PreferenceUpdateProposal {
        operation: PreferenceOperation::Upsert,
        preference_id: None,
        expected_version: None,
        subject: "早起".to_owned(),
        valence_delta: 0.1,
        source: PreferenceSource::DeliberateChange,
        evidence_refs: Vec::new(),
    });
    let plan = Consolidation::new(ConsolidationConfig::default())
        .expect("consolidation")
        .prepare(&services, &proposal)
        .await
        .expect("bounded plan");
    // 满量程走完：0.1 的方向读数是配置里 `max_preference_delta` 之内最大的一步。
    assert!(
        (plan.preferences[0].value.valence() - 0.1).abs() < 1e-6,
        "她自己的决定该按满量程落地：{}",
        plan.preferences[0].value.valence()
    );
}

/// **兴趣跟着证据的方向走：支持抬、反对压。**
///
/// 在此之前两个增量都是正的常数——同一件事反复在她面前以负面出现，兴趣照样
/// 只升不降。
#[tokio::test]
async fn interest_follows_evidence_direction() {
    let activation_after = |polarity: EvidencePolarity| async move {
        let store = Arc::new(InMemoryMindStore::new());
        let services = MindServices::from_store(Arc::clone(&store));
        let existing = Interest::new(
            InterestId::new(),
            "AI Agent",
            0.5,
            0.5,
            0.5,
            MindSource::Seed,
            now(),
        )
        .expect("valid interest");
        services
            .interests
            .put(&existing, None)
            .await
            .expect("stored interest");
        let mut proposal = global_proposal(&services).await;
        proposal.interest_updates.push(InterestUpdateProposal {
            operation: InterestOperation::Activate,
            interest_id: Some(existing.id()),
            expected_version: Some(existing.version()),
            topic: existing.topic().to_owned(),
            novelty: 0.5,
            source: MindSource::Conversation,
            evidence_refs: vec![evidence(polarity, 0.9)],
        });
        let plan = Consolidation::new(ConsolidationConfig::default())
            .expect("consolidation")
            .prepare(&services, &proposal)
            .await
            .expect("bounded plan");
        plan.interests[0].value.activation()
    };
    let supported = activation_after(EvidencePolarity::Supports).await;
    let opposed = activation_after(EvidencePolarity::Contradicts).await;
    assert!(supported > 0.5, "支持证据该抬激活度：{supported}");
    assert!(opposed < 0.5, "反对证据该压低激活度：{opposed}");
}

/// **novelty 朝这一次的读数移动，而不是被直接赋值。**
///
/// 它以前是绝对赋值：一条没出处的提议能把"她早就熟得不能再熟的事"重置成刚听说。
#[test]
fn novelty_moves_toward_the_reading_instead_of_being_assigned() {
    let interest = Interest::new(
        InterestId::new(),
        "AI Agent",
        0.5,
        0.5,
        0.1,
        MindSource::Seed,
        now(),
    )
    .expect("valid interest");
    let moved = interest
        .activate(0.0, 0.0, 0.9, 0.5, now() + Duration::minutes(1))
        .expect("valid activation");
    assert!(
        moved.novelty() > 0.1 && moved.novelty() < 0.9,
        "走了一半，而不是直接变成 0.9：{}",
        moved.novelty()
    );
    // 一步都不许走的（gain=0）连 novelty 也不动。
    let held = interest
        .activate(0.0, 0.0, 0.9, 0.0, now() + Duration::minutes(1))
        .expect("valid activation");
    assert_eq!(held.novelty(), interest.novelty());
}

/// **长期好感比激活度淡得慢。**
#[test]
fn affinity_decays_much_slower_than_activation() {
    let interest = Interest::new(
        InterestId::new(),
        "AI Agent",
        1.0,
        1.0,
        1.0,
        MindSource::Seed,
        now(),
    )
    .expect("valid interest");
    let decayed = interest
        .decay(now() + Duration::days(1), InterestTuning::default())
        .expect("valid decay");
    assert!(
        decayed.activation() < 0.1,
        "一天之后热情该退下去（4 个 6 小时半衰期）：{}",
        decayed.activation()
    );
    assert!(
        decayed.long_term_affinity() > 0.9,
        "但「她一直喜欢这个」不该跟着掉：{}",
        decayed.long_term_affinity()
    );
    assert!(decayed.novelty() < 0.1, "新意同样按快尺度退");
}

#[test]
fn scenario_j_self_identity_is_identical_across_host_contexts() {
    let kovi_host = active_snapshot(&[], &[], &[], &[], &[]);
    let cli_host = active_snapshot(&[], &[], &[], &[], &[]);
    let kovi_identity = kovi_host.self_model().expect("Kovi self model").identity();
    let cli_identity = cli_host.self_model().expect("CLI self model").identity();

    assert_eq!(kovi_identity, cli_identity);
    assert_eq!(kovi_identity.name(), "芸汐");
}

#[test]
fn active_interest_can_change_topic_in_a_direct_conversation_lull() {
    let interest = Interest::new(
        InterestId::new(),
        "AI Agent",
        0.9,
        0.8,
        0.7,
        MindSource::Experience,
        now(),
    )
    .expect("interest");
    let interest_id = interest.id();
    let agenda = AgendaItem::new(
        AgendaItemId::new(),
        MindScope::Global,
        AgendaSubject::Interest(interest_id),
        0.9,
        0.9,
        0.5,
        AgendaSource::Interest,
        now(),
    )
    .expect("interest agenda");
    let projection = projected(
        casual_direct_event(PersonId::new(), ConversationId::new(), "这个话题先到这里。"),
        active_snapshot(&[], &[], std::slice::from_ref(&interest), &[], &[agenda]),
    );

    assert_eq!(projection.disposition(), DecisionDisposition::ChangeTopic);
    assert_eq!(
        projection.reference(),
        Some(MindDecisionReference::Interest(interest_id))
    );
    let cooling_down = projected(
        casual_direct_event(PersonId::new(), ConversationId::new(), "继续吧。"),
        active_snapshot(&[], &[], &[interest], &[], &[]),
    );
    assert_eq!(cooling_down.disposition(), DecisionDisposition::Reply);
}

#[test]
fn low_value_due_open_loop_is_deferred_instead_of_forcing_a_message() {
    let open_loop_id = crate::OpenLoopId::new();
    let agenda = AgendaItem::new(
        AgendaItemId::new(),
        MindScope::Global,
        AgendaSubject::OpenLoop(open_loop_id),
        0.2,
        0.2,
        0.5,
        AgendaSource::OpenLoop,
        now(),
    )
    .expect("low-value agenda");
    let event = WorldEvent::new(
        now(),
        EventScope::Global,
        EventPriority::Normal,
        WorldEventKind::ProspectiveMemoryDue(ProspectiveMemoryEvent { open_loop_id }),
    );
    let projection = projected(event, active_snapshot(&[], &[], &[], &[], &[agenda]));

    assert_eq!(projection.disposition(), DecisionDisposition::Defer);
    assert!(
        projection
            .reason_tags()
            .contains(&MindReasonTag::LowSocialValue)
    );
}

/// 自我认知里**不再有**技术身份声明：曾经这里是"由 AI 驱动……虚拟角色"加三个布尔标记，
/// 它会随 Mind snapshot 进每一轮提示词，与人格提示词打架（线上 2026-09-15 13:20 她因此
/// 否认相册里那张"芸汐的照片"是自己的）。人格统一由配置里的 `prompt.persona` 负责，
/// 所以这里钉住"身份只剩名字与一句自我介绍，且不含那些字眼"。
#[test]
fn self_model_identity_carries_no_technical_claims() {
    let model = SelfModel::seed_yunxi(now());
    assert_eq!(model.identity().name(), "芸汐");
    assert_eq!(model.identity().description(), "我是芸汐。");
    for forbidden in ["AI", "虚拟角色", "Host", "人类", "ai_driven"] {
        assert!(
            !model.identity().description().contains(forbidden),
            "自我认知里又出现了技术身份声明：{forbidden}"
        );
    }
    assert_eq!(model.traits().len(), 6);
    assert!(model.validate().is_ok());
}

#[test]
fn belief_updates_clamp_and_track_contradictions() {
    let evidence = EvidenceRef::new(
        EvidenceKind::Event(crate::EventId::new()),
        EvidencePolarity::Supports,
        0.8,
        now(),
    )
    .expect("valid evidence");
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "Rust 的严格类型系统总体有价值",
        0.9,
        0.8,
        BeliefSource::Experience,
        vec![evidence],
        None,
        now(),
    )
    .expect("valid belief");
    let contradiction = EvidenceRef::new(
        EvidenceKind::Event(crate::EventId::new()),
        EvidencePolarity::Contradicts,
        1.0,
        now() + Duration::minutes(1),
    )
    .expect("valid evidence");
    let updated = belief
        .apply_delta(-1.0, 0.5, &[contradiction], now() + Duration::minutes(1))
        .expect("bounded update");
    assert_eq!(updated.confidence(), 0.0);
    assert_eq!(updated.stability(), 1.0);
    assert_eq!(updated.contradiction_count(), 1);
}

fn stance_proposal(
    operation: BeliefOperation,
    confidence_delta: f32,
    stability_delta: f32,
) -> BeliefUpdateProposal {
    BeliefUpdateProposal {
        operation,
        belief_id: None,
        expected_version: None,
        scope: MindScope::Global,
        proposition: "诚实比迎合更重要".to_owned(),
        confidence_delta,
        stability_delta,
        source: BeliefSource::Reflection,
        evidence_refs: Vec::new(),
        valid_until: None,
        // 这些用例考察的都是评价性立场那一支的策略；事实性判断另有专门用例。
        nature: BeliefNature::Stance,
    }
}

/// 一条**事实性判断**的提案：其它字段与 [`stance_proposal`] 相同，只换 nature。
///
/// `Contradict` 落到事实与落到立场上该走两条不同的路，这条 helper 就是那个对照组。
fn fact_proposal(
    operation: BeliefOperation,
    confidence_delta: f32,
    stability_delta: f32,
) -> BeliefUpdateProposal {
    BeliefUpdateProposal {
        nature: BeliefNature::Fact,
        ..stance_proposal(operation, confidence_delta, stability_delta)
    }
}

/// 给提案挂上 `count` 条同向证据，可靠度都是 `reliability`。
///
/// Phase 6 起"改多少"由证据质量决定，所以一份没有证据的提案根本推不动这个数——
/// 下面每一条要考察幅度的用例都必须先说明它凭什么。
fn with_evidence(
    mut proposal: BeliefUpdateProposal,
    polarity: EvidencePolarity,
    reliability: f32,
    count: usize,
) -> BeliefUpdateProposal {
    proposal.evidence_refs = (0..count)
        .map(|index| {
            EvidenceRef::new(
                EvidenceKind::Event(crate::EventId::new()),
                polarity,
                reliability,
                now() + Duration::seconds(index as i64),
            )
            .expect("valid evidence")
        })
        .collect();
    proposal
}

/// 一份证据齐全的提案：三条同向、可靠度 0.9 的直述。
fn backed(
    operation: BeliefOperation,
    confidence_delta: f32,
    stability_delta: f32,
) -> BeliefUpdateProposal {
    let polarity = if operation == BeliefOperation::Contradict {
        EvidencePolarity::Contradicts
    } else {
        EvidencePolarity::Supports
    };
    with_evidence(
        BeliefUpdateProposal {
            source: BeliefSource::Conversation,
            ..stance_proposal(operation, confidence_delta, stability_delta)
        },
        polarity,
        0.9,
        3,
    )
}

/// **没有出处的提议推不动这个数。**
///
/// 这是"置信度必须有来源"在 belief 上的落地：模型可以提"该改 0.2"，但只要这次
/// 提案没有一条方向对得上的证据，她对他的看法一个数都不动。唯一的例外是
/// 她自己改主意（`Retract`）——那不是关于世界的证据，是一项决定。
#[test]
fn a_stance_does_not_move_without_evidence() {
    let max_delta = 0.2;
    for operation in [
        BeliefOperation::Reinforce,
        BeliefOperation::Contradict,
        BeliefOperation::Upsert,
    ] {
        let (confidence, _) = crate::memory::consolidation::stance_deltas(
            &stance_proposal(operation, 0.2, 0.0),
            BeliefNature::Stance,
            max_delta,
            0,
            now(),
        );
        assert_eq!(confidence, 0.0, "{operation:?} 没有证据时不该改动置信度");
    }
    // 方向对不上的证据也不算：反驳只吃反驳的证据。
    let wrong_way = with_evidence(
        stance_proposal(BeliefOperation::Contradict, -0.2, 0.0),
        EvidencePolarity::Supports,
        0.9,
        3,
    );
    let (confidence, _) = crate::memory::consolidation::stance_deltas(
        &wrong_way,
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    assert_eq!(confidence, 0.0, "支持证据不该给一次反驳加码");

    // 改主意照旧：她自己的决定不需要谁批准。
    let (retracted, _) = crate::memory::consolidation::stance_deltas(
        &stance_proposal(BeliefOperation::Retract, -0.2, 0.0),
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    assert_eq!(retracted, -max_delta);
}

/// **方向看的是"这次把数推向哪一边"，不是操作名。**
///
/// `Upsert` 带负数增量时它就是在反驳——此时支持证据不该给它加码（宿主那条
/// "反例候选"路径走的正是 Upsert + 负增量）。
#[test]
fn a_negative_upsert_is_judged_by_direction_not_by_its_name() {
    let max_delta = 0.2;
    let contradicts = with_evidence(
        BeliefUpdateProposal {
            source: BeliefSource::Conversation,
            ..stance_proposal(BeliefOperation::Upsert, -0.2, 0.0)
        },
        EvidencePolarity::Contradicts,
        0.9,
        3,
    );
    let supports = with_evidence(
        BeliefUpdateProposal {
            source: BeliefSource::Conversation,
            ..stance_proposal(BeliefOperation::Upsert, -0.2, 0.0)
        },
        EvidencePolarity::Supports,
        0.9,
        3,
    );
    let (with_contradiction, _) = crate::memory::consolidation::stance_deltas(
        &contradicts,
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    let (with_support, _) = crate::memory::consolidation::stance_deltas(
        &supports,
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    assert!(with_contradiction < 0.0, "有反面证据时它该往下走");
    assert_eq!(with_support, 0.0, "只有支持证据时它不该动");
}

/// **证据质量决定这一步走多远。**
///
/// 同一个模型幅度、同样三条证据：可靠度 0.2 的猜测与可靠度 0.9 的直述不是一回事。
#[test]
fn evidence_quality_decides_how_far_a_stance_moves() {
    let max_delta = 0.2;
    let weak = with_evidence(
        BeliefUpdateProposal {
            source: BeliefSource::Reflection,
            ..stance_proposal(BeliefOperation::Reinforce, 0.2, 0.0)
        },
        EvidencePolarity::Supports,
        0.2,
        1,
    );
    let strong = backed(BeliefOperation::Reinforce, 0.2, 0.0);

    let (weak_delta, _) = crate::memory::consolidation::stance_deltas(
        &weak,
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    let (strong_delta, _) = crate::memory::consolidation::stance_deltas(
        &strong,
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    assert!(
        strong_delta > weak_delta * 3.0,
        "三条可靠直述该比一条低可信猜测推得动得多：{strong_delta} vs {weak_delta}"
    );
    assert!(
        strong_delta <= max_delta,
        "再强也不能越过策略上限：{strong_delta}"
    );
}

/// **已经攒了很多证据的看法，一次新证据推不动多少。**
///
/// 同一条提案，只有"这条看法此前有多少证据"不同。这是"单个低质量证据不得大幅
/// 改变长期 belief"里"长期"那一半。
#[test]
fn an_established_stance_resists_a_single_new_piece_of_evidence() {
    let max_delta = 0.2;
    let proposal = backed(BeliefOperation::Reinforce, 0.2, 0.0);
    let (fresh, _) = crate::memory::consolidation::stance_deltas(
        &proposal,
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    let (established, _) = crate::memory::consolidation::stance_deltas(
        &proposal,
        BeliefNature::Stance,
        max_delta,
        10,
        now(),
    );
    assert!(
        established < fresh / 3.0,
        "十条证据垫底时同一个提案该小得多：{established} vs {fresh}"
    );
    assert!(established > 0.0, "被压小不等于不动——她不是水泥");
}

#[test]
fn being_challenged_shakes_a_stance_far_less_than_changing_your_mind() {
    let max_delta = 0.2;
    // 被挑战：有人不同意而已。只微降，而且更稳固——被反对过还坚持，这个看法才更像"她的"。
    let (challenged_confidence, challenged_stability) = crate::memory::consolidation::stance_deltas(
        &backed(BeliefOperation::Contradict, -0.2, 0.0),
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    // 改主意：她自己改了（或被论据说服），照满幅执行。
    let (retracted_confidence, _) = crate::memory::consolidation::stance_deltas(
        &stance_proposal(BeliefOperation::Retract, -0.2, 0.0),
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );

    assert!(
        challenged_confidence > retracted_confidence,
        "被挑战不该和被说服一样动摇：{challenged_confidence} vs {retracted_confidence}"
    );
    assert_eq!(retracted_confidence, -max_delta);
    assert!(
        challenged_confidence > -max_delta * 0.25,
        "被挑战还额外吃一道证据折扣，因此比原来的 0.25 还轻：{challenged_confidence}"
    );
    assert!(
        challenged_stability > 0.0,
        "被挑战后稳定性必须上升，否则她的立场会随谁反对得多而漂移"
    );

    // 反过来：被反对三次就把立场打到零，是原来的行为，也是这次要修掉的行为。
    let mut confidence = 0.5_f32;
    for _ in 0..3 {
        confidence = (confidence + challenged_confidence).clamp(0.0, 1.0);
    }
    assert!(confidence > 0.3, "被反对三次后仍有立场，实际 {confidence}");
}

/// **事实被反对就服从证据；立场被反对才变得更稳固。**
///
/// 这就是 [`BeliefNature`] 存在的全部理由。同样一条 `Contradict`、同样三条可靠度 0.9
/// 的反面证据：落到评价性立场上是"有人不同意"（轻动摇 + 更稳固），落到事实性判断上
/// 是"证据不支持它"（按证据掉，且**不许**变稳）。
///
/// 稳定性那一半尤其要紧：它进 `belief_score`（召回排序里占 0.15），所以"被反对之后
/// 更稳固"等于"越被反驳越容易被想起来"——那不是坚持，那是把"我说过"当成"我对"。
#[test]
fn a_fact_yields_to_evidence_instead_of_hardening() {
    let max_delta = 0.2;
    let contradictions = |nature| {
        let proposal = match nature {
            BeliefNature::Stance => stance_proposal(BeliefOperation::Contradict, -0.2, 0.0),
            BeliefNature::Fact => fact_proposal(BeliefOperation::Contradict, -0.2, 0.0),
        };
        with_evidence(
            BeliefUpdateProposal {
                source: BeliefSource::Conversation,
                ..proposal
            },
            EvidencePolarity::Contradicts,
            0.9,
            3,
        )
    };

    let (stance_confidence, stance_stability) = crate::memory::consolidation::stance_deltas(
        &contradictions(BeliefNature::Stance),
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    let (fact_confidence, fact_stability) = crate::memory::consolidation::stance_deltas(
        &contradictions(BeliefNature::Fact),
        BeliefNature::Fact,
        max_delta,
        0,
        now(),
    );

    assert!(
        fact_confidence < stance_confidence,
        "同样三条反面证据，事实该掉得比立场多：{fact_confidence} vs {stance_confidence}"
    );
    assert!(
        fact_stability <= 0.0,
        "事实被反对之后不许变得更稳固，实际 {fact_stability}"
    );
    assert!(
        stance_stability > 0.0,
        "立场被反对之后仍然更稳固（这一支不该被这次改动碰掉）"
    );
}

/// **已经存下来的事实，不会因为下一次提案自称"立场"就改口。**
///
/// `nature` 只在创建时由提案说了算；之后一律以已存的那条为准（`prepare_belief`）。
/// 若听提案的，模型只要在第二次被挑战时把一条事实重新包装成"这只是我的看法"，
/// 就能让它走回"被反对就更稳固"那一支——那正是这处缺口要堵的路。
///
/// 两个方向都钉住：伪装的**事实**不许变稳，伪装的**立场**不许失去它该有的稳定性。
#[tokio::test]
async fn a_stored_nature_outranks_whatever_the_next_proposal_claims() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));

    let input = |base| {
        let event = direct_event(PersonId::new(), ConversationId::new(), "Rust");
        ReflectionInput {
            trigger: ReflectionTrigger::HighSalienceEvent,
            depth: ReflectionDepth::Deep,
            scope: MindScope::Global,
            recent_events: Vec::new(),
            salient_memories: Vec::new(),
            open_loop_summaries: Vec::new(),
            goal_summaries: Vec::new(),
            mind: MindSnapshot::new(
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                MindInfluenceMode::Shadow,
                base,
                now(),
            )
            .expect("versioned snapshot"),
            requested_at: now(),
            trace: event.trace(),
        }
    };

    // 立两条看法：一条事实、一条立场。初始稳定性都是 0.25。
    let create = |proposition: &str, nature: BeliefNature, base| {
        let mut proposal = ReflectionProposal::empty(&input(base));
        proposal.belief_updates.push(BeliefUpdateProposal {
            operation: BeliefOperation::Upsert,
            belief_id: None,
            expected_version: None,
            scope: MindScope::Global,
            proposition: proposition.to_owned(),
            confidence_delta: 0.2,
            stability_delta: 0.0,
            source: BeliefSource::Conversation,
            evidence_refs: Vec::new(),
            valid_until: None,
            nature,
        });
        proposal
    };
    let consolidation = Consolidation::new(ConsolidationConfig::default()).expect("config");
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    consolidation
        .consolidate(
            &services,
            &create("这个库用 GPL 授权", BeliefNature::Fact, base),
        )
        .await
        .expect("fact upsert");
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    consolidation
        .consolidate(
            &services,
            &create("显式状态机更可靠", BeliefNature::Stance, base),
        )
        .await
        .expect("stance upsert");

    let stored = |proposition: &'static str| {
        let services = &services;
        async move {
            services
                .beliefs
                .find_by_key(MindScope::Global, &common::normalized_key(proposition))
                .await
                .expect("lookup")
                .expect("stored belief")
        }
    };
    let fact_before = stored("这个库用 GPL 授权").await;
    let stance_before = stored("显式状态机更可靠").await;
    assert_eq!(fact_before.nature(), BeliefNature::Fact);
    assert_eq!(stance_before.nature(), BeliefNature::Stance);

    // 两次挑战**故意把 nature 说反**：事实那次自称 Stance，立场那次自称 Fact。
    let challenge = |belief: &Belief, claimed: BeliefNature, base| {
        let mut proposal = ReflectionProposal::empty(&input(base));
        proposal.belief_updates.push(BeliefUpdateProposal {
            operation: BeliefOperation::Contradict,
            belief_id: Some(belief.id()),
            expected_version: Some(belief.version()),
            scope: MindScope::Global,
            proposition: belief.proposition().to_owned(),
            confidence_delta: -0.2,
            stability_delta: 0.0,
            source: BeliefSource::Conversation,
            evidence_refs: Vec::new(),
            valid_until: None,
            nature: claimed,
        });
        proposal
    };
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    consolidation
        .consolidate(
            &services,
            &challenge(&fact_before, BeliefNature::Stance, base),
        )
        .await
        .expect("challenge the fact");
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    consolidation
        .consolidate(
            &services,
            &challenge(&stance_before, BeliefNature::Fact, base),
        )
        .await
        .expect("challenge the stance");

    let fact_after = stored("这个库用 GPL 授权").await;
    let stance_after = stored("显式状态机更可靠").await;
    assert_eq!(
        fact_after.nature(),
        BeliefNature::Fact,
        "已存的事实不该被一次自称立场的挑战改口"
    );
    assert!(
        fact_after.stability() <= fact_before.stability(),
        "事实被挑战后不该变稳：{} → {}",
        fact_before.stability(),
        fact_after.stability()
    );
    assert!(
        stance_after.stability() > stance_before.stability(),
        "立场被挑战后仍该变稳（它才该走那一支）：{} → {}",
        stance_before.stability(),
        stance_after.stability()
    );
}

/// **旧行没有 `nature` 这一项，必须按立场读。**
///
/// belief 整条走 JSONB 落库，加字段不能要求迁移：读不出来就退化成加这个维度之前的
/// 唯一策略，否则一次升级会把所有历史看法静默改成另一个口径。
#[test]
fn a_stored_row_without_nature_reads_back_as_a_stance() {
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "诚实比迎合更重要",
        0.5,
        0.25,
        BeliefSource::Conversation,
        Vec::new(),
        None,
        now(),
    )
    .expect("valid belief");

    let mut payload = serde_json::to_value(&belief).expect("serialize");
    let object = payload
        .as_object_mut()
        .expect("belief serializes to an object");
    object.remove("nature");
    assert!(!object.contains_key("nature"), "这一格是本用例的前提");

    let decoded: Belief = serde_json::from_value(payload).expect("old rows still decode");
    assert_eq!(
        decoded.nature(),
        BeliefNature::Stance,
        "没有 nature 的旧行必须退化成立场策略"
    );
}

/// **人设种子看法真的产出，而且形状就是设计好的那样。**
///
/// 这条守的是 `BeliefSource::Seed` 的**生产者**。在此之前那个变体有文档、有可靠度
/// 条目，却没有任何生产代码写过它——"身份地基"只是名字。
#[test]
fn seeded_beliefs_are_valid_stances_backed_by_seed_evidence() {
    let beliefs = seeded_beliefs(now());
    assert!(!beliefs.is_empty(), "种子清单为空就等于没有生产者");

    let mut keys = std::collections::HashSet::new();
    for belief in &beliefs {
        belief.validate().expect("种子看法必须自身合法");
        assert_eq!(belief.source(), BeliefSource::Seed);
        assert_eq!(
            belief.nature(),
            BeliefNature::Stance,
            "种子是不能被证据判真伪的立场，标成 Fact 会让它一被反对就掉"
        );
        assert_eq!(belief.scope(), MindScope::Global);
        assert!(
            keys.insert(belief.proposition_key().to_owned()),
            "种子命题不能重复：{}",
            belief.proposition()
        );

        let evidence = belief.evidence_refs();
        assert_eq!(evidence.len(), 1, "每条种子挂且只挂一条来源证据");
        assert_eq!(evidence[0].kind(), EvidenceKind::Seed);
        assert_eq!(evidence[0].polarity(), EvidencePolarity::Supports);
        assert_eq!(
            evidence[0].reliability(),
            reliability_of(BeliefSource::Seed),
            "种子证据的可靠度必须取自那张表，不能就地写死一个数"
        );
    }
}

/// **证据来源汇总要真的能对账。**
///
/// 这是"模型到底有没有用 `basis`"的落点，口径错了会得出相反的结论——比如把"一条
/// 记忆引用三条"算成三次命中，就会把一个只在一条立场上用过记忆的模型读成用得很好。
#[test]
fn the_evidence_summary_counts_pointers_tiers_and_blind_spots() {
    let now = now();
    let memory_ref = |reliability: f32| {
        EvidenceRef::new(
            EvidenceKind::Memory(crate::MemoryId::new()),
            EvidencePolarity::Supports,
            reliability,
            now,
        )
        .expect("valid evidence")
    };
    let event_ref = |reliability: f32| {
        EvidenceRef::new(
            EvidenceKind::Event(crate::EventId::new()),
            EvidencePolarity::Supports,
            reliability,
            now,
        )
        .expect("valid evidence")
    };
    let belief = |proposition: &str, refs: Vec<EvidenceRef>| {
        Belief::new(
            BeliefId::new(),
            MindScope::Global,
            proposition,
            0.6,
            0.5,
            BeliefSource::Reflection,
            refs,
            None,
            now,
        )
        .expect("valid belief")
    };

    // **三条记忆引用**：少一条的话"按立场算"与"按证据条数算"在这份数据上会得到
    // 同一个 0.5，那条变异就抓不住（实测踩过）。数据必须让两种口径**分得开**。
    let citing = belief(
        "凭记忆得出的看法",
        vec![
            memory_ref(reliability_of(BeliefSource::Conversation)),
            memory_ref(reliability_of(BeliefSource::Experience)),
            memory_ref(reliability_of(BeliefSource::Reflection)),
        ],
    );
    let from_events = belief(
        "凭经历得出的看法",
        vec![
            event_ref(reliability_of(BeliefSource::Conversation)),
            // 别处写进来的自定义可靠度：对不上任何档位。
            event_ref(0.33),
        ],
    );
    let bare = belief("她就是这么说", Vec::new());

    let summary = summarize_belief_evidence(&[citing, from_events, bare.clone()]);
    assert_eq!(summary.beliefs, 3);
    assert_eq!(summary.without_evidence, 1, "没有证据的立场要单独算");
    assert_eq!(summary.evidence, 5);
    assert_eq!(summary.memories, 3);
    assert_eq!(summary.events, 2);
    assert_eq!(summary.beliefs_citing_memories, 1);
    assert_eq!(summary.custom_tier, 1, "对不上档位的可靠度不能被算进某一档");
    assert_eq!(summary.with_evidence(), 2);
    assert_eq!(
        summary.tier_rows(),
        vec![
            (BeliefSource::Conversation, 2),
            (BeliefSource::Experience, 1),
            (BeliefSource::Reflection, 1),
        ],
        "档位分布按 reliability_of 反查，且只列非零项"
    );

    // **命中率按立场算，不按证据条数**：那条立场引用了两条记忆，仍然只算一次命中。
    let ratio = summary.memory_cited_ratio().expect("有证据就有分母");
    assert!(
        (ratio - 0.5).abs() < f32::EPSILON,
        "命中率必须是 1/2（按立场）而不是 3/5（按证据条数），实际 {ratio}"
    );

    // 一条证据都没有时没有分母：返回 None，而不是 0。
    // 报 0 会被读成"模型完全没用过 basis"，那是两回事。
    let none_with_evidence = summarize_belief_evidence(std::slice::from_ref(&bare));
    assert_eq!(none_with_evidence.memory_cited_ratio(), None);
}

/// **种子看法必须能原样落库、原样读回。**
///
/// `EvidenceKind` 是相邻标签枚举（`#[serde(tag = "type", content = "id")]`），无载荷的
/// `Seed` 变体能不能往返，只有跑一遍才知道。读不回来的后果不是"少一条证据"，而是
/// **种子看法每次启动都解码失败**——belief 整条走 JSONB 落库，解析不了就是坏行。
#[test]
fn a_seeded_belief_survives_a_json_round_trip() {
    let belief = seeded_beliefs(now())
        .into_iter()
        .next()
        .expect("种子清单不能为空");
    let payload = serde_json::to_value(&belief).expect("种子看法必须能序列化");
    assert_eq!(
        payload["evidence_refs"][0]["kind"]["type"], "seed",
        "无载荷变体的形状变了，旧行会读不回来"
    );
    let decoded = serde_json::from_value::<Belief>(payload).expect("种子看法必须能反序列化");
    assert_eq!(decoded, belief, "往返之后必须逐字段相等");
    assert_eq!(decoded.evidence_refs()[0].kind(), EvidenceKind::Seed);
}

#[test]
fn reinforcing_and_upserting_stances_stay_bounded() {
    let max_delta = 0.2;
    let (reinforced, _) = crate::memory::consolidation::stance_deltas(
        &backed(BeliefOperation::Reinforce, -0.5, 0.0),
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    // Reinforce 取绝对值：提案给负号也不该把"强化"变成削弱。
    assert!(reinforced > 0.0 && reinforced <= max_delta);

    let (upserted, stability) = crate::memory::consolidation::stance_deltas(
        &backed(BeliefOperation::Upsert, 0.9, -0.9),
        BeliefNature::Stance,
        max_delta,
        0,
        now(),
    );
    assert_eq!(upserted, max_delta, "超出上限的增量必须被夹住");
    assert_eq!(stability, -max_delta, "稳定性同样要被夹住");
}

/// 置信度的痕迹留在 belief 自己身上：**旧值 → 证据 → 新值**。
#[tokio::test]
async fn a_belief_keeps_the_trace_of_why_its_confidence_moved() {
    let store = Arc::new(InMemoryMindStore::default());
    let services = MindServices::from_store(Arc::clone(&store));
    let scope = MindScope::Global;
    let proposition = "她喜欢在深夜聊天";
    let seed = EvidenceRef::new(
        EvidenceKind::Event(crate::EventId::new()),
        EvidencePolarity::Supports,
        0.9,
        now(),
    )
    .expect("valid evidence");
    let belief = Belief::new(
        BeliefId::new(),
        scope,
        proposition,
        0.5,
        0.3,
        BeliefSource::Conversation,
        vec![seed],
        None,
        now(),
    )
    .expect("valid belief");
    let stored = services.beliefs.put(&belief, None).await.expect("stored");

    let supporting = EvidenceRef::new(
        EvidenceKind::Event(crate::EventId::new()),
        EvidencePolarity::Supports,
        0.8,
        now() + Duration::minutes(1),
    )
    .expect("valid evidence");
    let updated = stored
        .apply_delta(0.05, 0.05, &[supporting], now() + Duration::minutes(1))
        .expect("applied");

    let trail = updated.confidence_trail();
    assert_eq!(trail.len(), 1, "一次带证据的更新该留下一步痕迹");
    let line = trail.describe();
    assert!(line.contains("confidence 0.500->0.550"), "{line}");
    assert!(line.contains("evidence=explicit_user_info"), "{line}");
    assert!(line.contains("prior=1"), "{line}");

    // 没有证据的那次（她自己改主意）不动这个数，也不编造一条证据痕迹。
    let retracted = updated
        .apply_delta(-0.2, 0.0, &[], now() + Duration::minutes(2))
        .expect("applied");
    assert!((retracted.confidence() - 0.35).abs() < 0.001);
    assert_eq!(retracted.confidence_trail().len(), 1);
}

#[test]
fn inferred_sensitive_person_belief_is_rejected() {
    let error = Belief::new(
        BeliefId::new(),
        MindScope::Person {
            person_id: PersonId::new(),
        },
        "这个人的手机号是 13812345678",
        0.5,
        0.2,
        BeliefSource::Inference,
        Vec::new(),
        None,
        now(),
    )
    .expect_err("sensitive inference must fail");
    assert_eq!(error, MindValidationError::SensitivePersonInference);
}

#[test]
fn preference_and_interest_evolve_at_bounded_rates() {
    let preference = Preference::new(
        PreferenceId::new(),
        "严格类型系统",
        0.95,
        0.9,
        0.8,
        0.8,
        PreferenceSource::Experience,
        now(),
    )
    .expect("valid preference")
    .apply_delta(0.5, 0.5, 0.5, now() + Duration::minutes(1))
    .expect("bounded preference update");
    assert_eq!(preference.valence(), 1.0);
    assert_eq!(preference.intensity(), 1.0);
    assert_eq!(preference.confidence(), 1.0);

    let interest = Interest::new(
        InterestId::new(),
        "AI Agent",
        1.0,
        0.85,
        0.8,
        MindSource::Seed,
        now(),
    )
    .expect("valid interest");
    let decayed = interest
        .decay(now() + Duration::hours(6), InterestTuning::default())
        .expect("valid decay");
    assert!((decayed.activation() - 0.5).abs() < 0.001);
    // 长期好感走的是慢尺度：六个小时几乎不动（30 天的半衰期）。
    assert!(
        decayed.long_term_affinity() > 0.84,
        "好感不该按激活度的速度掉：{}",
        decayed.long_term_affinity()
    );
}

#[test]
fn curiosity_expires_and_open_question_cannot_resurrect() {
    let curiosity = CuriosityItem::new(
        CuriosityId::new(),
        "为什么换工作？",
        Some(PersonId::new()),
        None,
        0.7,
        now(),
        Some(now() + Duration::hours(1)),
    )
    .expect("valid curiosity");
    let expired = curiosity
        .expire_if_due(now() + Duration::hours(2))
        .expect("expiry transition");
    assert_eq!(expired.status(), CuriosityStatus::Expired);

    let question = OpenQuestion::new(
        OpenQuestionId::new(),
        MindScope::Global,
        "前后说法是否指不同频率？",
        Vec::new(),
        0.5,
        now(),
    )
    .expect("valid open question")
    .transition(OpenQuestionStatus::Resolved, now() + Duration::minutes(1))
    .expect("resolution");
    assert!(
        question
            .transition(OpenQuestionStatus::Open, now() + Duration::minutes(2))
            .is_err()
    );
}

#[test]
fn agenda_dedupes_and_prunes_to_scope_limits() {
    let person = PersonId::new();
    let scope = MindScope::Person { person_id: person };
    let limits = InnerAgendaLimits {
        max_total: 2,
        max_per_person: 1,
        max_per_conversation: 1,
    };
    let mut agenda = InnerAgenda::empty(now());
    let low = AgendaItem::new(
        AgendaItemId::new(),
        scope,
        AgendaSubject::Curiosity(CuriosityId::new()),
        0.2,
        0.2,
        0.1,
        AgendaSource::Curiosity,
        now(),
    )
    .expect("valid item");
    let high = AgendaItem::new(
        AgendaItemId::new(),
        scope,
        AgendaSubject::Goal(crate::GoalId::new()),
        0.9,
        0.9,
        0.9,
        AgendaSource::Goal,
        now(),
    )
    .expect("valid item");
    agenda
        .upsert(low, limits, now())
        .expect("first agenda insert");
    agenda
        .upsert(high.clone(), limits, now())
        .expect("scope pruning");
    assert_eq!(agenda.items().len(), 1);
    assert_eq!(agenda.items()[0].id(), high.id());

    let refreshed = high
        .activate(1.0, now() + Duration::minutes(1))
        .expect("activation");
    agenda
        .upsert(refreshed, limits, now() + Duration::minutes(1))
        .expect("same id updates in place");
    assert_eq!(agenda.items().len(), 1);
}

#[tokio::test]
async fn snapshot_is_bounded_and_group_scope_does_not_leak_person_beliefs() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    services
        .self_model
        .put(&SelfModel::seed_yunxi(now()), None)
        .await
        .expect("seed self model");
    let person = PersonId::new();
    let conversation = ConversationId::new();
    let global = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "Rust 类型系统有价值",
        0.8,
        0.8,
        BeliefSource::Seed,
        Vec::new(),
        None,
        now(),
    )
    .expect("global belief");
    let private = Belief::new(
        BeliefId::new(),
        MindScope::Person { person_id: person },
        "用户喜欢 Rust",
        0.7,
        0.5,
        BeliefSource::Conversation,
        Vec::new(),
        None,
        now(),
    )
    .expect("private belief");
    services
        .beliefs
        .put(&global, None)
        .await
        .expect("store global belief");
    services
        .beliefs
        .put(&private, None)
        .await
        .expect("store private belief");

    let provider = MindSnapshotStoreProvider::new(services.clone());
    let direct = direct_event(person, conversation, "Rust");
    let direct_request = MindSnapshotRequest::for_event(
        &direct,
        None,
        MindSnapshotLimits {
            beliefs: 1,
            ..MindSnapshotLimits::default()
        },
        MindInfluenceMode::Shadow,
    )
    .expect("valid request");
    let snapshot = provider.snapshot(&direct_request).await.expect("snapshot");
    assert_eq!(snapshot.beliefs().len(), 1);
    assert_eq!(snapshot.influence_mode(), MindInfluenceMode::Shadow);

    let group = match direct.kind().clone() {
        WorldEventKind::MessageReceived(mut message) => {
            message.conversation_kind = ConversationKind::Group;
            WorldEvent::message_received(EventPriority::Normal, message)
        }
        _ => unreachable!(),
    };
    // Keep the explicit conversation scope supplied by the canonical event constructor.
    assert_eq!(
        group.scope(),
        EventScope::Conversation {
            conversation_id: conversation
        }
    );
    let group_request = MindSnapshotRequest::for_event(
        &group,
        None,
        MindSnapshotLimits::default(),
        MindInfluenceMode::Shadow,
    )
    .expect("valid group request");
    let group_snapshot = provider
        .snapshot(&group_request)
        .await
        .expect("group snapshot");
    assert!(
        group_snapshot
            .beliefs()
            .iter()
            .all(|belief| belief.scope != MindScope::Person { person_id: person })
    );
}

#[tokio::test]
async fn nonempty_snapshot_query_returns_only_relevant_state_or_no_opinion() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "Rust 类型系统有价值",
        0.9,
        0.8,
        BeliefSource::Seed,
        Vec::new(),
        None,
        now(),
    )
    .expect("belief");
    let preference = Preference::new(
        PreferenceId::new(),
        "Rust 类型系统",
        0.8,
        0.8,
        0.8,
        0.7,
        PreferenceSource::Experience,
        now(),
    )
    .expect("preference");
    let interest = Interest::new(
        InterestId::new(),
        "Rust 类型系统",
        0.9,
        0.8,
        0.6,
        MindSource::Experience,
        now(),
    )
    .expect("interest");
    services
        .beliefs
        .put(&belief, None)
        .await
        .expect("belief put");
    services
        .preferences
        .put(&preference, None)
        .await
        .expect("preference put");
    services
        .interests
        .put(&interest, None)
        .await
        .expect("interest put");

    let relevant = direct_event(
        PersonId::new(),
        ConversationId::new(),
        "你怎么看 Rust 类型系统？",
    );
    let relevant_request = MindSnapshotRequest::for_event(
        &relevant,
        None,
        MindSnapshotLimits::default(),
        MindInfluenceMode::Active,
    )
    .expect("relevant request");
    let provider = MindSnapshotStoreProvider::new(services.clone());
    let snapshot = provider
        .snapshot(&relevant_request)
        .await
        .expect("relevant snapshot");
    assert_eq!(snapshot.beliefs().len(), 1);
    assert_eq!(snapshot.preferences().len(), 1);
    assert_eq!(snapshot.interests().len(), 1);

    let unrelated = direct_event(
        PersonId::new(),
        ConversationId::new(),
        "烘焙面包时温度应该设多少？",
    );
    let unrelated_request = MindSnapshotRequest::for_event(
        &unrelated,
        None,
        MindSnapshotLimits::default(),
        MindInfluenceMode::Active,
    )
    .expect("unrelated request");
    let no_opinion = provider
        .snapshot(&unrelated_request)
        .await
        .expect("no-opinion snapshot");
    assert!(no_opinion.beliefs().is_empty());
    assert!(no_opinion.preferences().is_empty());
    assert!(no_opinion.interests().is_empty());

    assert_eq!(
        services
            .beliefs
            .relevant(&[MindScope::Global], "", now(), 8)
            .await
            .expect("maintenance belief listing")
            .len(),
        1,
        "empty maintenance queries must retain salience-based listing semantics"
    );
}

#[test]
fn storage_validation_bounds_never_undercut_the_policy_defaults() {
    // 存储层只保证"形状与量级不出格"，策略上限由 `Consolidation::prepare` 按
    // `ConsolidationConfig` 钳制。所以存储层的界**必须不小于**任何合法策略配置：
    // 一旦被改小，策略层刚允许的计划会被存储层拒掉，表现成"整批反思无故回滚"。
    let storage = storage_validation_config();
    let policy = ConsolidationConfig::default();
    assert!(storage.max_belief_delta >= policy.max_belief_delta);
    assert!(storage.max_preference_delta >= policy.max_preference_delta);
    assert!(storage.max_interest_affinity_delta >= policy.max_interest_affinity_delta);
    assert!(storage.max_updates_per_reflection >= policy.max_updates_per_reflection);
}

#[tokio::test]
async fn consolidation_clamps_updates_and_rejects_stale_snapshot() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    let event = direct_event(PersonId::new(), ConversationId::new(), "Rust");
    let input = ReflectionInput {
        trigger: ReflectionTrigger::HighSalienceEvent,
        depth: ReflectionDepth::Deep,
        scope: MindScope::Global,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::new(
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            base,
            now(),
        )
        .expect("empty versioned snapshot"),
        requested_at: now(),
        trace: event.trace(),
    };
    let mut proposal = ReflectionProposal::empty(&input);
    // 证据得给足：Phase 6 起幅度由证据质量决定，没有证据的提案推不动这个数，
    // 这条用例要考的"夹上限"就无从发生。
    proposal.belief_updates.push(with_evidence(
        BeliefUpdateProposal {
            operation: BeliefOperation::Upsert,
            belief_id: None,
            expected_version: None,
            scope: MindScope::Global,
            proposition: "Rust 类型系统总体有价值".to_owned(),
            confidence_delta: 1.0,
            stability_delta: 1.0,
            source: BeliefSource::Conversation,
            evidence_refs: Vec::new(),
            valid_until: None,
            nature: BeliefNature::Stance,
        },
        EvidencePolarity::Supports,
        1.0,
        3,
    ));
    let consolidation = Consolidation::new(ConsolidationConfig::default()).expect("config");
    let result = consolidation
        .consolidate(&services, &proposal)
        .await
        .expect("consolidation");
    assert_eq!(result.applied_updates, 1);
    let stored = services
        .beliefs
        .find_by_key(
            MindScope::Global,
            &common::normalized_key("Rust 类型系统总体有价值"),
        )
        .await
        .expect("lookup")
        .expect("stored belief");
    assert!((stored.confidence() - 0.7).abs() < 0.001);
    assert!((stored.stability() - 0.45).abs() < 0.001);
    assert!(
        consolidation
            .consolidate(&services, &proposal)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_change_of_mind_retires_the_old_belief_in_one_version_bump() {
    // 2026-09-15 定位到的线上故障：改主意那条路会给提案带上 `valid_until`，而
    // `apply_delta` 与 `retired_at` 各加一次版本，落库时就成了 "expected + 2"，
    // 存储层按契约拒绝，**整批反思一起回滚**——她永远无法真正改变看法。
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    let event = direct_event(PersonId::new(), ConversationId::new(), "Rust");
    let make_input = |base| ReflectionInput {
        trigger: ReflectionTrigger::HighSalienceEvent,
        depth: ReflectionDepth::Deep,
        scope: MindScope::Global,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::new(
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            base,
            now(),
        )
        .expect("empty versioned snapshot"),
        requested_at: now(),
        trace: event.trace(),
    };
    let proposition = "Rust 类型系统总体有价值";

    // 第一步：立一条看法。
    let mut proposal = ReflectionProposal::empty(&make_input(base));
    proposal.belief_updates.push(BeliefUpdateProposal {
        operation: BeliefOperation::Upsert,
        belief_id: None,
        expected_version: None,
        scope: MindScope::Global,
        proposition: proposition.to_owned(),
        confidence_delta: 0.2,
        stability_delta: 0.1,
        source: BeliefSource::Reflection,
        evidence_refs: Vec::new(),
        valid_until: None,
        nature: BeliefNature::Stance,
    });
    let consolidation = Consolidation::new(ConsolidationConfig::default()).expect("config");
    consolidation
        .consolidate(&services, &proposal)
        .await
        .expect("first upsert creates the belief");
    let stored = services
        .beliefs
        .find_by_key(MindScope::Global, &common::normalized_key(proposition))
        .await
        .expect("lookup")
        .expect("stored belief");
    assert_eq!(stored.version(), 1);

    // 第二步：改主意——同一条命题带着 `valid_until` 回来，版本必须恰好 +1。
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    let mut revision = ReflectionProposal::empty(&make_input(base));
    revision.belief_updates.push(BeliefUpdateProposal {
        operation: BeliefOperation::Retract,
        belief_id: Some(stored.id()),
        expected_version: Some(stored.version()),
        scope: MindScope::Global,
        proposition: proposition.to_owned(),
        confidence_delta: -0.1,
        stability_delta: -0.05,
        source: BeliefSource::Reflection,
        evidence_refs: Vec::new(),
        // 退休时刻必须晚于这条看法的创建时刻（validate 会拦），所以比固定测试
        // 时钟晚一分钟。
        valid_until: Some(now() + chrono::Duration::minutes(1)),
        nature: BeliefNature::Stance,
    });
    consolidation
        .consolidate(&services, &revision)
        .await
        .expect("改主意必须能落库：版本只该自增一次");
    let retired = services
        .beliefs
        .get(stored.id())
        .await
        .expect("lookup")
        .expect("belief survives retirement");
    assert_eq!(retired.version(), 2, "一次更新只自增一次版本");
    assert!(retired.valid_until().is_some(), "旧看法必须真的退休");
}

#[tokio::test]
async fn concurrent_updates_accept_only_one_expected_version() {
    let store = Arc::new(InMemoryMindStore::new());
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Global,
        "并发更新测试",
        0.5,
        0.5,
        BeliefSource::Seed,
        Vec::new(),
        None,
        now(),
    )
    .expect("valid belief");
    BeliefStore::put(store.as_ref(), &belief, None)
        .await
        .expect("initial insert");
    let first = belief
        .apply_delta(0.1, 0.0, &[], now() + Duration::seconds(1))
        .expect("update one");
    let second = belief
        .apply_delta(-0.1, 0.0, &[], now() + Duration::seconds(1))
        .expect("update two");
    let (left, right) = tokio::join!(
        BeliefStore::put(store.as_ref(), &first, Some(1)),
        BeliefStore::put(store.as_ref(), &second, Some(1)),
    );
    assert_ne!(left.is_ok(), right.is_ok());
}

#[tokio::test]
async fn erasure_removes_scoped_mind_data_but_keeps_global_self_state() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    services
        .self_model
        .put(&SelfModel::seed_yunxi(now()), None)
        .await
        .expect("seed self model");
    let person = PersonId::new();
    let belief = Belief::new(
        BeliefId::new(),
        MindScope::Person { person_id: person },
        "用户当前在找工作",
        0.7,
        0.4,
        BeliefSource::Conversation,
        Vec::new(),
        Some(now() + Duration::days(30)),
        now(),
    )
    .expect("person belief");
    services
        .beliefs
        .put(&belief, None)
        .await
        .expect("store belief");
    services
        .data_erasure
        .erase_person(person)
        .await
        .expect("erase person");
    assert!(services.beliefs.get(belief.id()).await.unwrap().is_none());
    assert!(services.self_model.get().await.unwrap().is_some());
}

#[test]
fn reflection_queue_is_bounded_and_coalesces_scope() {
    let queue = ReflectionQueue::new(ReflectionQueueConfig { capacity: 1 }).expect("queue");
    let event = direct_event(PersonId::new(), ConversationId::new(), "hi");
    let make_input = |at| ReflectionInput {
        trigger: ReflectionTrigger::Maintenance,
        depth: ReflectionDepth::Light,
        scope: MindScope::Global,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::empty(),
        requested_at: at,
        trace: event.trace(),
    };
    assert!(queue.enqueue(make_input(now())).expect("first enqueue"));
    assert!(
        !queue
            .enqueue(make_input(now() + Duration::minutes(1)))
            .expect("coalesced enqueue")
    );
    assert_eq!(queue.len(), 1);
    assert_eq!(
        queue.dequeue().expect("queued item").requested_at,
        now() + Duration::minutes(1)
    );
}

#[test]
fn reflection_queue_purges_erased_scopes_only() {
    let queue = ReflectionQueue::new(ReflectionQueueConfig { capacity: 4 }).expect("queue");
    let event = direct_event(PersonId::new(), ConversationId::new(), "hi");
    let person = PersonId::new();
    let conversation = ConversationId::new();
    let make_input = |scope| ReflectionInput {
        trigger: ReflectionTrigger::Maintenance,
        depth: ReflectionDepth::Light,
        scope,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::empty(),
        requested_at: now(),
        trace: event.trace(),
    };
    queue
        .enqueue(make_input(MindScope::Global))
        .expect("global enqueue");
    queue
        .enqueue(make_input(MindScope::Person { person_id: person }))
        .expect("person enqueue");
    queue
        .enqueue(make_input(MindScope::Conversation {
            conversation_id: conversation,
        }))
        .expect("conversation enqueue");

    assert_eq!(
        queue.purge_scopes(&[
            MindScope::Person { person_id: person },
            MindScope::Conversation {
                conversation_id: conversation,
            },
        ]),
        2
    );
    assert_eq!(queue.len(), 1);
    assert_eq!(
        queue.dequeue().expect("global remains").scope,
        MindScope::Global
    );
}

#[test]
fn batch_timestamps_never_rewind_interest_or_agenda_state() {
    // 反思批次带的是"批内最后一个事件的时间"，可能早于某条状态上次更新的时间。
    // 两个类型都提供 operation_time()，把操作时间顶到不早于已存状态，这样整批反思
    // 不会因为其中一条状态而失败（线上曾因此每天丢掉 39 批反思，只在日志里留一行
    // "interest decay predates stored state"）。
    let updated_at = now();
    let earlier = updated_at - Duration::minutes(5);
    let later = updated_at + Duration::minutes(1);

    let interest = Interest::new(
        InterestId::new(),
        "时间口径测试",
        0.8,
        0.8,
        0.5,
        MindSource::Experience,
        updated_at,
    )
    .expect("interest");
    assert_eq!(interest.operation_time(earlier), updated_at);
    assert_eq!(interest.operation_time(updated_at), updated_at);
    assert_eq!(interest.operation_time(later), later);
    // 直接用批次时间会失败，套上 operation_time 就没事——这正是修复前后的差别。
    assert!(interest.decay(earlier, InterestTuning::default()).is_err());
    assert!(
        interest
            .decay(interest.operation_time(earlier), InterestTuning::default())
            .is_ok()
    );

    let agenda = AgendaItem::new(
        AgendaItemId::new(),
        MindScope::Person {
            person_id: PersonId::new(),
        },
        AgendaSubject::Curiosity(CuriosityId::new()),
        0.5,
        0.5,
        0.5,
        AgendaSource::Curiosity,
        updated_at,
    )
    .expect("agenda");
    assert_eq!(agenda.operation_time(earlier), updated_at);
    assert!(agenda.decay(earlier, 6.0 * 60.0 * 60.0).is_err());
    assert!(
        agenda
            .decay(agenda.operation_time(earlier), 6.0 * 60.0 * 60.0)
            .is_ok()
    );
}

#[tokio::test]
async fn replaying_a_resolution_is_skipped_instead_of_failing_the_batch() {
    // 存储层要求每次 upsert 的版本**恰好** expected + 1，而 `transition` 打到已经
    // 处于目标状态的记录上时会原样返回、版本不涨。模型完全可能对同一个问题再提一次
    // Resolve（它看到的就是"这条已经了结"，重复提一次很正常），此前那会让整批反思
    // 以 VersionConflict 回滚——一条无害的重复提案拖垮整批。
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    let event = direct_event(PersonId::new(), ConversationId::new(), "Rust");
    let input = ReflectionInput {
        trigger: ReflectionTrigger::HighSalienceEvent,
        depth: ReflectionDepth::Deep,
        scope: MindScope::Global,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::new(
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            base,
            now(),
        )
        .expect("empty versioned snapshot"),
        requested_at: now(),
        trace: event.trace(),
    };
    let consolidation = Consolidation::new(ConsolidationConfig::default()).expect("config");

    // 第一次：给出这个问题并顺手了结掉。
    let mut first = ReflectionProposal::empty(&input);
    first
        .open_question_updates
        .push(OpenQuestionUpdateProposal {
            operation: OpenQuestionOperation::Upsert,
            question_id: None,
            expected_version: None,
            scope: MindScope::Global,
            question: "她到底喜不喜欢 Rust".to_owned(),
            related_beliefs: Vec::new(),
            salience: 0.6,
        });
    consolidation
        .consolidate(&services, &first)
        .await
        .expect("首次提案");
    let question = services
        .open_questions
        .find_open_by_key(
            MindScope::Global,
            &common::normalized_key("她到底喜不喜欢 Rust"),
        )
        .await
        .expect("lookup")
        .expect("stored question");
    let resolved_at = now() + Duration::minutes(1);
    let mut resolve = ReflectionProposal::empty(&input);
    resolve.base_snapshot_version = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    resolve.proposed_at = resolved_at;
    resolve
        .open_question_updates
        .push(OpenQuestionUpdateProposal {
            operation: OpenQuestionOperation::Resolve,
            question_id: Some(question.id()),
            expected_version: Some(question.version()),
            scope: MindScope::Global,
            question: "她到底喜不喜欢 Rust".to_owned(),
            related_beliefs: Vec::new(),
            salience: 0.6,
        });
    let resolved = consolidation
        .consolidate(&services, &resolve)
        .await
        .expect("第一次了结");
    assert_eq!(resolved.applied_updates, 1, "了结应当真的写进去");

    let resolved = services
        .open_questions
        .get(question.id())
        .await
        .expect("lookup")
        .expect("stored question");
    assert_eq!(resolved.status(), OpenQuestionStatus::Resolved);

    // 第二次：模型读到的是"已经 Resolved"的这一条，又提了一次 Resolve。
    // 它给的 expected_version 是刚读到的那一版，所以这不是过期提案，
    // 而是一条无害的重复提案——必须跳过，不能让整批回滚。
    let mut replay = ReflectionProposal::empty(&input);
    replay.base_snapshot_version = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    replay.proposed_at = resolved_at + Duration::minutes(1);
    replay
        .open_question_updates
        .push(OpenQuestionUpdateProposal {
            operation: OpenQuestionOperation::Resolve,
            question_id: Some(question.id()),
            expected_version: Some(resolved.version()),
            scope: MindScope::Global,
            question: "她到底喜不喜欢 Rust".to_owned(),
            related_beliefs: Vec::new(),
            salience: 0.6,
        });
    let replayed = consolidation
        .consolidate(&services, &replay)
        .await
        .expect("重复了结不该让整批回滚");
    assert_eq!(replayed.applied_updates, 0, "已经了结的问题不该再写一次");
    let stored = services
        .open_questions
        .get(question.id())
        .await
        .expect("lookup")
        .expect("stored question");
    assert_eq!(stored.status(), OpenQuestionStatus::Resolved);
    assert_eq!(stored.version(), resolved.version(), "跳过之后版本不该动");

    // 过期提案仍然要被拦下：跳过的只是"当前版本 + 已经满足"，不是放弃乐观并发。
    let mut stale = ReflectionProposal::empty(&input);
    stale.base_snapshot_version = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    stale.proposed_at = resolved_at + Duration::minutes(2);
    stale
        .open_question_updates
        .push(OpenQuestionUpdateProposal {
            operation: OpenQuestionOperation::Resolve,
            question_id: Some(question.id()),
            expected_version: Some(question.version()),
            scope: MindScope::Global,
            question: "她到底喜不喜欢 Rust".to_owned(),
            related_beliefs: Vec::new(),
            salience: 0.6,
        });
    assert!(
        consolidation.consolidate(&services, &stale).await.is_err(),
        "拿旧版本号来的提案仍应冲突"
    );
}

#[tokio::test]
async fn replaying_an_agenda_resolution_is_skipped_instead_of_failing_the_batch() {
    let store = Arc::new(InMemoryMindStore::new());
    let services = MindServices::from_store(Arc::clone(&store));
    let base = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    let event = direct_event(PersonId::new(), ConversationId::new(), "Rust");
    let input = ReflectionInput {
        trigger: ReflectionTrigger::HighSalienceEvent,
        depth: ReflectionDepth::Deep,
        scope: MindScope::Global,
        recent_events: Vec::new(),
        salient_memories: Vec::new(),
        open_loop_summaries: Vec::new(),
        goal_summaries: Vec::new(),
        mind: MindSnapshot::new(
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            MindInfluenceMode::Shadow,
            base,
            now(),
        )
        .expect("empty versioned snapshot"),
        requested_at: now(),
        trace: event.trace(),
    };
    let consolidation = Consolidation::new(ConsolidationConfig::default()).expect("config");
    let subject = AgendaSubject::Curiosity(CuriosityId::new());

    let mut first = ReflectionProposal::empty(&input);
    first.agenda_updates.push(AgendaUpdateProposal {
        operation: AgendaOperation::Activate,
        item_id: None,
        expected_version: None,
        scope: MindScope::Global,
        subject: subject.clone(),
        salience: 0.5,
        activation: 0.5,
        stability: 0.5,
        source: AgendaSource::Curiosity,
        defer_until: None,
    });
    consolidation
        .consolidate(&services, &first)
        .await
        .expect("首次提案");
    let item = services
        .agenda
        .find_active_by_key(MindScope::Global, &subject.dedupe_key())
        .await
        .expect("lookup")
        .expect("stored agenda item");

    let resolved_at = now() + Duration::minutes(1);
    let mut resolve = ReflectionProposal::empty(&input);
    resolve.base_snapshot_version = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    resolve.proposed_at = resolved_at;
    resolve.agenda_updates.push(AgendaUpdateProposal {
        operation: AgendaOperation::Resolve,
        item_id: Some(item.id()),
        expected_version: Some(item.version()),
        scope: MindScope::Global,
        subject: subject.clone(),
        salience: 0.5,
        activation: 0.5,
        stability: 0.5,
        source: AgendaSource::Curiosity,
        defer_until: None,
    });
    consolidation
        .consolidate(&services, &resolve)
        .await
        .expect("第一次了结");

    let resolved = services
        .agenda
        .get(item.id())
        .await
        .expect("lookup")
        .expect("stored agenda item");
    let mut replay = ReflectionProposal::empty(&input);
    replay.base_snapshot_version = services
        .consolidation
        .current_version()
        .await
        .expect("version");
    replay.proposed_at = resolved_at + Duration::minutes(1);
    replay.agenda_updates.push(AgendaUpdateProposal {
        operation: AgendaOperation::Resolve,
        item_id: Some(item.id()),
        expected_version: Some(resolved.version()),
        scope: MindScope::Global,
        subject: subject.clone(),
        salience: 0.5,
        activation: 0.5,
        stability: 0.5,
        source: AgendaSource::Curiosity,
        defer_until: None,
    });
    let replayed = consolidation
        .consolidate(&services, &replay)
        .await
        .expect("终态议程的重复提案不该让整批回滚");
    assert_eq!(replayed.applied_updates, 0, "终态议程不该再被改写");
    let stored = services
        .agenda
        .get(item.id())
        .await
        .expect("lookup")
        .expect("stored agenda item");
    assert_eq!(stored.status(), AgendaStatus::Resolved);
    assert_eq!(stored.version(), resolved.version(), "跳过之后版本不该动");
}

/// P8 新增的裁决规则：被强证据反复挑战、且这次掉完已经站不住的看法，**该退休了**。
///
/// 三道闸门各自都要有分量，所以这里逐条证明"缺一条就不推翻"。
#[test]
fn a_belief_that_cannot_stand_after_strong_repeated_challenges_is_overturned() {
    let at = now();
    let belief = |confidence: f32, challenges: u32| {
        let mut belief = Belief::new(
            BeliefId::new(),
            MindScope::Global,
            "她会在周五之前回话",
            confidence,
            0.4,
            BeliefSource::Reflection,
            Vec::new(),
            None,
            at,
        )
        .expect("bounded belief");
        for _ in 0..challenges {
            belief = belief
                .apply_delta(-0.01, 0.0, &[], at + Duration::seconds(1))
                .expect("a small negative delta is a challenge");
        }
        belief
    };

    // 三条都满足：证据够强（0.7 ≥ 0.6）、被挑战过（1 ≥ 1）、掉完只剩 0.15 ≤ 0.2。
    let overturns = crate::memory::consolidation::overturns;
    assert!(overturns(&belief(0.25, 1), 0.7, -0.10));
    // 证据不够强：那只是"有人这么说"，不是"她是错的"。
    assert!(!overturns(&belief(0.25, 1), 0.5, -0.10));
    // 一次反对不够：被挑战 ≠ 被说服。
    assert!(!overturns(&belief(0.25, 0), 0.7, -0.10));
    // 置信度还高：她仍然站得住，退休就是替她改主意。
    assert!(!overturns(&belief(0.9, 3), 0.7, -0.10));
}
