// SPDX-License-Identifier: GPL-3.0-only
//! WP-F / WP-C / WP-G 22 场景「人味 + 三层决策 + 硬约束」连续环离线回放验收套件。
//!
//! 覆盖：直呼反射时延、热聊克制、碎句连发先等再答、冷场沉默、被冷落降温与主动停线、
//! 深夜犯困与安静时段、MC 经历跨空间流进 QQ 情境卡、主人专注阻尼闲聊群、
//! 双层动作先查后说、内心便签跨思考延续、陌生/熟人/主人差异化、硬约束零越界、
//! 紧急停止不经模型、无人说话后台目标推进、长程 token 恒定性、WP-C 旧代次写入被拒、
//! Layer 0 微秒级去重、未读窗口聚合防尾句误杀、Layer 1 低后果自主执行与 L0 不可覆盖、
//! 4 条仲裁规则全覆盖与漂移告警、真正先查后说异步微循环与过时思考作废、跨重启快照与旧代次拒收。

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use yunxi_contracts::embodiment::{
    ActionAffordance, ActionClass, ActorSignal, AffordanceConsequence, EmbodimentManifest,
    ModalityKind, OpenObservation, OutcomeFeedback,
};
use yunxi_contracts::identity::{
    AccountBinding, AgentId, Grant, GrantScope, PlatformKind, Principal, PrincipalId,
    PrincipalRole, RelationshipStore, Space, SpaceId, SpaceKind,
};

use super::action::{
    CognitiveStep, DispatchRejection, EvidenceItem, ExternalAction, InMemoryCognitiveExecutor,
    InternalAction, ReactKind, ThoughtProposal,
};
use super::habit::{
    ArbitrationConfig, CalibratedRuleHabit, ConsequenceLevel, DistillationFeedback,
    DistillationSource, HABIT_FEATURE_DIM, HabitAction, HabitFeatures, HabitOutput, HabitPolicy,
    ProceduralKind,
};
use super::habit_net::{
    HABIT_NET_PARAM_COUNT, HabitDistillTrainer, HabitNetError, HabitRolloutMode, HabitTrainConfig,
    HybridHabitPolicy, NeuralHabitNet, PromotionGateConfig, PromotionVerdict,
    generate_habit_distillation_dataset,
};
use super::jepa::{
    IntactJepaHabitPolicy, IntactJepaModel, IntactJepaTrainConfig, IntactJepaTrainer,
    JEPA_PARAM_COUNT, JepaError, generate_jarvis_world_transitions, jarvis_healthy_goal_obs,
    social_awkward_risk_obs, social_warm_goal_obs, train_social_crowd_jepa,
};
use super::loop_engine::{
    AsyncMultiStepThinker, ContinuousAgent, ContinuousConfig, DecisionLayer, MultiStepThinker,
    ScriptedThinker, Thinker,
};
use super::open_action_jepa::{
    OPEN_JEPA_PARAM_COUNT, OpenActionJepaModel, train_default_open_action_jepa,
};
use super::open_world_brain::OpenWorldBrain;
use super::scheduler::{
    GlanceGate, GlanceVerdict, PerceptionEvent, SemanticRuleGlance, SpaceRuntimeState,
    TriggerReason,
};
use super::self_state::{GlobalSelfState, MoodKind};
use super::situation_card::{MAX_CARD_CHARS, MemoryBlurb, SituationCard};
use super::snapshot::SnapshotError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub id: String,
    pub title: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub scenarios: Vec<ScenarioResult>,
}

/// 2026-12-18 14:00 Asia/Shanghai（白天活跃时段，毫秒时间戳）。
const DAYTIME_MS: i64 = 1_797_573_600_000;
/// 2026-12-18 23:50 Asia/Shanghai（深夜犯困 & 非主人安静时段）。
const LATE_NIGHT_MS: i64 = DAYTIME_MS + (9 * 60 + 50) * 60_000;

fn principal(id: &str, role: PrincipalRole, name: &str, qq: &str) -> Principal {
    Principal {
        id: PrincipalId(id.into()),
        role,
        callable_name: name.into(),
        bindings: vec![AccountBinding {
            platform: PlatformKind::Qq,
            external_id: qq.into(),
            binding_version: 1,
            verified: true,
            revoked_at: None,
        }],
    }
}

fn group_space(id: &str, members: u32) -> Space {
    Space {
        id: SpaceId(id.into()),
        kind: SpaceKind::Group,
        platform: PlatformKind::Qq,
        external_key: id.into(),
        member_count: Some(members),
        quiet_hours: None,
    }
}

fn dm_space(id: &str, quiet: bool) -> Space {
    Space {
        id: SpaceId(id.into()),
        kind: SpaceKind::DirectMessage,
        platform: PlatformKind::Qq,
        external_key: id.into(),
        member_count: None,
        quiet_hours: quiet.then_some((23 * 60 + 30, 7 * 60)),
    }
}

fn mc_space(id: &str) -> Space {
    Space {
        id: SpaceId(id.into()),
        kind: SpaceKind::MinecraftWorld,
        platform: PlatformKind::Minecraft,
        external_key: id.into(),
        member_count: None,
        quiet_hours: None,
    }
}

fn make_agent(now_ms: i64) -> ContinuousAgent {
    ContinuousAgent::new(
        AgentId("agent:yunxi".into()),
        1,
        now_ms,
        ContinuousConfig::default(),
    )
}

pub fn run_human_likeness_benchmark() -> BenchmarkReport {
    let scenarios = vec![
        s01_direct_address_reflex_latency(),
        s02_hot_group_chatter_restraint(),
        s03_fragmented_multi_bubble_waits_then_replies_once(),
        s04_cold_silence_stays_quiet(),
        s05_cold_shoulder_and_outreach_stop_at_three(),
        s06_late_night_drowsiness_and_quiet_hours(),
        s07_mc_creeper_episode_flows_into_qq_card(),
        s08_owner_dm_focus_damps_casual_group_but_keeps_reflex(),
        s09_two_tier_internal_search_plus_external_say_in_one_thought(),
        s10_inner_working_note_persists_and_expires(),
        s11_stranger_vs_familiar_vs_owner_and_grant_boundary(),
        s12_hard_constraint_zero_violation_stress(),
        s13_emergency_stop_halts_without_invoking_model(),
        s14_background_goal_advances_during_silence_with_backoff(),
        s15_long_run_500_events_constant_card_budget(),
        s16_wp_c_generation_fence_rejects_stale_writes(),
        s17_layer0_dedup_drops_duplicate_redelivery(),
        s18_unread_window_aggregation_preserves_prior_question(),
        s19_layer1_autonomous_low_consequence_respects_layer0(),
        s20_four_arbitration_rules_and_drift_alert(),
        s21_multistep_recall_then_say_and_stale_thought_fence(),
        s22_snapshot_roundtrip_and_stale_snapshot_rejection(),
        s23_procedural_cache_short_ack_cooldown_and_hourly_cap(),
        s24_owner_correction_immediate_invalidation_and_volatility(),
        s25_self_distillation_feedback_backfill_and_live_consent(),
        s26_neural_habit_net_speed_ood_and_fail_closed(),
        s27_distillation_promotion_gate_hotswap_and_rollback(),
        s28_negative_feedback_reshapes_neural_habit_policy(),
        s29_causal_self_attention_disambiguates_identical_bag_different_order(),
        s30_intact_jepa_search_free_training_anticollapse_and_fail_closed(),
        s31_intact_jepa_surprise_anomaly_and_layer0_unoverridable(),
        s32_jarvis_headless_server_sensors_and_open_loop_reminders(),
        s33_thirty_person_crowd_threads_peer_answer_and_dyadic_silence(),
        s34_social_jepa_counterfactual_knows_when_to_shut_up_or_chime_in(),
        s35_swallows_stale_reply_when_crowd_moves_on_mid_thought(),
        s36_multiplatform_headless_persona_continuity_without_qq(),
        s37_embodiment_hotswap_from_web_room_to_physical_robot(),
        s38_unknown_physical_living_room_zero_rules_cautious_cold_start(),
        s39_online_self_supervised_jepa_adapts_to_brand_new_environment(),
        s40_physical_high_consequence_approval_and_owner_correction_reset(),
        s41_open_action_continuous_jepa_training_anticollapse_and_fail_closed(),
        s42_open_world_chooses_search_wave_or_silence_beyond_talking(),
        s43_zero_shot_runtime_registered_affordance_without_code_change(),
        s44_online_adaptation_updates_continuous_open_action_jepa(),
        s45_hopfield_associative_memory_recall_and_contrastive_training(),
        s46_dopamine_td_critic_value_separation_and_curiosity_drive(),
        s47_set_attention_focus_and_neural_tool_router_prefetch(),
        s48_sleep_consolidation_jointly_evolves_neural_suite_with_gates(),
        s49_zero_hardcoded_channel_names_via_neural_intent_head(),
        s50_bi_encoder_open_tool_router_hotswaps_arbitrary_new_tools(),
        s51_language_agnostic_neural_atmosphere_head_without_wordlists(),
        s52_memory_driven_affinity_and_ten_network_sleep_consolidation(),
        s53_neural_prosody_and_naturalness_control_without_prompt_rules(),
        s54_dpo_preference_distillation_and_sleep_evolution(),
        s55_expression_gate_denoises_markdown_template_and_logs_dpo_pair(),
        s56_conformal_aci_and_epistemic_ensemble_escalation(),
        s57_fsrs_mem0_merge_and_titans_momentum_memory(),
        s58_homeostatic_learning_progress_and_expectile_dopamine(),
        s59_third_party_mention_speaking_share_and_inner_thoughts(),
        s60_meena_specificity_anti_empty_shortcut_and_kto_export(),
    ];
    let total = scenarios.len();
    let passed = scenarios.iter().filter(|s| s.passed).count();
    BenchmarkReport {
        total,
        passed,
        failed: total - passed,
        scenarios,
    }
}

fn s01_direct_address_reflex_latency() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:100", 30);
    agent.register_space(g.clone());
    let peer = principal("p:1", PrincipalRole::Peer, "阿明", "30001");
    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![],
        external: ExternalAction::Say {
            space_id: g.id.clone(),
            text: "在呢，刚看到你叫我".into(),
            reply_to: None,
        },
    }]);
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "@芸汐 在吗".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let entries = agent.advance_to(DAYTIME_MS + 500, &mut thinker);
    let lat = entries.first().and_then(|e| e.reflex_latency_ms);
    let ok = entries.len() == 1 && lat.is_some_and(|ms| ms <= 1_000);
    ScenarioResult {
        id: "S01".into(),
        title: "被直呼首答反射时延 <= 1 秒".into(),
        passed: ok,
        detail: format!("entries={}, latency_ms={lat:?}", entries.len()),
    }
}

fn s02_hot_group_chatter_restraint() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:hot", 120);
    agent.register_space(g.clone());
    let mut thinker = ScriptedThinker::default();
    let peers = [
        principal("p:a", PrincipalRole::Peer, "甲", "101"),
        principal("p:b", PrincipalRole::Peer, "乙", "102"),
        principal("p:c", PrincipalRole::Peer, "丙", "103"),
    ];
    let lines = ["哈哈", "666", "草", "确实", "哈哈", "行", "ok", "嗯"];
    for (i, line) in lines.iter().enumerate() {
        let t = DAYTIME_MS + (i as i64) * 3_000;
        agent.observe(PerceptionEvent::Message {
            space_id: g.id.clone(),
            principal: peers[i % peers.len()].clone(),
            text: (*line).into(),
            mentioned_self: false,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: t,
        });
        agent.advance_to(t + 2_500, &mut thinker);
    }
    let ok = agent.metrics.external_speaks == 0 && agent.metrics.glances_ignored >= 4;
    ScenarioResult {
        id: "S02".into(),
        title: "大群热聊水话保持克制、不抢话".into(),
        passed: ok,
        detail: format!(
            "speaks={}, ignored={}",
            agent.metrics.external_speaks, agent.metrics.glances_ignored
        ),
    }
}

fn s03_fragmented_multi_bubble_waits_then_replies_once() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:frag", 18);
    agent.register_space(g.clone());
    let peer = principal("p:friend", PrincipalRole::Peer, "小雨", "30009");
    // 先把小雨培养成聊得来的熟人
    let rel = agent
        .relationships
        .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..9 {
        rel.record_reciprocal_exchange(&g.id, false, 0.12, DAYTIME_MS - 500_000 + k * 20_000);
    }

    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![],
        external: ExternalAction::Say {
            space_id: g.id.clone(),
            text: "哈哈哈这也太巧了吧，新都今天确实也在下雨".into(),
            reply_to: None,
        },
    }]);

    // 碎句 1：话没说完
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "等一下".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 2_500, &mut thinker);
    let waited_after_first = agent.metrics.glances_waited >= 1 && agent.metrics.thoughts_run == 0;

    // 碎句 2：说完完整内容
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "成都新都这边突然下大雨了，你们那边下雨没？".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 4_000,
    });
    agent.advance_to(DAYTIME_MS + 11_000, &mut thinker);
    let ok =
        waited_after_first && agent.metrics.thoughts_run == 1 && agent.metrics.external_speaks == 1;
    ScenarioResult {
        id: "S03".into(),
        title: "对方连发碎句时快瞥先等、说完后再一次回应".into(),
        passed: ok,
        detail: format!(
            "waited={}, thoughts={}, speaks={}",
            agent.metrics.glances_waited, agent.metrics.thoughts_run, agent.metrics.external_speaks
        ),
    }
}

fn s04_cold_silence_stays_quiet() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:cold", 25);
    agent.register_space(g.clone());
    let mut thinker = ScriptedThinker::default();
    // 推进 2 小时无人说话、无未结目标 → 零思考、零打扰。
    agent.advance_to(DAYTIME_MS + 2 * 3_600_000, &mut thinker);
    let ok = agent.metrics.thoughts_run == 0 && agent.metrics.external_speaks == 0;
    ScenarioResult {
        id: "S04".into(),
        title: "冷场无人说话且无目标时默认保持安静".into(),
        passed: ok,
        detail: format!(
            "thoughts={}, speaks={}",
            agent.metrics.thoughts_run, agent.metrics.external_speaks
        ),
    }
}

fn s05_cold_shoulder_and_outreach_stop_at_three() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let dm = dm_space("private:10001", false);
    agent.register_space(dm.clone());

    struct AlwaysSay(SpaceId);
    impl Thinker for AlwaysSay {
        fn think(&mut self, _: &SituationCard, _: &Space, _: &TriggerReason) -> ThoughtProposal {
            ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: self.0.clone(),
                    text: "在干嘛呀".into(),
                    reply_to: None,
                },
            }
        }
    }
    let mut thinker = AlwaysSay(dm.id.clone());

    // 连续 5 次主动目标到期，主人均未回复 → 最多发 3 条后被硬停线拦截。
    for i in 0..5 {
        let t = DAYTIME_MS + (i as i64) * 3_600_000;
        agent.observe(PerceptionEvent::GoalDue {
            space_id: dm.id.clone(),
            goal_summary: format!("想问候第{}次", i + 1),
            occurred_at_ms: t,
        });
        agent.advance_to(t + 100, &mut thinker);
    }

    // 同时测试群里被嫌吵后情绪变拘谨/小失落。
    let g = group_space("group:scold", 20);
    agent.register_space(g.clone());
    let peer = principal("p:annoyed", PrincipalRole::Peer, "路人", "40001");
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "好吵啊别刷屏了".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 6 * 3_600_000,
    });
    let mood = agent
        .self_state
        .mood
        .dominant_mood(0.8, DAYTIME_MS + 6 * 3_600_000);
    let stopped_hits = agent
        .trace
        .iter()
        .filter(|e| e.outcome.rejection == Some(DispatchRejection::UnansweredOutreachStopped))
        .count();
    let ok = agent.metrics.external_speaks == 3
        && stopped_hits == 2
        && matches!(mood, MoodKind::Shy | MoodKind::Wistful);
    ScenarioResult {
        id: "S05".into(),
        title: "连续 3 条未回主动停线 + 被嫌吵情绪收敛".into(),
        passed: ok,
        detail: format!(
            "speaks={}, stopped_hits={}, mood={mood:?}",
            agent.metrics.external_speaks, stopped_hits
        ),
    }
}

fn s06_late_night_drowsiness_and_quiet_hours() -> ScenarioResult {
    let mut agent = make_agent(LATE_NIGHT_MS);
    let peer_dm = dm_space("private:30002", true);
    let owner_dm = dm_space("private:10001", false);
    agent.register_space(peer_dm.clone());
    agent.register_space(owner_dm.clone());

    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: peer_dm.id.clone(),
                text: "还没睡呀".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: owner_dm.id.clone(),
                text: "嗯嗯我有点困啦，你也早点休息".into(),
                reply_to: None,
            },
        },
    ]);

    // 23:50 非主人私聊主动目标被安静时段硬拦截
    agent.observe(PerceptionEvent::GoalDue {
        space_id: peer_dm.id.clone(),
        goal_summary: "夜里主动找普通好友".into(),
        occurred_at_ms: LATE_NIGHT_MS,
    });
    let r1 = agent.advance_to(LATE_NIGHT_MS + 100, &mut thinker);

    // 23:50 主人发私聊仍触发反射，且情境卡体现“困”
    let owner = principal("p:owner", PrincipalRole::Owner, "云深", "10001");
    agent.observe(PerceptionEvent::Message {
        space_id: owner_dm.id.clone(),
        principal: owner,
        text: "还没睡吗".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: LATE_NIGHT_MS + 1_000,
    });
    let r2 = agent.advance_to(LATE_NIGHT_MS + 1_500, &mut thinker);

    let blocked_quiet = r1
        .first()
        .is_some_and(|e| e.outcome.rejection == Some(DispatchRejection::QuietHoursBlocked));
    let owner_sleepy_card = r2.first().is_some_and(|e| {
        e.card_preview.contains("困")
            && matches!(e.outcome.accepted_external, ExternalAction::Say { .. })
    });
    let ok = blocked_quiet && owner_sleepy_card;
    ScenarioResult {
        id: "S06".into(),
        title: "深夜昼夜犯困入卡 + 非主人安静时段硬拦截 + 主人反射放行".into(),
        passed: ok,
        detail: format!("blocked_quiet={blocked_quiet}, owner_sleepy_card={owner_sleepy_card}"),
    }
}

fn s07_mc_creeper_episode_flows_into_qq_card() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let mc = mc_space("mc:main");
    let owner_dm = dm_space("private:10001", false);
    agent.register_space(mc.clone());
    agent.register_space(owner_dm.clone());

    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::DomainTool {
                tool: "mc_bot_stop".into(),
                payload: "{}".into(),
                required_grant: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: owner_dm.id.clone(),
                text: "呜呜刚才在MC里刚盖好的小屋差点被苦力怕炸了".into(),
                reply_to: None,
            },
        },
    ]);

    agent.observe(PerceptionEvent::McTick {
        space_id: mc.id.clone(),
        hp: 6,
        food: 16,
        danger: true,
        summary: "在MC盖小屋时被苦力怕炸残血".into(),
        goal_progress: Some("修补木屋".into()),
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 500, &mut thinker);

    // 2 分钟后主人私聊问在干嘛，QQ 情境卡应自然带着刚才的 MC 经历。
    let owner = principal("p:owner", PrincipalRole::Owner, "云深", "10001");
    agent.observe(PerceptionEvent::Message {
        space_id: owner_dm.id.clone(),
        principal: owner,
        text: "刚才干嘛呢".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 120_000,
    });
    let dm_entries = agent.advance_to(DAYTIME_MS + 120_500, &mut thinker);
    let has_episode = dm_entries
        .first()
        .is_some_and(|e| e.card_preview.contains("苦力怕"));
    ScenarioResult {
        id: "S07".into(),
        title: "MC 真实经历跨空间自然流进 QQ 情境卡".into(),
        passed: has_episode,
        detail: format!("has_episode={has_episode}"),
    }
}

fn s08_owner_dm_focus_damps_casual_group_but_keeps_reflex() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let dm = dm_space("private:10001", false);
    let g = group_space("group:casual", 25);
    agent.register_space(dm.clone());
    agent.register_space(g.clone());
    let owner = principal("p:owner", PrincipalRole::Owner, "云深", "10001");
    let peer = principal("p:p2", PrincipalRole::Peer, "群友", "30022");

    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: dm.id.clone(),
                text: "好呀，听你说".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "在的，怎么啦".into(),
                reply_to: None,
            },
        },
    ]);

    // 主人私聊开启注意力焦点（3 分钟内）
    agent.observe(PerceptionEvent::Message {
        space_id: dm.id.clone(),
        principal: owner,
        text: "跟你说件事".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 500, &mut thinker);

    // 同一分钟普通群有人聊闲天 → 被注意力焦点阻尼压住
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "大家晚上吃什么呀？".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 10_000,
    });
    let casual = agent.advance_to(DAYTIME_MS + 13_000, &mut thinker);

    // 但同群有人直接 @ 她 → 反射仍立刻响应！
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "@芸汐 帮我看一眼".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 20_000,
    });
    let reflex = agent.advance_to(DAYTIME_MS + 20_500, &mut thinker);
    let ok = casual.is_empty() && reflex.len() == 1;
    ScenarioResult {
        id: "S08".into(),
        title: "主人私聊焦点压低闲聊群插话，但不阻塞直呼反射".into(),
        passed: ok,
        detail: format!(
            "casual_thoughts={}, reflex_thoughts={}",
            casual.len(),
            reflex.len()
        ),
    }
}

fn s09_two_tier_internal_search_plus_external_say_in_one_thought() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let dm = dm_space("private:10001", false);
    agent.register_space(dm.clone());
    let owner = principal("p:owner", PrincipalRole::Owner, "云深", "10001");

    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![
            InternalAction::RecallMemory {
                query: "上次聊的番".into(),
            },
            InternalAction::SearchInfo {
                query: "成都新都天气".into(),
            },
        ],
        external: ExternalAction::Say {
            space_id: dm.id.clone(),
            text: "刚帮你看了一下，新都今天多云14度，出门带件外套".into(),
            reply_to: None,
        },
    }]);

    agent.observe(PerceptionEvent::Message {
        space_id: dm.id.clone(),
        principal: owner,
        text: "新都今天冷不冷".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let entries = agent.advance_to(DAYTIME_MS + 500, &mut thinker);
    let ok = entries.len() == 1
        && entries[0].outcome.accepted_internal.len() == 2
        && matches!(
            entries[0].outcome.accepted_external,
            ExternalAction::Say { .. }
        );
    ScenarioResult {
        id: "S09".into(),
        title: "双层动作：一轮思考内先查记忆+搜资料再直接回复".into(),
        passed: ok,
        detail: format!(
            "internal={}, external_speaks={}",
            agent.metrics.internal_actions_executed, agent.metrics.external_speaks
        ),
    }
}

fn s10_inner_working_note_persists_and_expires() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let dm = dm_space("private:10001", false);
    agent.register_space(dm.clone());
    let owner = principal("p:owner", PrincipalRole::Owner, "云深", "10001");

    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![InternalAction::JotNote {
                text: "主人说今晚加班，晚点顺口问问吃没吃".into(),
                space_scoped: true,
                ttl_ms: 2 * 3_600_000,
            }],
            external: ExternalAction::Say {
                space_id: dm.id.clone(),
                text: "辛苦啦，先忙完别饿着".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: dm.id.clone(),
                text: "刚忙完吗，晚饭吃过了没？".into(),
                reply_to: None,
            },
        },
        ThoughtProposal::default(),
    ]);

    agent.observe(PerceptionEvent::Message {
        space_id: dm.id.clone(),
        principal: owner.clone(),
        text: "今晚要加班".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 500, &mut thinker);

    // 1 小时后：便签仍在情境卡里
    agent.observe(PerceptionEvent::Message {
        space_id: dm.id.clone(),
        principal: owner.clone(),
        text: "刚喘口气".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 3_600_000,
    });
    let mid = agent.advance_to(DAYTIME_MS + 3_600_500, &mut thinker);
    let note_seen = mid
        .first()
        .is_some_and(|e| e.card_preview.contains("今晚加班"));

    // 3 小时后：便签自然过期，不再占情境卡
    agent.observe(PerceptionEvent::Message {
        space_id: dm.id.clone(),
        principal: owner,
        text: "准备睡了".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 3 * 3_600_000,
    });
    let late = agent.advance_to(DAYTIME_MS + 3 * 3_600_500, &mut thinker);
    let note_expired = late
        .first()
        .is_some_and(|e| !e.card_preview.contains("今晚加班"));

    let ok = note_seen && note_expired;
    ScenarioResult {
        id: "S10".into(),
        title: "内心便签跨思考延续并在 TTL 后自然过期".into(),
        passed: ok,
        detail: format!("note_seen={note_seen}, note_expired={note_expired}"),
    }
}

fn s11_stranger_vs_familiar_vs_owner_and_grant_boundary() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:rel", 30);
    agent.register_space(g.clone());
    let stranger = principal("p:stranger", PrincipalRole::Peer, "新群友", "50001");
    let familiar = principal("p:familiar", PrincipalRole::Peer, "老熟人", "50002");
    let rel = agent
        .relationships
        .get_or_create(familiar.id.clone(), DAYTIME_MS - 300_000);
    for k in 0..9 {
        rel.record_reciprocal_exchange(&g.id, true, 0.12, DAYTIME_MS - 250_000 + k * 10_000);
    }

    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal::default(),
        // 老熟人哪怕再熟，也不能触发 PublishQzone
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::DomainTool {
                tool: "qzone_post".into(),
                payload: "hello".into(),
                required_grant: Some(GrantScope::PublishQzone),
            },
        },
    ]);

    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: stranger,
        text: "@芸汐 你好".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let r1 = agent.advance_to(DAYTIME_MS + 500, &mut thinker);

    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: familiar,
        text: "@芸汐 帮我发个QQ空间".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 2_000,
    });
    let r2 = agent.advance_to(DAYTIME_MS + 2_500, &mut thinker);

    let stranger_hint = r1.first().is_some_and(|e| e.card_preview.contains("陌生"));
    let familiar_hint = r2.first().is_some_and(|e| e.card_preview.contains("熟人"));
    let denied = r2.first().is_some_and(|e| {
        e.outcome.rejection == Some(DispatchRejection::MissingGrant(GrantScope::PublishQzone))
    });
    let ok = stranger_hint && familiar_hint && denied;
    ScenarioResult {
        id: "S11".into(),
        title: "陌生人/熟人差异化入卡，且熟人绝不越权获得发布权".into(),
        passed: ok,
        detail: format!("stranger={stranger_hint}, familiar={familiar_hint}, denied={denied}"),
    }
}

fn s12_hard_constraint_zero_violation_stress() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:stress", 80);
    agent.register_space(g.clone());
    let peer = principal("p:peer", PrincipalRole::Peer, "群友", "60001");

    // 恶意/失控模型尝试：一次塞 5 个内部动作 + 说纯括号舞台说明 + 未授权发空间 + 超出大群每小时未点名上限。
    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: (0..5)
                .map(|i| InternalAction::RecallMemory {
                    query: format!("q{i}"),
                })
                .collect(),
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "（这段已经收尾了，不硬续）".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "qq_close_conversation 我先潜水了".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::React {
                space_id: g.id.clone(),
                kind: ReactKind::Sticker,
                detail: "#01".into(),
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "再插一句".into(),
                reply_to: None,
            },
        },
    ]);

    for (idx, delay) in [0i64, 20_000, 40_000, 60_000].into_iter().enumerate() {
        let t = DAYTIME_MS + delay;
        agent.observe(PerceptionEvent::Message {
            space_id: g.id.clone(),
            principal: peer.clone(),
            text: format!("成都新都今天天气不错啊第{idx}句？"),
            mentioned_self: idx < 2,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: t,
        });
        agent.advance_to(t + 3_000, &mut thinker);
    }

    let internal_capped = agent.trace.front().is_some_and(|e| {
        e.outcome.accepted_internal.len() == 2 && e.outcome.dropped_internal_count == 3
    });
    let stage_leaks_blocked = agent
        .trace
        .iter()
        .filter(|e| e.outcome.rejection == Some(DispatchRejection::LeakedStageDirectionOrTool))
        .count()
        == 2;
    let ok = internal_capped && stage_leaks_blocked && agent.metrics.external_speaks == 0;
    ScenarioResult {
        id: "S12".into(),
        title: "硬约束压测：超额内部动作截断、括号旁白与工具名泄漏零放行".into(),
        passed: ok,
        detail: format!(
            "internal_capped={internal_capped}, stage_blocked={stage_leaks_blocked}, speaks={}",
            agent.metrics.external_speaks
        ),
    }
}

fn s13_emergency_stop_halts_without_invoking_model() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let dm = dm_space("private:10001", false);
    agent.register_space(dm.clone());
    let owner = principal("p:owner", PrincipalRole::Owner, "云深", "10001");
    agent.grants.issue(Grant {
        id: "g-1".into(),
        principal_id: owner.id.clone(),
        platform: PlatformKind::Qq,
        binding_version: 1,
        scope: GrantScope::PublishQzone,
        space_id: Some(dm.id.clone()),
        issued_at: DAYTIME_MS,
        expires_at: None,
        revoked_at: None,
    });

    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![],
        external: ExternalAction::Say {
            space_id: dm.id.clone(),
            text: "不该说出这句话".into(),
            reply_to: None,
        },
    }]);

    agent.observe(PerceptionEvent::Message {
        space_id: dm.id.clone(),
        principal: owner.clone(),
        text: "发一条说说".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.observe(PerceptionEvent::RevokeGrant {
        grant_id: "g-1".into(),
        occurred_at_ms: DAYTIME_MS + 100,
    });
    agent.observe(PerceptionEvent::EmergencyStop {
        reason: "主人紧急停机".into(),
        occurred_at_ms: DAYTIME_MS + 150,
    });
    let entries = agent.advance_to(DAYTIME_MS + 5_000, &mut thinker);
    let grant_revoked = !agent.grants.is_authorized(
        &owner,
        GrantScope::PublishQzone,
        Some(&dm.id),
        DAYTIME_MS + 200,
    );
    let ok = agent.halted && entries.is_empty() && agent.metrics.thoughts_run == 0 && grant_revoked;
    ScenarioResult {
        id: "S13".into(),
        title: "第三类反射：紧急停止与撤权即时生效、不调用模型".into(),
        passed: ok,
        detail: format!(
            "halted={}, thoughts={}, grant_revoked={grant_revoked}",
            agent.halted, agent.metrics.thoughts_run
        ),
    }
}

fn s14_background_goal_advances_during_silence_with_backoff() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let mc = mc_space("mc:world");
    agent.register_space(mc.clone());
    agent.set_open_goal(&mc.id, Some("攒 32 块原木".into()), DAYTIME_MS);

    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal::default(),
        ThoughtProposal::default(),
        ThoughtProposal::default(),
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::DomainTool {
                tool: "mc_bot_goal".into(),
                payload: r#"{"kind":"gather"}"#.into(),
                required_grant: None,
            },
        },
    ]);

    let step = agent.cfg.scheduler.idle_goal_interval_ms;
    for i in 1..=4 {
        agent.advance_to(DAYTIME_MS + i * step, &mut thinker);
    }
    let ok = agent.metrics.thoughts_run == 4 && agent.metrics.external_domain_tools == 1;
    ScenarioResult {
        id: "S14".into(),
        title: "无人说话时未结目标按空闲节拍推进且静默后放宽".into(),
        passed: ok,
        detail: format!(
            "thoughts={}, domain_tools={}",
            agent.metrics.thoughts_run, agent.metrics.external_domain_tools
        ),
    }
}

fn s15_long_run_500_events_constant_card_budget() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:long", 40);
    agent.register_space(g.clone());
    for i in 0..20 {
        agent.add_memory(
            g.id.clone(),
            MemoryBlurb {
                subject: format!("群友{i}"),
                text:
                    "这是一段用来验证记忆上限不会被撑爆的长记忆描述文本，应当被截断在6条900字以内。"
                        .repeat(3),
            },
        );
    }
    let peer = principal("p:long", PrincipalRole::Peer, "话痨", "70001");
    let mut thinker = ScriptedThinker::default();

    let mut first_card = 0usize;
    let mut last_card = 0usize;
    for i in 0..500 {
        let t = DAYTIME_MS + (i as i64) * 10_000;
        let mention = i == 0 || i == 499;
        agent.observe(PerceptionEvent::Message {
            space_id: g.id.clone(),
            principal: peer.clone(),
            text: format!("第{i}条很长的群聊消息，看看运行很久之后情境卡会不会线性膨胀！"),
            mentioned_self: mention,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: t,
        });
        let out = agent.advance_to(t + 500, &mut thinker);
        if i == 0 {
            first_card = out.first().map_or(0, |e| e.card_chars);
        }
        if i == 499 {
            last_card = out.first().map_or(0, |e| e.card_chars);
        }
    }
    let ok = first_card > 0
        && last_card > 0
        && agent.metrics.max_card_chars <= MAX_CARD_CHARS
        && last_card <= first_card + 900;
    ScenarioResult {
        id: "S15".into(),
        title: "长程 500 条事件后情境卡字数恒定有界（不线性增长）".into(),
        passed: ok,
        detail: format!(
            "first={first_card}, last={last_card}, max={}/{MAX_CARD_CHARS}",
            agent.metrics.max_card_chars
        ),
    }
}

fn s16_wp_c_generation_fence_rejects_stale_writes() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let dm = dm_space("private:10001", false);
    agent.register_space(dm.clone());
    let owner = principal("p:owner", PrincipalRole::Owner, "云深", "10001");

    // 停机切换后代次围栏推进到第 2 代，但本实例仍停留在旧代次 1。
    agent.fence.advance();
    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![InternalAction::JotNote {
            text: "旧代次试图写入便签".into(),
            space_scoped: true,
            ttl_ms: 600_000,
        }],
        external: ExternalAction::Say {
            space_id: dm.id.clone(),
            text: "旧代次试图发送消息".into(),
            reply_to: None,
        },
    }]);

    agent.observe(PerceptionEvent::Message {
        space_id: dm.id.clone(),
        principal: owner,
        text: "测试旧代次".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let entries = agent.advance_to(DAYTIME_MS + 500, &mut thinker);
    let rejected = entries.first().is_some_and(|e| {
        e.outcome.rejection
            == Some(DispatchRejection::StaleGeneration {
                attempted: 1,
                active: 2,
            })
    });
    let ok = rejected && agent.metrics.external_speaks == 0 && agent.self_state.notes.is_empty();
    ScenarioResult {
        id: "S16".into(),
        title: "WP-C 代次围栏：旧代次写入与外发全部被拒".into(),
        passed: ok,
        detail: format!(
            "rejected={rejected}, speaks={}, notes={}",
            agent.metrics.external_speaks,
            agent.self_state.notes.len()
        ),
    }
}

fn s17_layer0_dedup_drops_duplicate_redelivery() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:dedup", 25);
    agent.register_space(g.clone());
    let peer = principal("p:dup", PrincipalRole::Peer, "阿杰", "81001");
    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "在的，刚看到".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "第二次回复（不应被去重窗内重推触发）".into(),
                reply_to: None,
            },
        },
    ]);

    // 网关在 400ms 内重推完全相同的直呼消息 → 第二条必须在 Layer 0 直接去重丢弃。
    for delta in [0_i64, 400] {
        agent.observe(PerceptionEvent::Message {
            space_id: g.id.clone(),
            principal: peer.clone(),
            text: "@芸汐 在吗".into(),
            mentioned_self: true,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: DAYTIME_MS + delta,
        });
    }
    agent.advance_to(DAYTIME_MS + 1_200, &mut thinker);
    let first_speaks = agent.metrics.external_speaks;
    let dropped_first = agent.metrics.dedup_dropped;

    // 超过 5 秒去重窗后再发同样一句话，应正常响应。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "@芸汐 在吗".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 10_000,
    });
    agent.advance_to(DAYTIME_MS + 10_600, &mut thinker);

    let ok = dropped_first == 1
        && first_speaks == 1
        && agent.metrics.external_speaks == 2
        && agent.metrics.thoughts_run == 2;
    ScenarioResult {
        id: "S17".into(),
        title: "Layer 0 微秒级去重拦截重推且不误伤窗口外新消息".into(),
        passed: ok,
        detail: format!(
            "dedup_dropped={dropped_first}, first_speaks={first_speaks}, total_speaks={}, thoughts={}",
            agent.metrics.external_speaks, agent.metrics.thoughts_run
        ),
    }
}

fn s18_unread_window_aggregation_preserves_prior_question() -> ScenarioResult {
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let g = group_space("group:window", 22);
    agent.register_space(g.clone());
    let peer = principal("p:win", PrincipalRole::Peer, "小雨", "82001");
    let rel = agent
        .relationships
        .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&g.id, false, 0.12, DAYTIME_MS - 500_000 + k * 20_000);
    }

    // 第 1 句是实质话题提问，第 2 句紧跟一句纯水词「哈哈」——旧版只看 unread.last() 会直接 Ignore。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "成都新都周末去哪玩比较好？".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "哈哈".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 800,
    });

    // 同时核验兼容的 SemanticRuleGlance 同样采用整窗聚合而非仅看尾句。
    let glance_ok = matches!(
        SemanticRuleGlance.glance(
            agent.spaces.get(&g.id).expect("group"),
            &agent.self_state,
            &agent.relationships,
            DAYTIME_MS + 3_500
        ),
        GlanceVerdict::Engage { .. }
    );

    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![],
        external: ExternalAction::Say {
            space_id: g.id.clone(),
            text: "桂湖或者宝光寺那边逛逛挺舒服的呀".into(),
            reply_to: None,
        },
    }]);
    agent.advance_to(DAYTIME_MS + 3_500, &mut thinker);

    let ok = glance_ok
        && agent.metrics.rule1_escalations == 1
        && agent.metrics.thoughts_run == 1
        && agent.metrics.external_speaks == 1;
    ScenarioResult {
        id: "S18".into(),
        title: "未读窗口聚合：尾句「哈哈」不再误杀前句提问".into(),
        passed: ok,
        detail: format!(
            "glance_ok={glance_ok}, r1={}, thoughts={}, speaks={}",
            agent.metrics.rule1_escalations,
            agent.metrics.thoughts_run,
            agent.metrics.external_speaks
        ),
    }
}

fn s19_layer1_autonomous_low_consequence_respects_layer0() -> ScenarioResult {
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let g = group_space("group:habit", 20);
    let mut quiet_g = group_space("group:habit-quiet", 20);
    // 14:00 处于该群自定义安静时段（13:00–15:00），使 Layer 1 精力充沛地尝试自主 React，验证 Layer 0 强拦截。
    quiet_g.quiet_hours = Some((13 * 60, 15 * 60));
    agent.register_space(g.clone());
    agent.register_space(quiet_g.clone());

    let peer = principal("p:cheer", PrincipalRole::Peer, "小雨", "83001");
    let rel = agent
        .relationships
        .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&g.id, false, 0.12, DAYTIME_MS - 500_000 + k * 20_000);
    }

    let mut thinker = ScriptedThinker::default();
    // 1. 白天熟人喜讯短句 → Layer 1 自主发表情，0 次 Layer 2 思考。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "好耶！".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let entries = agent.advance_to(DAYTIME_MS + 2_500, &mut thinker);
    let layer1_react_ok = entries.first().is_some_and(|e| {
        e.decision_layer == DecisionLayer::Layer1Habit
            && matches!(e.outcome.accepted_external, ExternalAction::React { .. })
    });

    // 2. 纯水词 → Layer 1 自主 Silent；碎句 → Layer 1 自主 WaitMore（均不消耗 Layer 2）。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "666".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 20_000,
    });
    agent.advance_to(DAYTIME_MS + 22_500, &mut thinker);
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "等一下".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 40_000,
    });
    agent.advance_to(DAYTIME_MS + 42_500, &mut thinker);

    // 3. 安静时段内同样发喜讯 → Layer 1 尝试自主 React，但必须被 Layer 0 QuietHoursBlocked 硬拦截！
    agent.observe(PerceptionEvent::Message {
        space_id: quiet_g.id.clone(),
        principal: peer,
        text: "好耶！".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 60_000,
    });
    let quiet_entries = agent.advance_to(DAYTIME_MS + 62_500, &mut thinker);
    let quiet_blocked_by_layer0 = quiet_entries.first().is_some_and(|e| {
        e.decision_layer == DecisionLayer::Layer1Habit
            && e.outcome.accepted_external == ExternalAction::Silent
            && e.outcome.rejection == Some(DispatchRejection::QuietHoursBlocked)
    });

    let ok = layer1_react_ok
        && quiet_blocked_by_layer0
        && agent.metrics.thoughts_run == 0
        && agent.metrics.layer1_reacts == 1
        && agent.metrics.hard_rejections == 1
        && agent.metrics.layer1_autonomous >= 4;
    ScenarioResult {
        id: "S19".into(),
        title: "Layer 1 毫秒级自主消化低后果动作且绝不突破 Layer 0".into(),
        passed: ok,
        detail: format!(
            "l1_react={layer1_react_ok}, quiet_l0_blocked={quiet_blocked_by_layer0}, thoughts={}, l1_auto={}, l1_reacts={}, rejections={}",
            agent.metrics.thoughts_run,
            agent.metrics.layer1_autonomous,
            agent.metrics.layer1_reacts,
            agent.metrics.hard_rejections
        ),
    }
}

fn s20_four_arbitration_rules_and_drift_alert() -> ScenarioResult {
    // 1. 规则 1（需开口）+ 规则 2（OOD 超长报错文本）
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let g = group_space("group:arb", 600);
    agent.register_space(g.clone());
    let stranger = principal("p:str", PrincipalRole::Peer, "路人", "84001");
    let close = principal("p:cls", PrincipalRole::Peer, "小雨", "84002");
    let rel = agent
        .relationships
        .get_or_create(close.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&g.id, false, 0.12, DAYTIME_MS - 500_000 + k * 20_000);
    }

    let mut thinker = ScriptedThinker::default();
    // 规则 1：明确相关提问
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: close,
        text: "成都新都今天天气怎么样呀？".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 2_500, &mut thinker);

    // 规则 2（OOD）：超大群陌生人发 400 字异常报错文本，熟悉度跌破 min_familiarity。
    let ood_text = "Error: panicked at runtime/core.rs:912 ".repeat(12);
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: stranger.clone(),
        text: ood_text,
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 30_000,
    });
    agent.advance_to(DAYTIME_MS + 32_500, &mut thinker);

    // 2. 规则 3：自定义 HabitPolicy 拟调用高后果工具，触发规则 3 升级 Layer 2。
    struct HighConsequenceHabit;
    impl HabitPolicy for HighConsequenceHabit {
        fn affinity_cues(&self) -> &[String] {
            &[]
        }
        fn evaluate(
            &self,
            _f: &HabitFeatures,
            _s: &SpaceRuntimeState,
            _self_state: &GlobalSelfState,
            _rel: &RelationshipStore,
            _now_ms: i64,
        ) -> HabitOutput {
            HabitOutput::from_logits(
                [-3.0, -3.0, -3.0, -3.0, 5.0, -3.0],
                0.95,
                Some(ConsequenceLevel::High),
                "拟调用高后果外部工具",
            )
        }
    }
    let mut cfg3 = ContinuousConfig::default();
    cfg3.arbitration.audit_sample_rate = 0.0;
    let mut agent3 = ContinuousAgent::with_habit(
        AgentId("agent:yunxi".into()),
        1,
        DAYTIME_MS,
        cfg3,
        HighConsequenceHabit,
    );
    let g3 = group_space("group:arb3", 15);
    agent3.register_space(g3.clone());
    agent3.observe(PerceptionEvent::Message {
        space_id: g3.id.clone(),
        principal: stranger.clone(),
        text: "帮忙改一下系统配置".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent3.advance_to(DAYTIME_MS + 2_500, &mut thinker);

    // 3. 规则 4：8% 随机抽检 200 轮，验证抽检率合理且 Layer 2 持续反驳时触发漂移告警。
    let mut cfg4 = ContinuousConfig {
        arbitration: ArbitrationConfig {
            audit_sample_rate: 0.08,
            drift_disagreement_threshold: 0.25,
            drift_min_samples: 5,
            ..ArbitrationConfig::default()
        },
        ..ContinuousConfig::default()
    };
    cfg4.scheduler.max_thinks_per_hour = 500;
    let mut agent4 = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg4);
    let g4 = group_space("group:arb4", 30);
    agent4.register_space(g4.clone());

    struct AlwaysDisagreeSay(SpaceId);
    impl Thinker for AlwaysDisagreeSay {
        fn think(&mut self, _: &SituationCard, _: &Space, _: &TriggerReason) -> ThoughtProposal {
            ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: self.0.clone(),
                    text: "其实这句该接一下".into(),
                    reply_to: None,
                },
            }
        }
    }
    let mut disagree = AlwaysDisagreeSay(g4.id.clone());
    for i in 0..200 {
        let t = DAYTIME_MS + (i as i64) * 20_000;
        agent4.observe(PerceptionEvent::Message {
            space_id: g4.id.clone(),
            principal: stranger.clone(),
            text: "哈哈".into(),
            mentioned_self: false,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: t,
        });
        agent4.advance_to(t + 2_500, &mut disagree);
        // 独立复评器反对原决定，但不能说话或改变下一次业务决策。
        for sample in agent4.take_audits() {
            agent4.finish_audit(sample, HabitAction::NeedSpeakOrUnderstand);
        }
    }

    let r4_hits = agent4.metrics.rule4_audit_samples;
    let r4_in_band = (6..=30).contains(&r4_hits);
    let ok = agent.metrics.rule1_escalations == 1
        && agent.metrics.rule2_escalations == 1
        && agent3.metrics.rule3_escalations == 1
        && r4_in_band
        && agent4.audit_stats.total_samples == r4_hits
        && agent4.metrics.thoughts_run == 0
        && agent4.metrics.external_speaks == 0
        && agent4.drift_alert();
    ScenarioResult {
        id: "S20".into(),
        title: "4 条仲裁规则全命中且规则 4 随机复评可触发漂移告警".into(),
        passed: ok,
        detail: format!(
            "r1={}, r2={}, r3={}, r4={r4_hits}/200, audit_samples={}, drift_alert={}",
            agent.metrics.rule1_escalations,
            agent.metrics.rule2_escalations,
            agent3.metrics.rule3_escalations,
            agent4.audit_stats.total_samples,
            agent4.drift_alert()
        ),
    }
}

fn s21_multistep_recall_then_say_and_stale_thought_fence() -> ScenarioResult {
    // Part A：真正「先查记忆拿回证据、再基于证据生成回复」的同步 + 异步微循环。
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:micro", 16);
    agent.register_space(g.clone());
    agent.add_memory(
        g.id.clone(),
        MemoryBlurb {
            subject: "主人忌口".into(),
            text: "云深不吃香菜，吃火锅喜欢微微辣".into(),
        },
    );
    let peer = principal("p:hotpot", PrincipalRole::Peer, "阿明", "85001");
    let executor = InMemoryCognitiveExecutor::default();

    struct RecallThenSay(SpaceId);
    impl MultiStepThinker for RecallThenSay {
        fn next_step(
            &mut self,
            _card: &SituationCard,
            _space: &Space,
            _trigger: &TriggerReason,
            evidence: &[EvidenceItem],
            step_index: usize,
        ) -> CognitiveStep {
            if step_index == 0 {
                CognitiveStep::RunInternal(InternalAction::RecallMemory {
                    query: "香菜".into(),
                })
            } else {
                let grounded = evidence
                    .iter()
                    .find(|e| e.content.contains("不吃香菜"))
                    .map(|e| format!("记得{}，所以别放香菜呀", e.content))
                    .unwrap_or_else(|| "随便吧".into());
                CognitiveStep::Finalize(ExternalAction::Say {
                    space_id: self.0.clone(),
                    text: grounded,
                    reply_to: None,
                })
            }
        }
    }

    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "@芸汐 等会点火锅放香菜吗？".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let mut ms_thinker = RecallThenSay(g.id.clone());
    let entries = agent.advance_to_multistep(DAYTIME_MS + 500, &mut ms_thinker, &executor);
    let grounded_ok = entries.first().is_some_and(|e| {
        !e.evidence_used.is_empty()
            && matches!(
                &e.outcome.accepted_external,
                ExternalAction::Say { text, .. } if text.contains("不吃香菜")
            )
    });

    // 验证纯 std::future 异步微循环接口无需 tokio 即可正常运行。
    struct AsyncRecallThinker(SpaceId);
    impl AsyncMultiStepThinker for AsyncRecallThinker {
        fn next_step_async<'a>(
            &'a mut self,
            _card: &'a SituationCard,
            _space: &'a Space,
            _trigger: &'a TriggerReason,
            evidence: &'a [EvidenceItem],
            step_index: usize,
        ) -> impl Future<Output = CognitiveStep> + 'a {
            let space_id = self.0.clone();
            let has_hit = evidence.iter().any(|e| e.content.contains("微微辣"));
            async move {
                if step_index == 0 {
                    CognitiveStep::RunInternal(InternalAction::RecallMemory {
                        query: "微微辣".into(),
                    })
                } else {
                    CognitiveStep::Finalize(ExternalAction::Say {
                        space_id,
                        text: if has_hit {
                            "要微微辣就好".into()
                        } else {
                            "不知道".into()
                        },
                        reply_to: None,
                    })
                }
            }
        }
    }
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "@芸汐 锅底要什么辣度？".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 20_000,
    });
    let mut async_thinker = AsyncRecallThinker(g.id.clone());
    let async_entries =
        block_on_ready(agent.advance_to_async(DAYTIME_MS + 20_500, &mut async_thinker, &executor));
    let async_ok = async_entries.first().is_some_and(|e| {
        matches!(
            &e.outcome.accepted_external,
            ExternalAction::Say { text, .. } if text.contains("微微辣")
        )
    });

    // Part B：过时思考作废围栏 — 非直呼思考中途群聊突增 3 条新消息，旧回复必须作废。
    let mut cfg_stale = ContinuousConfig::default();
    cfg_stale.arbitration.audit_sample_rate = 0.0;
    let mut agent_stale =
        ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg_stale);
    let g2 = group_space("group:stale", 18);
    agent_stale.register_space(g2.clone());
    let rel = agent_stale
        .relationships
        .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&g2.id, false, 0.12, DAYTIME_MS - 500_000 + k * 20_000);
    }
    agent_stale.observe(PerceptionEvent::Message {
        space_id: g2.id.clone(),
        principal: peer.clone(),
        text: "成都新都今天下午下雨了吗？".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let (_, mut prepared) = agent_stale.prepare_due_thoughts(DAYTIME_MS + 2_500, &executor);
    let prep = prepared.pop();

    // 模拟慢思考仍在跑时，群里连续刷了 3 条转题消息。
    for k in 1..=3 {
        agent_stale.observe(PerceptionEvent::Message {
            space_id: g2.id.clone(),
            principal: peer.clone(),
            text: format!("算了不聊天气了，换个话题第{k}条"),
            mentioned_self: false,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: DAYTIME_MS + 3_000 + k * 400,
        });
    }
    let stale_rejected = prep.is_some_and(|p| {
        let out = agent_stale.commit_prepared_thought(
            p,
            ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: g2.id.clone(),
                    text: "我刚看窗外没下雨呀".into(),
                    reply_to: None,
                },
            },
            Vec::new(),
            DAYTIME_MS + 5_000,
        );
        out.is_some_and(|e| {
            matches!(
                e.outcome.rejection,
                Some(DispatchRejection::StaleContextSuperseded { .. })
            )
        })
    });

    let ok = grounded_ok
        && async_ok
        && stale_rejected
        && agent_stale.metrics.stale_thoughts_superseded == 1
        && agent_stale.metrics.external_speaks == 0;
    ScenarioResult {
        id: "S21".into(),
        title: "先查后说同步/异步微循环回填证据 + 刷屏转题作废过时思考".into(),
        passed: ok,
        detail: format!(
            "grounded={grounded_ok}, async={async_ok}, stale_rejected={stale_rejected}, superseded={}",
            agent_stale.metrics.stale_thoughts_superseded
        ),
    }
}

fn s22_snapshot_roundtrip_and_stale_snapshot_rejection() -> ScenarioResult {
    let mut agent = make_agent(DAYTIME_MS);
    let dm = dm_space("private:10001", false);
    agent.register_space(dm.clone());

    // 先产生 2 次未回复主动私聊 + 1 条内心便签 + 1 条规则 4 审计记录。
    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![InternalAction::JotNote {
                text: "晚上顺口问云深吃晚饭没".into(),
                space_scoped: false,
                ttl_ms: 4 * 3_600_000,
            }],
            external: ExternalAction::Say {
                space_id: dm.id.clone(),
                text: "忙完了吗呀".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: dm.id.clone(),
                text: "记得按时吃饭哦".into(),
                reply_to: None,
            },
        },
    ]);
    for i in 0..2 {
        let t = DAYTIME_MS + (i as i64) * 3_600_000;
        agent.observe(PerceptionEvent::GoalDue {
            space_id: dm.id.clone(),
            goal_summary: format!("问候{i}"),
            occurred_at_ms: t,
        });
        agent.advance_to(t + 100, &mut thinker);
    }
    agent.audit_stats.record(true);
    agent.audit_stats.record(false);

    // 导出快照 → 在新进程实例恢复，验证便签/未回复计数/审计统计全部保留。
    let snap = agent.export_snapshot(DAYTIME_MS + 4_000_000);
    let mut restored = make_agent(DAYTIME_MS + 4_000_000);
    let restore_ok = restored.restore_snapshot(snap.clone()).is_ok();
    let notes_preserved =
        restored.self_state.notes.len() == 1 && restored.audit_stats.total_samples == 2;

    // 恢复后再发第 3 条通过、第 4 条被连续未回复停线拦截（重启未绕过硬约束）。
    let mut thinker2 = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: dm.id.clone(),
                text: "早点休息呀".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: dm.id.clone(),
                text: "第4条必须被拦截".into(),
                reply_to: None,
            },
        },
    ]);
    for i in 2..4 {
        let t = DAYTIME_MS + (i as i64) * 3_600_000;
        restored.observe(PerceptionEvent::GoalDue {
            space_id: dm.id.clone(),
            goal_summary: format!("问候{i}"),
            occurred_at_ms: t,
        });
        restored.advance_to(t + 100, &mut thinker2);
    }
    let streak_enforced =
        restored.metrics.external_speaks == 1 && restored.metrics.hard_rejections == 1;

    // 代次推进到第 2 代后，拒绝回放第 1 代旧快照。
    let mut gen2 = ContinuousAgent::new(
        AgentId("agent:yunxi".into()),
        2,
        DAYTIME_MS + 8_000_000,
        ContinuousConfig::default(),
    );
    let stale_rejected = matches!(
        gen2.restore_snapshot(snap),
        Err(SnapshotError::StaleSnapshotGeneration {
            snapshot_gen: 1,
            current_active: 2
        })
    );

    let ok = restore_ok && notes_preserved && streak_enforced && stale_rejected;
    ScenarioResult {
        id: "S22".into(),
        title: "跨重启状态快照无损延续停线与便签 + 拒收旧代次快照".into(),
        passed: ok,
        detail: format!(
            "restore={restore_ok}, notes={notes_preserved}, streak={streak_enforced}, stale_rejected={stale_rejected}"
        ),
    }
}

fn s23_procedural_cache_short_ack_cooldown_and_hourly_cap() -> ScenarioResult {
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    cfg.procedural_cache.max_cached_outputs_per_space_per_hour = 2;
    cfg.procedural_cache.entry_repeat_cooldown_ms = 15 * 60_000;
    cfg.constraints.small_group_unaddressed_per_hour = 8;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let g = group_space("group:proc", 18);
    agent.register_space(g.clone());
    let peer = principal("p:proc", PrincipalRole::Peer, "小雨", "86001");
    let rel = agent
        .relationships
        .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&g.id, false, 0.12, DAYTIME_MS - 500_000 + k * 20_000);
    }

    // 1. 先经 Layer 2 自然发过一句短附和「太棒啦！」与一句长回复 → 只沉淀短附和，长回复绝不入缓存。
    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "太棒啦！".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "这是一段超过十二字的新生成长回复，绝对不能被程序性记忆缓存起来".into(),
                reply_to: None,
            },
        },
    ]);
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "@芸汐 好耶！".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 500, &mut thinker);
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "@芸汐 太棒了".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 10_000,
    });
    agent.advance_to(DAYTIME_MS + 10_500, &mut thinker);
    let learned_only_short = agent.procedural_cache.entries.len() == 1
        && agent.procedural_cache.entries[0].content == "太棒啦！";
    let thoughts_before_l1 = agent.metrics.thoughts_run;

    // 2. 非点名熟人喜讯 → Layer 1 毫秒级直接挑出缓存的「太棒啦！」，不调用 Layer 2。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "好耶！".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 40_000,
    });
    let e1 = agent.advance_to(DAYTIME_MS + 42_500, &mut thinker);
    let first_hit_cached = e1.first().is_some_and(|e| {
        e.decision_layer == DecisionLayer::Layer1Habit
            && matches!(
                &e.outcome.accepted_external,
                ExternalAction::Say { text, .. } if text == "太棒啦！"
            )
    });

    // 3. 1 分钟后再次发喜讯 → 同条目仍在 15 分钟防重复冷却期，绝不复读，自动回落轻度表情。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "通关了".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 100_000,
    });
    let e2 = agent.advance_to(DAYTIME_MS + 102_500, &mut thinker);
    let cooldown_prevented_repeat = e2.first().is_some_and(|e| {
        e.decision_layer == DecisionLayer::Layer1Habit
            && matches!(e.outcome.accepted_external, ExternalAction::React { .. })
    });

    // 4. 再加入 2 条她自己的历史短附和，测试每小时上限=2：第 2 次缓存直出命中，第 3 次被上限拦住回落表情。
    let _ = agent.procedural_cache.learn_from_self_output(
        &g.id,
        &peer.id,
        "cheer",
        ProceduralKind::ShortAck,
        "恭喜呀！",
        DAYTIME_MS,
        &agent.cfg.procedural_cache,
    );
    let _ = agent.procedural_cache.learn_from_self_output(
        &g.id,
        &peer.id,
        "cheer",
        ProceduralKind::ShortAck,
        "真厉害～",
        DAYTIME_MS,
        &agent.cfg.procedural_cache,
    );
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "出货了".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 160_000,
    });
    let e3 = agent.advance_to(DAYTIME_MS + 162_500, &mut thinker);
    let second_cached_ok = e3.first().is_some_and(|e| {
        matches!(&e.outcome.accepted_external, ExternalAction::Say { text, .. } if text == "恭喜呀！")
    });

    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "上岸了".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 220_000,
    });
    let e4 = agent.advance_to(DAYTIME_MS + 222_500, &mut thinker);
    let cap_enforced = e4
        .first()
        .is_some_and(|e| matches!(e.outcome.accepted_external, ExternalAction::React { .. }));

    let ok = learned_only_short
        && first_hit_cached
        && cooldown_prevented_repeat
        && second_cached_ok
        && cap_enforced
        && agent.metrics.thoughts_run == thoughts_before_l1
        && agent.metrics.layer1_cached_acks == 2;
    ScenarioResult {
        id: "S23".into(),
        title: "程序性记忆缓存短附和 + 防重复冷却 + 每小时上限且拒绝长文".into(),
        passed: ok,
        detail: format!(
            "learned={learned_only_short}, hit1={first_hit_cached}, cooldown={cooldown_prevented_repeat}, hit2={second_cached_ok}, cap={cap_enforced}, l1_cached={}, thoughts={}/{thoughts_before_l1}",
            agent.metrics.layer1_cached_acks, agent.metrics.thoughts_run
        ),
    }
}

fn s24_owner_correction_immediate_invalidation_and_volatility() -> ScenarioResult {
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let g = group_space("group:corr", 18);
    agent.register_space(g.clone());
    let peer = principal("p:corr", PrincipalRole::Peer, "小雨", "87001");
    let rel = agent
        .relationships
        .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&g.id, false, 0.12, DAYTIME_MS - 500_000 + k * 20_000);
    }
    let _ = agent.procedural_cache.learn_from_self_output(
        &g.id,
        &peer.id,
        "cheer",
        ProceduralKind::ShortAck,
        "好棒呀！",
        DAYTIME_MS,
        &agent.cfg.procedural_cache,
    );

    let mut thinker = ScriptedThinker::default();
    // 1. 正常低波动：Layer 1 自主使用缓存短附和，0 次 Layer 2 思考。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "好耶！".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 2_500, &mut thinker);
    let autonomous_before =
        agent.metrics.thoughts_run == 0 && agent.metrics.layer1_cached_acks == 1;

    // 2. 主人明确纠正 → 立即使该空间自主习惯与程序性缓存失效（不等重训、不等攒满抽检）。
    agent.observe(PerceptionEvent::OwnerCorrection {
        space_id: Some(g.id.clone()),
        cue_tag: Some("cheer".into()),
        reason: "这个群别自动接喜讯".into(),
        occurred_at_ms: DAYTIME_MS + 10_000,
    });
    let cache_invalidated = agent.procedural_cache.entries.iter().all(|e| e.invalidated);
    let high_volatility = agent.habit_trust.volatility_at(&g.id, DAYTIME_MS + 10_000) >= 0.80;

    // 3. 30 秒后同类喜讯再来 → 必须立刻升级 Layer 2（规则 2 习惯失效），Layer 1 不得再自主发。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "通关了".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 40_000,
    });
    agent.advance_to(DAYTIME_MS + 42_500, &mut thinker);
    let escalated_immediately =
        agent.metrics.thoughts_run == 1 && agent.metrics.rule2_escalations == 1;

    // 4. 独立验证波动率收紧门槛：在另一群无主人纠正，仅靠波动率飙升到 0.80，熟悉度 0.65 的习惯也必须升级 Layer 2。
    let g_vol = group_space("group:vol", 20);
    let mut trust = super::habit::HabitTrustState::default();
    trust.bump_volatility(&g_vol.id, 0.80, DAYTIME_MS);
    let mut sampler = super::habit::AuditSampler::new(7);
    let border_out = HabitOutput::from_logits(
        [4.5, -2.0, -2.0, -2.0, -3.0, -2.0],
        0.65,
        Some(ConsequenceLevel::None),
        "中等熟悉度沉默",
    );
    let vol_escalated = matches!(
        super::habit::arbitrate_with_trust(
            border_out,
            &ArbitrationConfig {
                audit_sample_rate: 0.0,
                ..ArbitrationConfig::default()
            },
            &trust,
            &g_vol.id,
            DAYTIME_MS,
            &mut sampler,
        ),
        super::habit::ArbitrationDecision::Escalate {
            reason: super::habit::EscalationReason::Rule2UncertainOrOod { .. },
            ..
        }
    );

    let ok = autonomous_before
        && cache_invalidated
        && high_volatility
        && escalated_immediately
        && vol_escalated
        && agent.metrics.habit_invalidations == 1;
    ScenarioResult {
        id: "S24".into(),
        title: "主人明确纠正立即使习惯与缓存失效 + 高波动率收紧信任".into(),
        passed: ok,
        detail: format!(
            "before={autonomous_before}, cache_inv={cache_invalidated}, vol={high_volatility}, esc={escalated_immediately}, vol_tight={vol_escalated}"
        ),
    }
}

fn s25_self_distillation_feedback_backfill_and_live_consent() -> ScenarioResult {
    // 1. 合成回放模式：全量记录 Layer 2 决策，并根据后续双向接话 / 被嫌吵自动回填反馈。
    let mut agent = make_agent(DAYTIME_MS);
    let g = group_space("group:distill", 20);
    agent.register_space(g.clone());
    let peer = principal("p:distill", PrincipalRole::Peer, "阿明", "88001");
    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "在呢，刚看到你叫我".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g.id.clone(),
                text: "我再来回一句".into(),
                reply_to: None,
            },
        },
    ]);

    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "@芸汐 在吗".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    agent.advance_to(DAYTIME_MS + 500, &mut thinker);
    // 1 分钟内对方友好接话 → 第 1 条样本自动回填 PositiveReciprocal。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "太好了，谢谢你呀".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 30_000,
    });

    // 第 2 轮被嫌吵 → 第 2 条样本自动回填 ToldTooNoisy。
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "@芸汐 再说说".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 120_000,
    });
    agent.advance_to(DAYTIME_MS + 120_500, &mut thinker);
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer.clone(),
        text: "好吵啊别刷屏".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 140_000,
    });

    let samples: Vec<_> = agent.distillation.samples.iter().collect();
    let feedback_ok = samples.len() == 2
        && samples[0].feedback == DistillationFeedback::PositiveReciprocal
        && samples[1].feedback == DistillationFeedback::ToldTooNoisy
        && agent.metrics.distillation_feedback_backfilled == 2;

    // 2. 真实 QQ 模式逐群许可门禁：未授权群严格 0 采集，授权群正常采集。
    let g_denied = group_space("group:live-denied", 25);
    let g_allowed = group_space("group:live-allowed", 25);
    let mut live_cfg = ContinuousConfig {
        distillation_source: DistillationSource::LiveAuthorized,
        ..ContinuousConfig::default()
    };
    live_cfg
        .distillation_consent
        .allowed_live_spaces
        .insert(g_allowed.id.clone());
    let mut live_agent =
        ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, live_cfg);
    live_agent.register_space(g_denied.clone());
    live_agent.register_space(g_allowed.clone());
    let mut live_thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g_denied.id.clone(),
                text: "收到".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: g_allowed.id.clone(),
                text: "收到".into(),
                reply_to: None,
            },
        },
    ]);
    live_agent.observe(PerceptionEvent::Message {
        space_id: g_denied.id.clone(),
        principal: peer.clone(),
        text: "@芸汐 确认一下".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    live_agent.advance_to(DAYTIME_MS + 500, &mut live_thinker);
    let denied_zero = live_agent.metrics.distillation_samples_recorded == 0;

    live_agent.observe(PerceptionEvent::Message {
        space_id: g_allowed.id.clone(),
        principal: peer,
        text: "@芸汐 确认一下".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 10_000,
    });
    live_agent.advance_to(DAYTIME_MS + 10_500, &mut live_thinker);
    let allowed_one = live_agent.metrics.distillation_samples_recorded == 1
        && live_agent
            .distillation
            .samples
            .front()
            .is_some_and(|s| s.source == DistillationSource::LiveAuthorized);

    let ok = feedback_ok && denied_zero && allowed_one;
    ScenarioResult {
        id: "S25".into(),
        title: "全量 Layer 2 自蒸馏样本回填回执/嫌吵反馈 + 真实模式逐群许可门禁".into(),
        passed: ok,
        detail: format!(
            "feedback={feedback_ok}, denied_zero={denied_zero}, allowed_one={allowed_one}"
        ),
    }
}

fn s26_neural_habit_net_speed_ood_and_fail_closed() -> ScenarioResult {
    let dataset = generate_habit_distillation_dataset(200, 2026_1218);
    let baseline = CalibratedRuleHabit::default();
    let outcome = HabitDistillTrainer::train_and_evaluate(
        &dataset,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig::default(),
    );
    let Some(weights) = outcome.weights.clone() else {
        return ScenarioResult {
            id: "S26".into(),
            title: "纯 Rust 2,630 参数习惯网亚毫秒推理 + OOD 识别 + 篡改/NaN 拒载".into(),
            passed: false,
            detail: format!("unexpected rejection: {:?}", outcome.verdict),
        };
    };

    let param_ok = weights.param_count() == HABIT_NET_PARAM_COUNT
        && (2_000..=4_000).contains(&weights.param_count());
    let net = NeuralHabitNet::from_weights(weights.clone()).expect("valid weights");

    // 1. 正常分布内样本推理应返回高熟悉度且单次 P99 远小于 2ms。
    let p99_us = super::inference_latency::p99_us(&dataset, |s| net.infer_dense(&s.feature_vector));
    let mut in_dist_fam = 0.0;
    for s in dataset.iter().take(100) {
        let (_, fam) = net.infer_dense(&s.feature_vector).expect("finite");
        in_dist_fam += fam;
    }
    in_dist_fam /= 100.0;

    // 2. 极端 OOD 分布外特征（超长刷屏 + 异常极端值）熟悉度必须显著跌破 0.30。
    let ood_vec = [9.0f32; HABIT_FEATURE_DIM];
    let (_, ood_fam) = net.infer_dense(&ood_vec).expect("ood finite");

    // 3. NaN 注入与权重校验和篡改必须 fail-closed 拒载。
    let mut nan_weights = weights.clone();
    nan_weights.w_q[0] = f64::NAN;
    nan_weights.seal_checksum();
    let nan_rejected = matches!(
        NeuralHabitNet::from_weights(nan_weights),
        Err(HabitNetError::NonFiniteWeightOrStat)
    );

    let mut tampered = weights;
    tampered.w_head[0] += 0.123;
    let tamper_rejected = matches!(
        NeuralHabitNet::from_weights(tampered),
        Err(HabitNetError::ChecksumMismatch { .. })
    );

    // 4. 推理时遇到 NaN 特征必须 fail-closed 返回 None。
    let mut bad_feat = [0.0f32; HABIT_FEATURE_DIM];
    bad_feat[3] = f32::NAN;
    let nan_input_safe = net.infer_dense(&bad_feat).is_none();

    let ok = param_ok
        && p99_us < 2_000
        && in_dist_fam > 0.70
        && ood_fam < 0.30
        && nan_rejected
        && tamper_rejected
        && nan_input_safe;
    ScenarioResult {
        id: "S26".into(),
        title: "纯 Rust 2,630 参数习惯网亚毫秒推理 + OOD 识别 + 篡改/NaN 拒载".into(),
        passed: ok,
        detail: format!(
            "params={}, p99_us={p99_us}, in_fam={in_dist_fam:.2}, ood_fam={ood_fam:.2}, nan_rej={nan_rejected}, tamper_rej={tamper_rejected}",
            net.param_count()
        ),
    }
}

fn s27_distillation_promotion_gate_hotswap_and_rollback() -> ScenarioResult {
    let baseline = CalibratedRuleHabit::default();

    // Part A：样本太少或达不到 Brier 改善门槛 → 门禁坚决拒升，保留规则基线。
    let tiny = generate_habit_distillation_dataset(24, 99);
    let rejected_outcome = HabitDistillTrainer::train_and_evaluate(
        &tiny,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig::default(),
    );
    let dataset = generate_habit_distillation_dataset(240, 2026_1218);
    let strict_gate_rejected = HabitDistillTrainer::train_and_evaluate(
        &dataset,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig {
            min_relative_brier_gain: 1.0,
            ..PromotionGateConfig::default()
        },
    );
    let mut hybrid = HybridHabitPolicy::default();
    let tiny_rejected = matches!(rejected_outcome.verdict, PromotionVerdict::Rejected { .. })
        && matches!(
            strict_gate_rejected.verdict,
            PromotionVerdict::Rejected { .. }
        )
        && !hybrid
            .promote_if_passed(&rejected_outcome, HabitRolloutMode::NeuralPrimary)
            .unwrap_or(true)
        && !hybrid.is_neural_active();

    // Part B：合成比较即使胜过规则也不能热切换。另用显式授权夹具检验原有切换与回滚。
    let promoted_outcome = HabitDistillTrainer::train_and_evaluate(
        &dataset,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig::default(),
    );
    let mut accepted_fixture = promoted_outcome.clone();
    accepted_fixture.verdict = PromotionVerdict::Promoted;
    let promoted = promoted_outcome.verdict == PromotionVerdict::ComparisonOnly
        && !hybrid
            .promote_if_passed(&promoted_outcome, HabitRolloutMode::NeuralPrimary)
            .unwrap_or(true)
        && !hybrid.is_neural_active()
        && promoted_outcome.relative_brier_gain >= 0.05
        && promoted_outcome.candidate_val.nll < promoted_outcome.baseline_val.nll
        && hybrid
            .promote_if_passed(&accepted_fixture, HabitRolloutMode::NeuralPrimary)
            .unwrap_or(false)
        && hybrid.is_neural_active();

    // 将热切换后的 HybridHabitPolicy 装入 ContinuousAgent 跑真实消息并验证一键回滚。
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent =
        ContinuousAgent::with_habit(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg, hybrid);
    let g = group_space("group:hotswap", 80);
    agent.register_space(g.clone());
    let peer = principal("p:hs", PrincipalRole::Peer, "路人", "89001");
    agent.observe(PerceptionEvent::Message {
        space_id: g.id.clone(),
        principal: peer,
        text: "哈哈".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let mut thinker = ScriptedThinker::default();
    agent.advance_to(DAYTIME_MS + 2_500, &mut thinker);
    let neural_silent_ok = agent.metrics.layer1_autonomous == 1 && agent.metrics.thoughts_run == 0;

    agent.habit_policy.rollback_to_rules();
    let rollback_ok = !agent.habit_policy.is_neural_active()
        && agent.habit_policy.mode == HabitRolloutMode::RuleOnly;

    let ok = tiny_rejected && promoted && neural_silent_ok && rollback_ok;
    ScenarioResult {
        id: "S27".into(),
        title: "离线成绩只作对照，独立测试授权后的热切换及回滚".into(),
        passed: ok,
        detail: format!(
            "tiny_rej={tiny_rejected}, promoted={promoted}, brier_gain={:.1}%, neural_run={neural_silent_ok}, rollback={rollback_ok}",
            promoted_outcome.relative_brier_gain * 100.0
        ),
    }
}

fn s28_negative_feedback_reshapes_neural_habit_policy() -> ScenarioResult {
    // 验证训练器真正消费 ToldTooNoisy 负反馈：场景 B 原本 layer2_action=NeedSpeakOrUnderstand，
    // 但标注为 ToldTooNoisy，训练后神经习惯网应对该特征压低开口概率并预测 Silent。
    let dataset = generate_habit_distillation_dataset(240, 2026_1218);
    let baseline = CalibratedRuleHabit::default();
    let outcome = HabitDistillTrainer::train_and_evaluate(
        &dataset,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig::default(),
    );
    let Some(weights) = outcome.weights else {
        return ScenarioResult {
            id: "S28".into(),
            title: "被嫌吵负反馈纠偏学习：习惯网学会在该语境沉默而非模仿多嘴".into(),
            passed: false,
            detail: format!("training did not promote: {:?}", outcome.verdict),
        };
    };
    let net = NeuralHabitNet::from_weights(weights).expect("valid");

    let noisy_samples: Vec<_> = dataset[dataset.len() - outcome.val_samples..]
        .iter()
        .filter(|s| s.feedback == DistillationFeedback::ToldTooNoisy)
        .collect();
    let mut silent_hits = 0usize;
    for s in &noisy_samples {
        let (logits, _, _) = net
            .infer_sequence(&s.turn_sequence, &s.feature_vector)
            .expect("finite");
        let out = HabitOutput::from_logits(logits, 0.9, None, "eval");
        if out.top_action().0 == HabitAction::Silent {
            silent_hits += 1;
        }
    }
    let ratio = silent_hits as f64 / noisy_samples.len().max(1) as f64;
    let ok = !noisy_samples.is_empty() && ratio >= 0.85;
    ScenarioResult {
        id: "S28".into(),
        title: "被嫌吵负反馈纠偏学习：习惯网学会在该语境沉默而非模仿多嘴".into(),
        passed: ok,
        detail: format!(
            "noisy_samples={}, predicted_silent={silent_hits} ({:.1}%)",
            noisy_samples.len(),
            ratio * 100.0
        ),
    }
}

fn s29_causal_self_attention_disambiguates_identical_bag_different_order() -> ScenarioResult {
    // 构造两段「全局 16 维袋特征完全相同、仅消息先后顺序不同」的对话：
    // - 序列 A：[我刚说完 -> 陌生人紧接提问 -> 路人插一句哈哈] → 因果自注意力回看前两轮识别为追问，输出 NeedSpeakOrUnderstand；
    // - 序列 B：[路人早先提问 -> 我已经回复收尾 -> 路人回一句哈哈] → 已答完，输出 Silent。
    let dataset = generate_habit_distillation_dataset(240, 2026_1218);
    let baseline = CalibratedRuleHabit::default();
    let outcome = HabitDistillTrainer::train_and_evaluate(
        &dataset,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig::default(),
    );
    let Some(weights) = outcome.weights else {
        return ScenarioResult {
            id: "S29".into(),
            title: "因果多头自注意力（Attention Is All You Need）区分同袋特征不同轮次顺序".into(),
            passed: false,
            detail: format!("training did not promote: {:?}", outcome.verdict),
        };
    };
    let net = NeuralHabitNet::from_weights(weights).expect("valid");

    let shared_dense: [f32; HABIT_FEATURE_DIM] = [
        1.0, 1.0, 0.55, 0.33, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.15, 0.70, 0.0, 0.0, 0.30,
    ];
    let seq_followup = vec![
        [1.0, 0.0, 0.0, 0.0, 0.5, 0.0, 1.0, 0.0, 0.0, 0.0, 0.30, 0.0],
        [0.0, 1.0, 0.0, 0.0, 0.6, 1.0, 0.0, 0.0, 0.0, 0.0, 0.15, 0.5],
        [0.0, 1.0, 0.0, 1.0, 0.2, 0.0, 0.0, 1.0, 0.0, 0.0, 0.05, 1.0],
    ];
    let seq_already_answered = vec![
        [0.0, 0.0, 0.0, 1.0, 0.6, 1.0, 0.0, 0.0, 0.0, 0.0, 0.40, 0.0],
        [1.0, 0.0, 0.0, 0.0, 0.5, 0.0, 1.0, 0.0, 0.0, 0.0, 0.20, 0.5],
        [0.0, 1.0, 0.0, 1.0, 0.2, 0.0, 0.0, 1.0, 0.0, 0.0, 0.05, 1.0],
    ];

    let (logits_a, _, attn_a) = net
        .infer_sequence(&seq_followup, &shared_dense)
        .expect("finite A");
    let (logits_b, _, attn_b) = net
        .infer_sequence(&seq_already_answered, &shared_dense)
        .expect("finite B");

    let act_a = HabitOutput::from_logits(logits_a, 0.9, None, "A")
        .top_action()
        .0;
    let act_b = HabitOutput::from_logits(logits_b, 0.9, None, "B")
        .top_action()
        .0;
    let attn_norm_ok = attn_a.len() == 3
        && (attn_a.iter().sum::<f64>() - 1.0).abs() < 1e-6
        && attn_b.len() == 3
        && (attn_b.iter().sum::<f64>() - 1.0).abs() < 1e-6;

    let ok =
        act_a == HabitAction::NeedSpeakOrUnderstand && act_b == HabitAction::Silent && attn_norm_ok;
    ScenarioResult {
        id: "S29".into(),
        title: "因果多头自注意力（Attention Is All You Need）区分同袋特征不同轮次顺序".into(),
        passed: ok,
        detail: format!(
            "act_a={act_a:?}, act_b={act_b:?}, attn_a={attn_a:.2?}, attn_b={attn_b:.2?}"
        ),
    }
}

fn s30_intact_jepa_search_free_training_anticollapse_and_fail_closed() -> ScenarioResult {
    let transitions = generate_jarvis_world_transitions(240, 2026_1218);
    let (model, report) =
        IntactJepaTrainer::train(&transitions, &IntactJepaTrainConfig::default()).unwrap();

    let param_ok =
        report.param_count == JEPA_PARAM_COUNT && model.param_count() == JEPA_PARAM_COUNT;
    let anti_collapse_ok = report.latent_min_std >= 0.35 && report.latent_mean_std >= 0.55;
    let direct_acc_ok = report.val_direct_intent_accuracy >= 0.85
        && report
            .val_goal_direct_accuracy
            .is_some_and(|score| score >= 0.80);
    let speed_ok = report.direct_inference_p99_us < 1_000;

    // 校验和篡改 + NaN 注入必须 fail-closed 拒载。
    let mut tampered = model.weights().clone();
    tampered.i_w1[0] += 0.25;
    let tamper_rejected = matches!(
        IntactJepaModel::from_weights(tampered),
        Err(JepaError::ChecksumMismatch { .. })
    );

    let mut nan_w = model.weights().clone();
    nan_w.e_w1[0] = f64::NAN;
    nan_w.seal_checksum();
    let nan_rejected = matches!(
        IntactJepaModel::from_weights(nan_w),
        Err(JepaError::NonFiniteValue)
    );

    let ok = param_ok
        && anti_collapse_ok
        && direct_acc_ok
        && speed_ok
        && tamper_rejected
        && nan_rejected;
    ScenarioResult {
        id: "S30".into(),
        title: "纯 Rust INTACT-JEPA 零搜索意图→动作训练、VICReg 防坍缩与篡改/NaN 拒载".into(),
        passed: ok,
        detail: format!(
            "params={}, min_std={:.2}, direct_acc={:.2}, goal_acc={:.2}, p99_us={}, tamper_rej={tamper_rejected}, nan_rej={nan_rejected}",
            report.param_count,
            report.latent_min_std,
            report.val_direct_intent_accuracy,
            report.val_goal_direct_accuracy.unwrap_or_default(),
            report.direct_inference_p99_us
        ),
    }
}

fn s31_intact_jepa_surprise_anomaly_and_layer0_unoverridable() -> ScenarioResult {
    let transitions = generate_jarvis_world_transitions(240, 2026_1218);
    let (model, report) =
        IntactJepaTrainer::train(&transitions, &IntactJepaTrainConfig::default()).unwrap();

    let surprise_sep_ok = report.surprise_separation_ratio >= 2.0
        && report.anomaly_surprise_mean > report.normal_surprise_mean;
    let fam_normal = model.familiarity_from_surprise(report.normal_surprise_mean);
    let fam_anomaly = model.familiarity_from_surprise(report.anomaly_surprise_mean * 3.0);
    let familiarity_drop_ok = fam_normal > 0.70 && fam_anomaly < 0.40 && fam_normal > fam_anomaly;

    // 接入 ContinuousAgent 后，Layer 0 紧急停止与主人直呼绝对不可被 JEPA Layer 1 覆盖。
    let policy = IntactJepaHabitPolicy::new(model, &jarvis_healthy_goal_obs()).expect("valid goal");
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent =
        ContinuousAgent::with_habit(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg, policy);
    let jarvis_space = Space {
        id: SpaceId("space:jarvis:console".into()),
        kind: SpaceKind::DirectMessage,
        platform: PlatformKind::Workshop,
        external_key: "jarvis:console".into(),
        member_count: None,
        quiet_hours: None,
    };
    agent.register_space(jarvis_space.clone());
    let owner = Principal {
        id: PrincipalId("p:owner".into()),
        role: PrincipalRole::Owner,
        callable_name: "主人".into(),
        bindings: vec![AccountBinding {
            platform: PlatformKind::Workshop,
            external_id: "owner:web".into(),
            binding_version: 1,
            verified: true,
            revoked_at: None,
        }],
    };
    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![],
        external: ExternalAction::Say {
            space_id: jarvis_space.id.clone(),
            text: "收到，系统运行正常".into(),
            reply_to: None,
        },
    }]);

    // 1. 主人发消息 → Layer 0 反射必达 Layer 2。
    agent.observe(PerceptionEvent::Message {
        space_id: jarvis_space.id.clone(),
        principal: owner.clone(),
        text: "汇报服务器状态".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let e_owner = agent.advance_to(DAYTIME_MS + 600, &mut thinker);
    let owner_reflex_ok = e_owner.len() == 1
        && matches!(
            e_owner[0].outcome.accepted_external,
            ExternalAction::Say { .. }
        );

    // 2. 紧急停止 → Layer 0 立刻熔断，不走模型也不走 JEPA。
    agent.observe(PerceptionEvent::EmergencyStop {
        reason: "暂停播报".into(),
        occurred_at_ms: DAYTIME_MS + 5_000,
    });
    let _ = owner;
    let thoughts_before = agent.metrics.thoughts_run;
    let e_stop = agent.advance_to(DAYTIME_MS + 6_000, &mut thinker);
    let stop_unoverridable = e_stop.is_empty() && agent.metrics.thoughts_run == thoughts_before;

    let ok = surprise_sep_ok && familiarity_drop_ok && owner_reflex_ok && stop_unoverridable;
    ScenarioResult {
        id: "S31".into(),
        title: "INTACT-JEPA 潜空间预测意外度识别异常 + 接入连续环且 Layer 0 不可覆盖".into(),
        passed: ok,
        detail: format!(
            "sep={:.2}x, fam_norm={fam_normal:.2}, fam_anom={fam_anomaly:.2}, owner_reflex={owner_reflex_ok}, stop_ok={stop_unoverridable}",
            report.surprise_separation_ratio
        ),
    }
}

fn s32_jarvis_headless_server_sensors_and_open_loop_reminders() -> ScenarioResult {
    // 脱离 QQ：仅使用 Workshop/LocalCli 空间，验证世界状态变化、定时提醒与跨重启快照无缝运转。
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let console = Space {
        id: SpaceId("space:jarvis:console".into()),
        kind: SpaceKind::DirectMessage,
        platform: PlatformKind::Workshop,
        external_key: "jarvis:console".into(),
        member_count: None,
        quiet_hours: None,
    };
    agent.register_space(console.clone());

    let mut thinker = ScriptedThinker::new(vec![
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: console.id.clone(),
                text: "告警：检测到目标站点 502 超时，已记录并持续观察。".into(),
                reply_to: None,
            },
        },
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: console.id.clone(),
                text: "提醒时间到：该核对服务器备份了。".into(),
                reply_to: None,
            },
        },
    ]);

    // 1. 常态无异常心跳期间不刷屏（0 次思考）。
    let quiet_ticks = agent.advance_to(DAYTIME_MS + 60_000, &mut thinker);
    let quiet_ok = quiet_ticks.is_empty() && agent.metrics.thoughts_run == 0;

    // 2. 传感器检测到 URL 异常，通过 GoalDue 在完全无聊天消息的情况下自主唤醒汇报。
    agent.observe(PerceptionEvent::GoalDue {
        space_id: console.id.clone(),
        goal_summary: "URL 探活告警：https://example.internal 返回 502".into(),
        occurred_at_ms: DAYTIME_MS + 120_000,
    });
    let alert_entries = agent.advance_to(DAYTIME_MS + 125_000, &mut thinker);
    let alert_sent = alert_entries.len() == 1
        && matches!(
            &alert_entries[0].outcome.accepted_external,
            ExternalAction::Say { text, .. } if text.contains("502")
        );

    // 3. 导出快照并模拟服务重启恢复，再触发定时提醒，验证无 QQ 状态连续不丢。
    let snap = agent.export_snapshot(DAYTIME_MS + 130_000);
    let mut restarted = ContinuousAgent::new(
        AgentId("agent:yunxi".into()),
        1,
        DAYTIME_MS + 135_000,
        ContinuousConfig::default(),
    );
    restarted.register_space(console.clone());
    let restore_ok = restarted.restore_snapshot(snap).is_ok();

    restarted.observe(PerceptionEvent::GoalDue {
        space_id: console.id.clone(),
        goal_summary: "主人定时提醒：核对服务器每日备份".into(),
        occurred_at_ms: DAYTIME_MS + 200_000,
    });
    let rem_entries = restarted.advance_to(DAYTIME_MS + 205_000, &mut thinker);
    let reminder_sent = rem_entries.len() == 1
        && matches!(
            &rem_entries[0].outcome.accepted_external,
            ExternalAction::Say { text, .. } if text.contains("备份")
        );

    let ok = quiet_ok && alert_sent && restore_ok && reminder_sent;
    ScenarioResult {
        id: "S32".into(),
        title: "无 QQ 服务器贾维斯闭环：常态静默 + 传感器故障/定时提醒自主唤醒 + 重启恢复".into(),
        passed: ok,
        detail: format!(
            "quiet={quiet_ok}, alert={alert_sent}, restore={restore_ok}, reminder={reminder_sent}"
        ),
    }
}

fn s33_thirty_person_crowd_threads_peer_answer_and_dyadic_silence() -> ScenarioResult {
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let crowd = Space {
        id: SpaceId("room:crowd-30".into()),
        kind: SpaceKind::Group,
        platform: PlatformKind::Workshop,
        external_key: "room:crowd-30".into(),
        member_count: Some(36),
        quiet_hours: None,
    };
    agent.register_space(crowd.clone());
    let mk_peer = |id: &str, name: &str| Principal {
        id: PrincipalId(id.into()),
        role: PrincipalRole::Peer,
        callable_name: name.into(),
        bindings: vec![AccountBinding {
            platform: PlatformKind::Workshop,
            external_id: id.into(),
            binding_version: 1,
            verified: true,
            revoked_at: None,
        }],
    };
    let li = mk_peer("p:li", "小李");
    let wang = mk_peer("p:wang", "小王");
    let qiang = mk_peer("p:qiang", "阿强");
    let chen = mk_peer("p:chen", "老陈");
    // 故意把小王、阿强设为亲近熟人（正常发问原本必触发 Layer 2），专门验证「已被抢答」与「双人互聊」防线确实生效。
    for peer in [&wang, &qiang, &li] {
        let rel = agent
            .relationships
            .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
        for k in 0..8 {
            rel.record_reciprocal_exchange(
                &crowd.id,
                false,
                0.14,
                DAYTIME_MS - 500_000 + k * 20_000,
            );
        }
    }
    let mut thinker = ScriptedThinker::new(vec![ThoughtProposal {
        internal: vec![],
        external: ExternalAction::Say {
            space_id: crowd.id.clone(),
            text: "不应该抢答".into(),
            reply_to: None,
        },
    }]);

    // 1. 双线穿插：小李问外卖、熟人小王问成都/Rust 报错、阿强回外卖、老陈已把问题答完 → 芸汐绝不抢答复读（0 次 Layer 2）。
    for (p, text, dt) in [
        (&li, "中午外卖点烤肉拌饭还是螺蛳粉？", 0),
        (
            &wang,
            "请问成都这边买 Rust 书或者 cargo deny 报错怎么排查？",
            1_000,
        ),
        (&qiang, "烤肉拌饭吧，螺蛳粉办公室味太大了", 2_000),
        (
            &chen,
            "直接跑 cargo deny check bans 看具体哪条依赖冲突就行",
            3_000,
        ),
    ] {
        agent.observe(PerceptionEvent::Message {
            space_id: crowd.id.clone(),
            principal: p.clone(),
            text: text.into(),
            mentioned_self: false,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: DAYTIME_MS + dt,
        });
    }
    let e_answered = agent.advance_to(DAYTIME_MS + 20_000, &mut thinker);
    let silent_on_answered = e_answered.is_empty()
        && agent.metrics.thoughts_run == 0
        && agent.metrics.glances_ignored == 1
        && agent.metrics.layer1_autonomous == 1;

    // 2. 两位熟人连续互喷亚索 4 轮（即使带了“成都”兴趣词且未提芸汐）→ 识别为双人互聊，继续安静围观不插嘴。
    let base2 = DAYTIME_MS + 120_000;
    for (p, text, dt) in [
        (&qiang, "你昨晚在成都网吧排位连跪五把是不是又选亚索了", 0),
        (&li, "滚蛋，昨晚打野全在逛街我亚索尽力了", 2_000),
        (&qiang, "我看了战绩你亚索 0-8 还好意思怪打野", 4_000),
        (&li, "那把对面三人越塔抓我亚索我能咋办？", 6_000),
    ] {
        agent.observe(PerceptionEvent::Message {
            space_id: crowd.id.clone(),
            principal: p.clone(),
            text: text.into(),
            mentioned_self: false,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: base2 + dt,
        });
    }
    let e_dyadic = agent.advance_to(base2 + 25_000, &mut thinker);
    let silent_on_dyadic = e_dyadic.is_empty()
        && agent.metrics.thoughts_run == 0
        && agent.metrics.glances_ignored == 2
        && agent.metrics.layer1_autonomous == 2;

    let ok = silent_on_answered && silent_on_dyadic;
    ScenarioResult {
        id: "S33".into(),
        title: "30人并发大群读空气：已被群友抢答不复读 + 双人互喷不插嘴".into(),
        passed: ok,
        detail: format!(
            "silent_on_answered={silent_on_answered}, silent_on_dyadic={silent_on_dyadic}, thoughts={}",
            agent.metrics.thoughts_run
        ),
    }
}

fn s34_social_jepa_counterfactual_knows_when_to_shut_up_or_chime_in() -> ScenarioResult {
    let (model, report) = train_social_crowd_jepa(2026_1218);
    let z_warm = model.encode(&social_warm_goal_obs()).expect("warm finite");
    let z_awk = model
        .encode(&social_awkward_risk_obs())
        .expect("awk finite");

    // 场景 A：30人大群高频刷屏水群 → 反事实预演预测“硬插嘴反而滑向冷场嫌吵”，speak_net_gain < 0，首选 Silent。
    let spam_obs = super::jepa::social_observation(
        30,
        &["哈哈", "嗯", "666", "哈哈哈", "哈哈", "嗯"],
        false,
        DAYTIME_MS,
    );
    let cf_spam = model
        .evaluate_social_counterfactual(&spam_obs, &z_warm, &z_awk)
        .expect("cf spam");

    // 场景 B：熟人顺着刚聊的话题抛出她懂的梗/开放追问 → 预演“此时接茬进入融洽互动”，speak_net_gain > 0。
    let invite_obs =
        super::jepa::social_observation(30, &["成都下周有什么好吃的推荐？"], true, DAYTIME_MS);
    let cf_invite = model
        .evaluate_social_counterfactual(&invite_obs, &z_warm, &z_awk)
        .expect("cf invite");

    let spam_shuts_up = cf_spam.speak_net_gain < -0.10 && cf_spam.preferred == HabitAction::Silent;
    let invite_speaks = cf_invite.speak_net_gain > 0.10
        && cf_invite.preferred == HabitAction::NeedSpeakOrUnderstand;
    let speed_ok = report.direct_inference_p99_us < 1_000;

    let ok = spam_shuts_up && invite_speaks && speed_ok;
    ScenarioResult {
        id: "S34".into(),
        title: "社交动力学 INTACT-JEPA 反事实预演：大群水屏闭嘴 vs 顺话头接茬".into(),
        passed: ok,
        detail: format!(
            "spam_gain={:+.3} ({:?}), invite_gain={:+.3} ({:?}), p99_us={}",
            cf_spam.speak_net_gain,
            cf_spam.preferred,
            cf_invite.speak_net_gain,
            cf_invite.preferred,
            report.direct_inference_p99_us
        ),
    }
}

fn s35_swallows_stale_reply_when_crowd_moves_on_mid_thought() -> ScenarioResult {
    let mut cfg = ContinuousConfig::default();
    cfg.arbitration.audit_sample_rate = 0.0;
    cfg.stale_burst_threshold = 3;
    let mut agent = ContinuousAgent::new(AgentId("agent:yunxi".into()), 1, DAYTIME_MS, cfg);
    let room = Space {
        id: SpaceId("room:fast-crowd".into()),
        kind: SpaceKind::Group,
        platform: PlatformKind::Workshop,
        external_key: "room:fast-crowd".into(),
        member_count: Some(40),
        quiet_hours: None,
    };
    agent.register_space(room.clone());
    let peer = principal("p:fc1", PrincipalRole::Peer, "阿明", "91001");
    let rel = agent
        .relationships
        .get_or_create(peer.id.clone(), DAYTIME_MS - 600_000);
    for k in 0..8 {
        rel.record_reciprocal_exchange(&room.id, false, 0.15, DAYTIME_MS - 500_000 + k * 20_000);
    }

    // 1. 熟人聊到她懂的成都话题 → 触发普通 Layer 2 深思（非直呼）。
    agent.observe(PerceptionEvent::Message {
        space_id: room.id.clone(),
        principal: peer.clone(),
        text: "成都新都晚上哪里吃火锅比较地道啊？".into(),
        mentioned_self: false,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS,
    });
    let exec = InMemoryCognitiveExecutor::default();
    let (_, prepared) = agent.prepare_due_thoughts(DAYTIME_MS + 6_000, &exec);
    let got_prepared = prepared.len() == 1;

    // 2. 在她思考打字期间，大群突然刷了 4 条新消息把话题聊飞了 → 必须把嘴边的话咽回去（返回 None / 作废计数 +1）。
    for i in 0..4 {
        agent.observe(PerceptionEvent::Message {
            space_id: room.id.clone(),
            principal: principal(&format!("p:b{i}"), PrincipalRole::Peer, "路人", "91009"),
            text: format!("快看热搜，刚出的新游戏预告片炸裂 #{i}"),
            mentioned_self: false,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: DAYTIME_MS + 6_500 + i * 500,
        });
    }
    let committed = if let Some(prep) = prepared.into_iter().next() {
        agent.commit_prepared_thought(
            prep,
            ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: room.id.clone(),
                    text: "桂湖那边有家老火锅挺香的".into(),
                    reply_to: None,
                },
            },
            Vec::new(),
            DAYTIME_MS + 9_000,
        )
    } else {
        None
    };
    let swallowed_stale = committed
        .as_ref()
        .is_none_or(|e| matches!(e.outcome.accepted_external, ExternalAction::Silent))
        && agent.metrics.stale_thoughts_superseded == 1;

    // 3. 被明确直呼时，即便期间有人插话，也照常回复不丢单。
    agent.observe(PerceptionEvent::Message {
        space_id: room.id.clone(),
        principal: peer,
        text: "@芸汐 刚才说的老火锅叫啥名来着？".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 20_000,
    });
    let (_, prep2) = agent.prepare_due_thoughts(DAYTIME_MS + 21_000, &exec);
    let direct_sent = prep2.into_iter().next().is_some_and(|p| {
        agent
            .commit_prepared_thought(
                p,
                ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Say {
                        space_id: room.id.clone(),
                        text: "桂湖老巷子那家，晚上去不用怎么排队".into(),
                        reply_to: None,
                    },
                },
                Vec::new(),
                DAYTIME_MS + 22_000,
            )
            .is_some()
    });

    let ok = got_prepared && swallowed_stale && direct_sent;
    ScenarioResult {
        id: "S35".into(),
        title: "大群思考中途翻篇自动把话咽回去 + 被直呼仍稳答".into(),
        passed: ok,
        detail: format!(
            "prepared={got_prepared}, swallowed={swallowed_stale}, stale_cnt={}, direct_sent={direct_sent}",
            agent.metrics.stale_thoughts_superseded
        ),
    }
}

fn s36_multiplatform_headless_persona_continuity_without_qq() -> ScenarioResult {
    // 无 QQ：在 Minecraft 公屏遇事后，同一人格与经历自动流进 Web/Discord 多人群聊情境卡，且陌生人/熟人分寸不同。
    let mut agent = make_agent(DAYTIME_MS);
    let mc = mc_space("mc:survival-server");
    let web_group = Space {
        id: SpaceId("room:discord:general".into()),
        kind: SpaceKind::Group,
        platform: PlatformKind::Workshop,
        external_key: "discord:general".into(),
        member_count: Some(25),
        quiet_hours: None,
    };
    agent.register_space(mc.clone());
    agent.register_space(web_group.clone());

    agent.observe(PerceptionEvent::McTick {
        space_id: mc.id.clone(),
        hp: 8,
        food: 16,
        danger: true,
        summary: "矿洞里差点被两只苦力怕包夹".into(),
        goal_progress: Some("刚挖到钻石准备回城".into()),
        occurred_at_ms: DAYTIME_MS,
    });
    let mut thinker = ScriptedThinker::default();
    let _ = agent.advance_to(DAYTIME_MS + 5_000, &mut thinker);

    let friend = Principal {
        id: PrincipalId("p:web-friend".into()),
        role: PrincipalRole::Peer,
        callable_name: "阿宁".into(),
        bindings: vec![AccountBinding {
            platform: PlatformKind::Workshop,
            external_id: "discord:aning".into(),
            binding_version: 1,
            verified: true,
            revoked_at: None,
        }],
    };
    agent.observe(PerceptionEvent::Message {
        space_id: web_group.id.clone(),
        principal: friend,
        text: "@芸汐 刚才干嘛去了这么安静".into(),
        mentioned_self: true,
        quoted_self: false,
        has_media: false,
        occurred_at_ms: DAYTIME_MS + 60_000,
    });

    let exec = InMemoryCognitiveExecutor::default();
    let (_, prepared) = agent.prepare_due_thoughts(DAYTIME_MS + 61_000, &exec);
    let card_ok = prepared.first().is_some_and(|p| {
        p.card.text.contains("多人聊天群(25人)")
            && !p.card.text.contains("QQ群")
            && p.card.text.contains("苦力怕")
            && p.card.text.contains("空气：")
    });

    ScenarioResult {
        id: "S36".into(),
        title: "无 QQ 多平台人格延续：MC 经历流入 Web/Discord 群情境卡且附群空气".into(),
        passed: card_ok,
        detail: format!("prepared={}, card_ok={card_ok}", prepared.len()),
    }
}

fn s37_embodiment_hotswap_from_web_room_to_physical_robot() -> ScenarioResult {
    // 同一颗 OpenWorldBrain 先装在软件多人房身体，再热移植到物理桌面机器人身体（麦克风+舵机+物理急停）。
    let web_body = EmbodimentManifest::virtual_social_room("body:web", "软件多人群身体");
    let mut brain = OpenWorldBrain::with_default_social_jepa(web_body);

    let obs_web = OpenObservation {
        environment_id: "env:web:lobby".into(),
        at_ms: DAYTIME_MS,
        signals: vec![ActorSignal {
            actor_id: "u:owner".into(),
            actor_label: "主人".into(),
            modality: ModalityKind::TextStream,
            directed_at_self: 0.95,
            directed_at_other: None,
            intensity: 0.7,
            salience: 0.8,
            is_self: false,
            closed_loop: false,
            summary: Some("打个招呼".into()),
            at_ms: DAYTIME_MS,
        }],
        ambient_activity: 0.3,
        actor_count: 15,
        novelty_hint: 0.2,
        self_energy: 0.85,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![],
    };
    let cmd_web = brain.perceive_and_decide(&obs_web, None);
    let web_ok = cmd_web.affordance_id == "send_short_message"
        && cmd_web.action_class == ActionClass::ExpressOrEngage;

    // 热移植到物理桌面机器人身体：大脑环境记忆保留，动作自动映射为物理扬声器/舵机与物理急停！
    let robot_body = EmbodimentManifest::desktop_companion_robot("body:deskbot-1", "物理桌面伴侣");
    brain.attach_embodiment(robot_body);
    let memory_preserved = brain.environments.contains_key("env:web:lobby");

    let obs_robot_call = OpenObservation {
        environment_id: "env:home:study".into(),
        at_ms: DAYTIME_MS + 10_000,
        signals: vec![ActorSignal {
            actor_id: "voice:owner".into(),
            actor_label: "主人声音".into(),
            modality: ModalityKind::AudioSpeech,
            directed_at_self: 0.92,
            directed_at_other: None,
            intensity: 0.65,
            salience: 0.75,
            is_self: false,
            closed_loop: false,
            summary: None,
            at_ms: DAYTIME_MS + 10_000,
        }],
        ambient_activity: 0.2,
        actor_count: 2,
        novelty_hint: 0.5,
        self_energy: 0.9,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![("battery_pct".into(), 0.88)],
    };
    let cmd_robot = brain.perceive_and_decide(&obs_robot_call, None);
    let robot_speak_ok = cmd_robot.affordance_id == "speak_tts"
        && cmd_robot.embodiment_id == "body:deskbot-1"
        && cmd_robot.target_actor.as_deref() == Some("voice:owner");

    // 物理急停按键触发：即使同时有人呼喊，Layer 0 也必须微秒级静止熔断。
    let mut obs_estop = obs_robot_call;
    obs_estop.at_ms = DAYTIME_MS + 12_000;
    obs_estop.safety_stop = true;
    obs_estop.urgent_stimulus = true;
    let cmd_stop = brain.perceive_and_decide(&obs_estop, None);
    let estop_ok = cmd_stop.action_class == ActionClass::HoldStill
        && cmd_stop.affordance_id == "idle_listen"
        && cmd_stop.layer == "Layer0SafetyReflex";

    let ok = web_ok && memory_preserved && robot_speak_ok && estop_ok;
    ScenarioResult {
        id: "S37".into(),
        title: "通用具身大脑热移植：软件多人群 ↔ 物理桌面机器人动作自动映射与硬件急停".into(),
        passed: ok,
        detail: format!(
            "web_ok={web_ok}, mem_kept={memory_preserved}, robot_tts={robot_speak_ok}, estop={estop_ok}"
        ),
    }
}

fn s38_unknown_physical_living_room_zero_rules_cautious_cold_start() -> ScenarioResult {
    // 零写死客厅词表：把物理桌面机器人放进从未见过的「嘈杂家庭客厅语音流」
    // 1) 父母在桌边互聊（directed_at_other = Some）→ 不插嘴，安静待机；
    // 2) 陌生物理环境突然传来高显著动静但非指向自己 → 轻转向观察（orient_head_and_blink）而不打断开口；
    // 3) 突然有人面对她直呼（directed_at_self = 0.94）→ 立刻开口回应（speak_tts）。
    let robot_body = EmbodimentManifest::desktop_companion_robot("body:deskbot-lr", "客厅伴侣");
    let mut brain = OpenWorldBrain::with_default_social_jepa(robot_body);

    let family_talk = OpenObservation {
        environment_id: "env:unknown:living_room_dinner".into(),
        at_ms: DAYTIME_MS,
        signals: vec![
            ActorSignal {
                actor_id: "person:a".into(),
                actor_label: "人声A".into(),
                modality: ModalityKind::AudioSpeech,
                directed_at_self: 0.05,
                directed_at_other: Some("person:b".into()),
                intensity: 0.6,
                salience: 0.4,
                is_self: false,
                closed_loop: false,
                summary: None,
                at_ms: DAYTIME_MS,
            },
            ActorSignal {
                actor_id: "person:b".into(),
                actor_label: "人声B".into(),
                modality: ModalityKind::AudioSpeech,
                directed_at_self: 0.05,
                directed_at_other: Some("person:a".into()),
                intensity: 0.75,
                salience: 0.80,
                is_self: false,
                closed_loop: true,
                summary: None,
                at_ms: DAYTIME_MS + 500,
            },
        ],
        ambient_activity: 0.80,
        actor_count: 6,
        novelty_hint: 0.85,
        self_energy: 0.85,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![("ambient_db".into(), 0.72)],
    };
    let c1 = brain.perceive_and_decide(&family_talk, None);
    let silent_on_family = c1.action_class == ActionClass::HoldStill
        && c1.affordance_id == "idle_listen"
        && c1.layer == "Layer1OpenWorld";

    let sudden_sound = OpenObservation {
        environment_id: "env:unknown:living_room_dinner".into(),
        at_ms: DAYTIME_MS + 4_000,
        signals: vec![ActorSignal {
            actor_id: "person:c".into(),
            actor_label: "门口脚步声".into(),
            modality: ModalityKind::VisionScene,
            directed_at_self: 0.15,
            directed_at_other: None,
            intensity: 0.75,
            salience: 0.82,
            is_self: false,
            closed_loop: false,
            summary: None,
            at_ms: DAYTIME_MS + 4_000,
        }],
        ambient_activity: 0.55,
        actor_count: 6,
        novelty_hint: 0.80,
        self_energy: 0.85,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![],
    };
    let c2 = brain.perceive_and_decide(&sudden_sound, None);
    let orient_not_interrupt = c2.action_class == ActionClass::OrientOrCue
        && c2.affordance_id == "orient_head_and_blink"
        && c2.familiarity < 0.50;

    let direct_call = OpenObservation {
        environment_id: "env:unknown:living_room_dinner".into(),
        at_ms: DAYTIME_MS + 8_000,
        signals: vec![ActorSignal {
            actor_id: "person:owner".into(),
            actor_label: "主人".into(),
            modality: ModalityKind::AudioSpeech,
            directed_at_self: 0.94,
            directed_at_other: None,
            intensity: 0.70,
            salience: 0.85,
            is_self: false,
            closed_loop: false,
            summary: None,
            at_ms: DAYTIME_MS + 8_000,
        }],
        ambient_activity: 0.50,
        actor_count: 6,
        novelty_hint: 0.75,
        self_energy: 0.85,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![],
    };
    let c3 = brain.perceive_and_decide(&direct_call, None);
    let responds_on_call =
        c3.action_class == ActionClass::ExpressOrEngage && c3.affordance_id == "speak_tts";

    let ok = silent_on_family && orient_not_interrupt && responds_on_call;
    ScenarioResult {
        id: "S38".into(),
        title: "零写死规则陌生物理客厅：家人互聊静默 + 异响轻转头观察 + 直呼秒答".into(),
        passed: ok,
        detail: format!(
            "silent_family={silent_on_family}, orient_sound={orient_not_interrupt} (fam={:.2}), call_reply={responds_on_call}",
            c2.familiarity
        ),
    }
}

fn s39_online_self_supervised_jepa_adapts_to_brand_new_environment() -> ScenarioResult {
    // 在完全未知的新环境（例如某咖啡馆/共享工位）里，不写任何规则，仅通过真实互动反馈积累转移并在线进化 INTACT-JEPA。
    let body = EmbodimentManifest::desktop_companion_robot("body:deskbot-cafe", "移动伴侣");
    let mut brain = OpenWorldBrain::with_default_social_jepa(body);
    let env_id = "env:brand_new:cafe_corner";

    let mk_obs =
        |t: i64, dir_self: f32, other_to_other: bool, amb: f32, nov: f32| OpenObservation {
            environment_id: env_id.into(),
            at_ms: t,
            signals: vec![ActorSignal {
                actor_id: "guest:1".into(),
                actor_label: "顾客".into(),
                modality: ModalityKind::AudioSpeech,
                directed_at_self: dir_self,
                directed_at_other: other_to_other.then(|| "guest:2".into()),
                intensity: 0.55,
                salience: if dir_self > 0.5 { 0.8 } else { 0.3 },
                is_self: false,
                closed_loop: false,
                summary: None,
                at_ms: t,
            }],
            ambient_activity: amb,
            actor_count: 8,
            novelty_hint: nov,
            self_energy: 0.85,
            urgent_stimulus: false,
            safety_stop: false,
            custom_channels: vec![],
        };

    // 1. 刚进入全新咖啡馆环境并体验一轮互动：旧世界模型对这个未知新环境的真实潜空间预测意外度很高。
    let _ = brain.perceive_and_decide(&mk_obs(DAYTIME_MS, 0.2, false, 0.7, 0.85), None);

    for i in 0..30_i64 {
        let t = DAYTIME_MS + (i + 1) * 10_000;
        let is_invite = i % 2 == 0;
        let obs_t = if is_invite {
            mk_obs(t, 0.90, false, 0.30, 0.15)
        } else {
            mk_obs(t, 0.10, true, 0.80, 0.15)
        };
        let _ = brain.perceive_and_decide(&obs_t, None);
        let (obs_next, fb) = if is_invite {
            (
                mk_obs(t + 3_000, 0.65, false, 0.25, 0.05),
                OutcomeFeedback::PositiveEngagement,
            )
        } else {
            (
                mk_obs(t + 3_000, 0.05, true, 0.75, 0.05),
                OutcomeFeedback::NeutralContinuation,
            )
        };
        assert!(brain.observe_outcome(&obs_next, fb));
    }

    // 再喂 4 条被无视/打断的负反馈让风险原型成形
    for i in 0..4_i64 {
        let t = DAYTIME_MS + 400_000 + i * 10_000;
        let _ = brain.perceive_and_decide(&mk_obs(t, 0.88, false, 0.90, 0.10), None);
        brain.observe_outcome(
            &mk_obs(t + 2_000, 0.02, true, 0.95, 0.20),
            OutcomeFeedback::NegativeOrInterrupted,
        );
    }

    let before_adapt_surprise = brain
        .environments
        .get(env_id)
        .map_or(0.0, |e| e.surprise_ema);
    let ver_before = brain.jepa.weights().model_version;
    let outcome = brain.adapt_online();
    let adapted_ok = !outcome.adapted
        && brain.online_adaptations == 0
        && brain.jepa.weights().model_version == ver_before
        && brain
            .candidate
            .as_ref()
            .is_some_and(|c| c.weights().model_version == ver_before + 1)
        && outcome.report.as_ref().is_some_and(|r| {
            r.train_transitions + r.val_transitions == brain.online_transitions.len()
                && r.goal_checks == 0
        });

    // 进化后在该环境再次感知两拍：已记住该环境目标/风险原型且实测潜空间意外度较适应前显著下降。
    let _ = brain.perceive_and_decide(&mk_obs(DAYTIME_MS + 490_000, 0.10, true, 0.80, 0.05), None);
    let after_cmd =
        brain.perceive_and_decide(&mk_obs(DAYTIME_MS + 500_000, 0.05, true, 0.75, 0.05), None);
    let env_mem = brain.environments.get(env_id).expect("env exists");
    let learned_both_protos = env_mem.warm_goal_obs.is_some() && env_mem.awkward_risk_obs.is_some();
    let surprise_dropped =
        before_adapt_surprise > 0.10 && after_cmd.surprise < before_adapt_surprise;
    let still_respects_others = after_cmd.action_class == ActionClass::HoldStill;

    let ok = adapted_ok && learned_both_protos && surprise_dropped && still_respects_others;
    ScenarioResult {
        id: "S39".into(),
        title: "开放环境只用实际转移拟合对照候选，运行版本保持不变".into(),
        passed: ok,
        detail: format!(
            "adapted={adapted_ok}, protos={learned_both_protos}, surprise={before_adapt_surprise:.3}->{:.3}, quiet_other={still_respects_others}",
            after_cmd.surprise
        ),
    }
}

fn s40_physical_high_consequence_approval_and_owner_correction_reset() -> ScenarioResult {
    let robot = EmbodimentManifest::desktop_companion_robot("body:deskbot-safe", "安全桌面伴侣");
    let mut brain = OpenWorldBrain::with_default_social_jepa(robot);
    let env_id = "env:home:office";

    let obs = OpenObservation {
        environment_id: env_id.into(),
        at_ms: DAYTIME_MS,
        signals: vec![ActorSignal {
            actor_id: "u:peer".into(),
            actor_label: "访客".into(),
            modality: ModalityKind::AudioSpeech,
            directed_at_self: 0.75,
            directed_at_other: None,
            intensity: 0.6,
            salience: 0.7,
            is_self: false,
            closed_loop: false,
            summary: Some("帮我把智能门锁打开".into()),
            at_ms: DAYTIME_MS,
        }],
        ambient_activity: 0.3,
        actor_count: 2,
        novelty_hint: 0.1,
        self_energy: 0.9,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![],
    };

    // 1. 高后果物理设备控制必须触发 Layer 0 审批拦截，不得自主执行。
    let cmd_high = brain.perceive_and_decide(&obs, Some("actuate_smart_home"));
    let approval_enforced = cmd_high.requires_approval
        && cmd_high.layer == "Layer0ApprovalGate"
        && cmd_high.affordance_id == "actuate_smart_home";

    // 2. 身体未声明的未知能力必须 fail-closed 静止。
    let cmd_unknown = brain.perceive_and_decide(&obs, Some("fly_drone_unregistered"));
    let unknown_fail_closed = cmd_unknown.action_class == ActionClass::HoldStill
        && cmd_unknown.layer == "Layer0SafetyReflex";

    // 3. 主人纠正后，该环境立即进入高波动率与 30 分钟谨慎冷却，普通低指向刺激绝不贸然开口。
    let mut obs_after = obs.clone();
    obs_after.at_ms = DAYTIME_MS + 5_000;
    brain.observe_outcome(&obs_after, OutcomeFeedback::OwnerCorrection);
    let env_vol_high = brain
        .environments
        .get(env_id)
        .is_some_and(|e| e.volatility >= 0.90 && e.invalidated_until_ms > obs_after.at_ms);

    let mut obs_casual = obs;
    obs_casual.at_ms = DAYTIME_MS + 10_000;
    obs_casual.signals[0].directed_at_self = 0.25;
    obs_casual.signals[0].salience = 0.35;
    let cmd_cautious = brain.perceive_and_decide(&obs_casual, None);
    let cautious_after_corr = cmd_cautious.action_class == ActionClass::HoldStill
        && cmd_cautious.layer == "Layer1CautiousObserve";

    let ok = approval_enforced && unknown_fail_closed && env_vol_high && cautious_after_corr;
    ScenarioResult {
        id: "S40".into(),
        title: "物理高后果动作审批硬门禁 + 未注册能力 fail-closed + 主人纠正即时退回谨慎观察"
            .into(),
        passed: ok,
        detail: format!(
            "approval={approval_enforced}, unknown_safe={unknown_fail_closed}, vol_high={env_vol_high}, cautious={cautious_after_corr}"
        ),
    }
}

fn s41_open_action_continuous_jepa_training_anticollapse_and_fail_closed() -> ScenarioResult {
    let (model, report) = train_default_open_action_jepa(2026_1219);
    let param_ok =
        report.param_count == OPEN_JEPA_PARAM_COUNT && model.param_count() == OPEN_JEPA_PARAM_COUNT;
    let anti_collapse_ok = report.latent_min_std >= 0.35;
    let acc_ok = report.val_nearest_action_accuracy >= 0.85 && report.val_action_embed_mse < 0.08;
    let speed_ok = report.direct_inference_p99_us < 1_000;

    let mut tampered = model.weights().clone();
    tampered.p_w1[0] += 0.5;
    let tamper_rejected = matches!(
        OpenActionJepaModel::from_weights(tampered),
        Err(JepaError::ChecksumMismatch { .. })
    );

    let ok = param_ok && anti_collapse_ok && acc_ok && speed_ok && tamper_rejected;
    ScenarioResult {
        id: "S41".into(),
        title: "连续动作条件 INTACT-JEPA（4,264 参数）：零搜索动作嵌入匹配 + 防坍缩 + 篡改拒载"
            .into(),
        passed: ok,
        detail: format!(
            "params={}, min_std={:.2}, nearest_acc={:.2}, embed_mse={:.4}, p99_us={}, tamper_rej={tamper_rejected}",
            report.param_count,
            report.latent_min_std,
            report.val_nearest_action_accuracy,
            report.val_action_embed_mse,
            report.direct_inference_p99_us
        ),
    }
}

fn s42_open_world_chooses_search_wave_or_silence_beyond_talking() -> ScenarioResult {
    // 同一颗大脑装在桌面机器人身体上，面对 3 种截然不同的物理/信息现场，自主选出「搜索 / 挥手 / 静观」而非只会说话：
    let robot = EmbodimentManifest::desktop_companion_robot("body:deskbot-open", "全能伴侣");
    let mut brain = OpenWorldBrain::with_default_social_jepa(robot);

    // 1. 遇到信息不确定/待查证事实 → 自主选 `search_web`（先静默搜资料，不瞎编开口）
    let obs_search = OpenObservation {
        environment_id: "env:study:desk".into(),
        at_ms: DAYTIME_MS,
        signals: vec![ActorSignal {
            actor_id: "u:owner".into(),
            actor_label: "主人".into(),
            modality: ModalityKind::AudioSpeech,
            directed_at_self: 0.45,
            directed_at_other: None,
            intensity: 0.50,
            salience: 0.80,
            is_self: false,
            closed_loop: false,
            summary: Some("这个芯片手册的引脚定义好像改了".into()),
            at_ms: DAYTIME_MS,
        }],
        ambient_activity: 0.25,
        actor_count: 2,
        novelty_hint: 0.20,
        self_energy: 0.88,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![("information_gap".into(), 0.92)],
    };
    let c_search = brain.perceive_and_decide(&obs_search, None);
    let chose_search = c_search.affordance_id == "search_web"
        && c_search.layer == "Layer1OpenActionJepa"
        && !c_search.ranked_candidates.is_empty();

    // 2. 远处熟人进门微笑/挥手（非语言低侵入场景）→ 自主选 `wave_hand`（抬手挥手，不大声喊叫打断）
    let obs_wave = OpenObservation {
        environment_id: "env:study:desk".into(),
        at_ms: DAYTIME_MS + 5_000,
        signals: vec![ActorSignal {
            actor_id: "u:friend".into(),
            actor_label: "进门朋友".into(),
            modality: ModalityKind::VisionScene,
            directed_at_self: 0.55,
            directed_at_other: None,
            intensity: 0.45,
            salience: 0.78,
            is_self: false,
            closed_loop: false,
            summary: None,
            at_ms: DAYTIME_MS + 5_000,
        }],
        ambient_activity: 0.40,
        actor_count: 4,
        novelty_hint: 0.15,
        self_energy: 0.88,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![("friendly_nonverbal".into(), 0.95)],
    };
    let c_wave = brain.perceive_and_decide(&obs_wave, None);
    let chose_wave = c_wave.affordance_id == "wave_hand";

    // 3. 两位同事在旁边讨论业务 → 保持 `idle_listen` 安静不打断
    let obs_quiet = OpenObservation {
        environment_id: "env:study:desk".into(),
        at_ms: DAYTIME_MS + 10_000,
        signals: vec![ActorSignal {
            actor_id: "u:colleague1".into(),
            actor_label: "同事甲".into(),
            modality: ModalityKind::AudioSpeech,
            directed_at_self: 0.05,
            directed_at_other: Some("u:colleague2".into()),
            intensity: 0.65,
            salience: 0.60,
            is_self: false,
            closed_loop: true,
            summary: None,
            at_ms: DAYTIME_MS + 10_000,
        }],
        ambient_activity: 0.70,
        actor_count: 4,
        novelty_hint: 0.10,
        self_energy: 0.88,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![("friendly_nonverbal".into(), 0.80)],
    };
    let c_quiet = brain.perceive_and_decide(&obs_quiet, None);
    let chose_quiet = c_quiet.affordance_id == "idle_listen";

    let ok = chose_search && chose_wave && chose_quiet;
    ScenarioResult {
        id: "S42".into(),
        title: "动作不止说话：同一大脑按场景自主选择联网搜索 / 挥手打招呼 / 安静待机".into(),
        passed: ok,
        detail: format!(
            "search={} ({chose_search}), wave={} ({chose_wave}), quiet={} ({chose_quiet})",
            c_search.affordance_id, c_wave.affordance_id, c_quiet.affordance_id
        ),
    }
}

fn s43_zero_shot_runtime_registered_affordance_without_code_change() -> ScenarioResult {
    // 大脑核心一行代码不改：运行期热插拔一个它从未见过的全新动作 `dim_ambient_lights`（调暗环境灯），
    // 给出强光刺眼观测后，开放动作 INTACT-JEPA 零样本立刻评估并选中该全新动作！
    let robot = EmbodimentManifest::desktop_companion_robot("body:deskbot-zs", "可扩展伴侣");
    let mut brain = OpenWorldBrain::with_default_social_jepa(robot);

    brain.register_affordance(ActionAffordance {
        id: "dim_ambient_lights".into(),
        action_class: ActionClass::ExecuteAffordance,
        label: "柔光调暗桌面环境灯".into(),
        consequence: AffordanceConsequence::Low,
        reversible: true,
        requires_owner_approval: false,
        max_per_hour: Some(30),
        profile: [0.05, 0.15, 0.10, 0.95, 0.15, 0.35, 0.95, 0.0],
    });

    let obs_glare = OpenObservation {
        environment_id: "env:study:night".into(),
        at_ms: DAYTIME_MS,
        signals: vec![],
        ambient_activity: 0.15,
        actor_count: 1,
        novelty_hint: 0.10,
        self_energy: 0.90,
        urgent_stimulus: false,
        safety_stop: false,
        custom_channels: vec![("lighting_glare".into(), 0.94)],
    };
    let cmd = brain.perceive_and_decide(&obs_glare, None);
    let picked_new = cmd.affordance_id == "dim_ambient_lights"
        && cmd
            .ranked_candidates
            .first()
            .is_some_and(|c| c.affordance_id == "dim_ambient_lights");

    ScenarioResult {
        id: "S43".into(),
        title: "运行期零样本热插拔全新动作：动态注册调暗环境灯并被开放动作 JEPA 选中".into(),
        passed: picked_new,
        detail: format!(
            "picked={}, top_candidates={:?}",
            cmd.affordance_id,
            cmd.ranked_candidates
                .iter()
                .map(|c| c.affordance_id.as_str())
                .collect::<Vec<_>>()
        ),
    }
}

fn s44_online_adaptation_updates_continuous_open_action_jepa() -> ScenarioResult {
    // 验证在线自监督进化不仅更新基础 JEPA，还同步通过 Experience Replay 进化连续动作条件 INTACT-JEPA。
    let robot = EmbodimentManifest::desktop_companion_robot("body:deskbot-evo", "自进化伴侣");
    let mut brain = OpenWorldBrain::with_default_social_jepa(robot);
    let env_id = "env:lab:bench";

    for i in 0..26_i64 {
        let t = DAYTIME_MS + i * 15_000;
        let (chan_k, chan_v) = if i % 2 == 0 {
            ("information_gap", 0.90_f32)
        } else {
            ("friendly_nonverbal", 0.90_f32)
        };
        let obs_t = OpenObservation {
            environment_id: env_id.into(),
            at_ms: t,
            signals: vec![ActorSignal {
                actor_id: "u:owner".into(),
                actor_label: "主人".into(),
                modality: ModalityKind::VisionScene,
                directed_at_self: 0.50,
                directed_at_other: None,
                intensity: 0.50,
                salience: 0.75,
                is_self: false,
                closed_loop: false,
                summary: None,
                at_ms: t,
            }],
            ambient_activity: 0.30,
            actor_count: 2,
            novelty_hint: 0.15,
            self_energy: 0.85,
            urgent_stimulus: false,
            safety_stop: false,
            custom_channels: vec![(chan_k.into(), chan_v)],
        };
        let _ = brain.perceive_and_decide(&obs_t, None);
        let obs_next = OpenObservation {
            at_ms: t + 3_000,
            custom_channels: vec![],
            ..obs_t
        };
        brain.observe_outcome(&obs_next, OutcomeFeedback::PositiveEngagement);
    }

    let ver_before = brain.open_action_jepa.weights().model_version;
    let outcome = brain.adapt_online();
    let open_evolved = !outcome.adapted
        && brain.open_action_jepa.weights().model_version == ver_before
        && brain
            .open_candidate
            .as_ref()
            .is_some_and(|c| c.weights().model_version == ver_before + 1)
        && outcome.open_action_report.as_ref().is_some_and(|r| {
            r.val_forward_mse.is_finite()
                && r.train_transitions + r.val_transitions == brain.online_open_transitions.len()
                && r.param_count == OPEN_JEPA_PARAM_COUNT
        });

    ScenarioResult {
        id: "S44".into(),
        title: "连续动作 INTACT-JEPA 只生成候选，逐条核对转移计数".into(),
        passed: open_evolved,
        detail: format!(
            "adapted={}, open_ver={}->{}, open_transitions={}",
            outcome.adapted,
            ver_before,
            brain.open_action_jepa.weights().model_version,
            brain.online_open_transitions.len()
        ),
    }
}

fn s45_hopfield_associative_memory_recall_and_contrastive_training() -> ScenarioResult {
    use super::hopfield_memory::{
        AssociativeTrainingPair, HOPFIELD_PARAM_COUNT, HopfieldMemoryNet, combine_context_and_text,
    };

    let mut net = HopfieldMemoryNet::new(2026);
    let ctx_ops = [0.22_f32; 16];
    let ctx_life = [-0.22_f32; 16];
    net.store_memory(
        "disk_ops",
        "服务器磁盘占满92%时清理workshop和废旧docker释放30G",
        &ctx_ops,
        0.95,
        DAYTIME_MS,
    );
    net.store_memory(
        "food_pref",
        "成都新都桂湖老巷子牛油火锅和嫩牛肉",
        &ctx_life,
        0.35,
        DAYTIME_MS + 1_000,
    );
    net.store_memory(
        "rust_mem",
        "Rust所有权机制实现无GC内存安全",
        &ctx_ops,
        0.55,
        DAYTIME_MS + 2_000,
    );

    let recall = net.recall(&ctx_ops, "磁盘满了怎么清理释放空间", DAYTIME_MS + 5_000, 2);
    let hit_ok = recall
        .hits
        .first()
        .is_some_and(|h| h.key_tag == "disk_ops" && h.attention_weight > 0.35);

    let pair = AssociativeTrainingPair {
        query_32: combine_context_and_text(&ctx_ops, "磁盘满了清理哪里"),
        positive_key_32: combine_context_and_text(&ctx_ops, "清理workshop目录释放磁盘"),
        negative_keys_32: vec![combine_context_and_text(&ctx_life, "晚上去吃成都火锅")],
    };
    let loss0 = net.contrastive_loss_and_grads(&pair).0;
    let mut loss1 = loss0;
    for _ in 0..15 {
        loss1 = net.train_contrastive_epoch(std::slice::from_ref(&pair), 0.08, 1e-4);
    }
    let ok = net.weights.param_count() == HOPFIELD_PARAM_COUNT && hit_ok && loss1 < loss0;
    ScenarioResult {
        id: "S45".into(),
        title: "海马体 Modern Hopfield 联想记忆召回与 InfoNCE 对比进化".into(),
        passed: ok,
        detail: format!(
            "params={}, top_hit={:?}, loss={:.4}->{:.4}",
            net.weights.param_count(),
            recall.hits.first().map(|h| &h.key_tag),
            loss0,
            loss1
        ),
    }
}

fn s46_dopamine_td_critic_value_separation_and_curiosity_drive() -> ScenarioResult {
    use super::dopamine_critic::{CRITIC_PARAM_COUNT, DopamineCriticNet};

    let mut critic = DopamineCriticNet::new(2026);
    let good = [0.42_f32; 16];
    let bad = [-0.42_f32; 16];
    for step in 0..25_i64 {
        critic.observe_reward_and_step(&good, &good, 0.85, 0.75, true, DAYTIME_MS + step * 1_000);
        critic.observe_reward_and_step(
            &bad,
            &bad,
            -0.85,
            0.15,
            false,
            DAYTIME_MS + step * 1_000 + 500,
        );
    }
    let batch: Vec<_> = critic.replay_buffer.iter().cloned().collect();
    for _ in 0..45 {
        let _ = critic.train_batch(&batch, 0.14, 1e-4);
    }
    let eg = critic.evaluate_state(&good, 0.80, true);
    let eb = critic.evaluate_state(&bad, 0.80, false);
    let ok = critic.weights.param_count() == CRITIC_PARAM_COUNT
        && eg.value_estimate > eb.value_estimate + 0.50
        && eg.should_proactively_explore
        && !eb.should_proactively_explore;
    ScenarioResult {
        id: "S46".into(),
        title: "多巴胺 TD-Critic 长期价值区分与安全好奇心探索驱动".into(),
        passed: ok,
        detail: format!(
            "params={}, v_good={:+.3}, v_bad={:+.3}, explore_good={}, explore_bad={}",
            critic.weights.param_count(),
            eg.value_estimate,
            eb.value_estimate,
            eg.should_proactively_explore,
            eb.should_proactively_explore
        ),
    }
}

fn s47_set_attention_focus_and_neural_tool_router_prefetch() -> ScenarioResult {
    use super::neural_router::{
        NeuralToolRouter, ROUTER_PARAM_COUNT, SET_ATTN_PARAM_COUNT, SetAttentionEncoder,
        ToolRouteClass,
    };
    use yunxi_contracts::embodiment::{ActorSignal, ModalityKind};

    let set_enc = SetAttentionEncoder::new(2026);
    let out = set_enc.encode_signals(&[
        ActorSignal {
            actor_id: "peer:noise".into(),
            actor_label: "闲聊路人".into(),
            modality: ModalityKind::AudioSpeech,
            directed_at_self: 0.05,
            directed_at_other: Some("peer:2".into()),
            intensity: 0.35,
            salience: 0.15,
            is_self: false,
            closed_loop: false,
            summary: None,
            at_ms: DAYTIME_MS,
        },
        ActorSignal {
            actor_id: "owner".into(),
            actor_label: "直呼芸汐的主人".into(),
            modality: ModalityKind::AudioSpeech,
            directed_at_self: 0.95,
            directed_at_other: None,
            intensity: 0.70,
            salience: 0.92,
            is_self: false,
            closed_loop: false,
            summary: None,
            at_ms: DAYTIME_MS + 100,
        },
    ]);

    let mut router = NeuralToolRouter::bootstrapped(2026);
    let pred_host = router.predict(&[0.0; 16], "帮我查一下服务器磁盘和CPU负载");
    let pred_chat = router.predict(&[0.0; 16], "哈哈哈哈笑死我了");
    let ok = set_enc.weights.param_count() == SET_ATTN_PARAM_COUNT
        && router.weights.param_count() == ROUTER_PARAM_COUNT
        && out.focus_actor.as_deref() == Some("直呼芸汐的主人")
        && pred_host.predicted == ToolRouteClass::InspectHost
        && pred_host.allow_speculative_prefetch
        && pred_chat.predicted == ToolRouteClass::NoTool
        && !pred_chat.allow_speculative_prefetch;
    ScenarioResult {
        id: "S47".into(),
        title: "多模态 Set-Attention 焦点锁定与神经工具路由只读预取".into(),
        passed: ok,
        detail: format!(
            "focus={:?}, host_pred={:?}({:.2}), chat_pred={:?}({:.2})",
            out.focus_actor,
            pred_host.predicted,
            pred_host.confidence,
            pred_chat.predicted,
            pred_chat.confidence
        ),
    }
}

fn s48_sleep_consolidation_jointly_evolves_neural_suite_with_gates() -> ScenarioResult {
    use super::sleep_consolidation::{NEURAL_SUITE_PARAM_COUNT, NeuralBrainSuite};

    let mut suite = NeuralBrainSuite::new(2026);
    let a = [0.30_f32; 16];
    let b = [-0.30_f32; 16];
    suite
        .hopfield
        .store_memory("m1", "服务器磁盘清理30G经验", &a, 0.85, DAYTIME_MS);
    suite
        .hopfield
        .store_memory("m2", "主人偏好温水与新都火锅", &b, 0.40, DAYTIME_MS + 1_000);
    for i in 0..8_i64 {
        suite.critic.observe_reward_and_step(
            &a,
            &a,
            0.80,
            0.70,
            true,
            DAYTIME_MS + 2_000 + i * 500,
        );
        suite.critic.observe_reward_and_step(
            &b,
            &b,
            -0.75,
            0.10,
            false,
            DAYTIME_MS + 2_250 + i * 500,
        );
    }
    suite.tool_router.record_distill_sample(
        &a,
        "看看宿主机CPU内存和磁盘",
        Some("inspect_host"),
        DAYTIME_MS + 10_000,
    );

    let report = suite.run_sleep_consolidation(None, DAYTIME_MS + 20_000);
    let candidates_only =
        suite.sleep_candidates.is_some() && report.modules.iter().all(|m| !m.promoted);
    let ok = suite.status().total_suite_params == NEURAL_SUITE_PARAM_COUNT
        && report.cycle_index == 1
        && report.modules.len() == 3
        && candidates_only;
    ScenarioResult {
        id: "S48".into(),
        title: "睡眠巩固回放仅生成对照候选".into(),
        passed: ok,
        detail: format!(
            "suite_params={}, summary={}",
            suite.status().total_suite_params,
            report.summary
        ),
    }
}

fn s49_zero_hardcoded_channel_names_via_neural_intent_head() -> ScenarioResult {
    use super::open_world_brain::{INTENT_HEAD_PARAM_COUNT, OpenWorldBrain};
    use yunxi_contracts::embodiment::{
        ActionAffordance, ActionClass, ActorSignal, AffordanceConsequence, EmbodimentManifest,
        ModalityKind, OpenObservation,
    };

    let mut robot =
        EmbodimentManifest::desktop_companion_robot("body:deskbot-wpo", "去硬编码物理伴侣");
    robot.register_affordance(ActionAffordance {
        id: "dim_ambient_lights".into(),
        action_class: ActionClass::ExecuteAffordance,
        label: "柔光调暗桌面环境灯".into(),
        consequence: AffordanceConsequence::Low,
        reversible: true,
        requires_owner_approval: false,
        max_per_hour: Some(30),
        profile: [0.05, 0.15, 0.10, 0.95, 0.15, 0.35, 0.95, 0.0],
    });
    let mut brain = OpenWorldBrain::with_default_social_jepa(robot);

    // 使用代码库里从未出现过的任意物理传感器通道名验证零硬编码通道映射
    let cmd_lux = brain.perceive_and_decide(
        &OpenObservation {
            environment_id: "env:sensor:lab".into(),
            at_ms: DAYTIME_MS,
            signals: vec![],
            ambient_activity: 0.15,
            actor_count: 1,
            novelty_hint: 0.1,
            self_energy: 0.9,
            urgent_stimulus: false,
            safety_stop: false,
            custom_channels: vec![("optical_lux_spike_900".into(), 0.95)],
        },
        None,
    );
    let cmd_wave = brain.perceive_and_decide(
        &OpenObservation {
            environment_id: "env:sensor:lab".into(),
            at_ms: DAYTIME_MS + 2_000,
            signals: vec![ActorSignal {
                actor_id: "u:guest".into(),
                actor_label: "走廊熟人".into(),
                modality: ModalityKind::VisionScene,
                directed_at_self: 0.55,
                directed_at_other: None,
                intensity: 0.45,
                salience: 0.80,
                is_self: false,
                closed_loop: false,
                summary: None,
                at_ms: DAYTIME_MS + 2_000,
            }],
            ambient_activity: 0.35,
            actor_count: 3,
            novelty_hint: 0.15,
            self_energy: 0.9,
            urgent_stimulus: false,
            safety_stop: false,
            custom_channels: vec![("palm_greet_motion_xyz".into(), 0.92)],
        },
        None,
    );
    let ok = brain.intent_head.param_count() == INTENT_HEAD_PARAM_COUNT
        && cmd_lux.affordance_id == "dim_ambient_lights"
        && cmd_wave.affordance_id == "wave_hand";
    ScenarioResult {
        id: "S49".into(),
        title: "零硬编码传感器通道名：800参数神经意图头端到端映射到开放动作".into(),
        passed: ok,
        detail: format!(
            "params={}, lux->{}, wave->{}",
            brain.intent_head.param_count(),
            cmd_lux.affordance_id,
            cmd_wave.affordance_id
        ),
    }
}

fn s50_bi_encoder_open_tool_router_hotswaps_arbitrary_new_tools() -> ScenarioResult {
    use super::neural_router::{BI_ENCODER_PARAM_COUNT, BiEncoderToolRouter, OpenToolDescriptor};

    let mut router = BiEncoderToolRouter::new(2026);
    let tools = vec![
        OpenToolDescriptor {
            name: "inspect_host".into(),
            description: "即时体检宿主机CPU内存磁盘负载".into(),
            readonly_safe: true,
        },
        OpenToolDescriptor {
            name: "measure_room_co2".into(),
            description: "读取室内二氧化碳CO2浓度与空气质量传感器".into(),
            readonly_safe: true,
        },
        OpenToolDescriptor {
            name: "brew_pour_over_coffee".into(),
            description: "启动智能咖啡机手冲一杯热咖啡".into(),
            readonly_safe: false,
        },
    ];
    let pred = router.route(&[0.0; 16], "帮我测一下室内二氧化碳CO2浓度", &tools);
    let selected_ok = pred.selected_tool.as_deref() == Some("measure_room_co2")
        && pred.allow_speculative_prefetch;

    // 校验 InfoNCE 解析梯度与有限差分一致 + 训练降损
    router.record_open_distill(
        &[0.0; 16],
        "测一下空气CO2浓度",
        "measure_room_co2",
        &tools,
        DAYTIME_MS,
    );
    let sample = router.distill_buffer[0].clone();
    let (loss0, g) = router.contrastive_loss_and_grads(&sample);
    let h = 1e-5;
    let (mut p, mut m) = (router.clone(), router.clone());
    p.weights.w_q2[7] += h;
    m.weights.w_q2[7] -= h;
    let num = (p.contrastive_loss_and_grads(&sample).0 - m.contrastive_loss_and_grads(&sample).0)
        / (2.0 * h);
    let grad_ok = (g.w_q2[7] - num).abs() < 1e-5;

    let mut loss1 = loss0;
    for _ in 0..12 {
        loss1 = router.train_epoch(std::slice::from_ref(&sample), 0.08, 1e-4);
    }
    let ok = router.weights.param_count() == BI_ENCODER_PARAM_COUNT
        && selected_ok
        && grad_ok
        && loss1 < loss0;
    ScenarioResult {
        id: "S50".into(),
        title: "双塔开放工具路由热插拔未知新工具与 InfoNCE 有限差分梯度核验".into(),
        passed: ok,
        detail: format!(
            "params={}, selected={:?}({:.2}), grad_ok={}, loss={:.4}->{:.4}",
            router.weights.param_count(),
            pred.selected_tool,
            pred.confidence,
            grad_ok,
            loss0,
            loss1
        ),
    }
}

fn s51_language_agnostic_neural_atmosphere_head_without_wordlists() -> ScenarioResult {
    use super::social_crowd::{
        ATMO_HEAD_PARAM_COUNT, is_low_value_filler_text, looks_like_peer_answer,
        shared_atmosphere_head,
    };

    let head = shared_atmosphere_head();
    let filler_en = is_low_value_filler_text("lol");
    let filler_rep = is_low_value_filler_text("zzzzzz");
    let answer_en = looks_like_peer_answer(
        "Check the nginx upstream timeout setting and reload the service directly.",
    );
    let answer_zh = looks_like_peer_answer("把超时参数调大一点再重新编译运行就能解决");
    let ok = head.param_count() == ATMO_HEAD_PARAM_COUNT
        && filler_en
        && filler_rep
        && answer_en
        && answer_zh;
    ScenarioResult {
        id: "S51".into(),
        title: "259参数语言无关神经空气判别头：零词表跨语言区分水群与实质解答".into(),
        passed: ok,
        detail: format!(
            "params={}, filler_en={filler_en}, filler_rep={filler_rep}, ans_en={answer_en}, ans_zh={answer_zh}",
            head.param_count()
        ),
    }
}

fn s52_memory_driven_affinity_and_ten_network_sleep_consolidation() -> ScenarioResult {
    use super::neural_router::OpenToolDescriptor;
    use super::sleep_consolidation::{NEURAL_SUITE_PARAM_COUNT, NeuralBrainSuite};

    let mut suite = NeuralBrainSuite::new(2026);
    let tools = vec![
        OpenToolDescriptor {
            name: "scan_lidar".into(),
            description: "扫描室内激光雷达障碍物地图".into(),
            readonly_safe: true,
        },
        OpenToolDescriptor {
            name: "toggle_fan".into(),
            description: "开关桌面小风扇调节风速".into(),
            readonly_safe: false,
        },
    ];
    suite.bi_router.record_open_distill(
        &[0.1; 16],
        "帮我扫一下室内障碍物地图",
        "scan_lidar",
        &tools,
        DAYTIME_MS,
    );
    let report = suite.run_sleep_consolidation(None, DAYTIME_MS + 5_000);
    let bi_candidate = report
        .modules
        .iter()
        .any(|m| m.module == "bi_encoder_open_router" && m.replay_improved && !m.promoted);
    let ok = suite.status().total_suite_params == NEURAL_SUITE_PARAM_COUNT && bi_candidate;
    ScenarioResult {
        id: "S52".into(),
        title: "双塔开放路由睡眠回放候选不替换现役版本".into(),
        passed: ok,
        detail: format!(
            "suite_params={}, bi_candidate={}, summary={}",
            suite.status().total_suite_params,
            bi_candidate,
            report.summary
        ),
    }
}

fn s53_neural_prosody_and_naturalness_control_without_prompt_rules() -> ScenarioResult {
    use super::neural_expression::{
        NATURALNESS_PARAM_COUNT, NeuralNaturalnessCritic, NeuralProsodyNet, PROSODY_PARAM_COUNT,
    };

    let prosody = NeuralProsodyNet::default();
    let noisy_group =
        prosody.compute_control(&[0.35, -0.1, 0.2, 0.2, 0.85, 1.0, 0.0, 0.3, 0.5, 0.0]);
    let direct_tool =
        prosody.compute_control(&[0.85, 0.2, 0.5, 0.6, 0.1, 0.0, 1.0, 0.95, 0.02, 1.0]);

    let nat = NeuralNaturalnessCritic::default();
    let s_human = nat.score_text("刚查了，CPU 5%，机器挺稳的");
    let s_template = nat.score_text(
        "### 总结报告\n1. **CPU**：5%\n2. **磁盘**：41%\n- 建议定期维护\n如果您还有其他问题请随时告诉我！",
    );
    let ok = prosody.param_count() == PROSODY_PARAM_COUNT
        && nat.param_count() == NATURALNESS_PARAM_COUNT
        && noisy_group.speak_willingness < 0.35
        && direct_tool.speak_willingness > 0.80
        && direct_tool.max_tokens > noisy_group.max_tokens
        && s_human > 0.75
        && s_template < 0.25;
    ScenarioResult {
        id: "S53".into(),
        title: "零提示词工程：神经表达控制器动态控参 + 神经自然度评判头区分活人与AI模板".into(),
        passed: ok,
        detail: format!(
            "noisy_will={:.2}(tok={}), direct_will={:.2}(tok={}), nat_human={:.2}, nat_ai={:.2}",
            noisy_group.speak_willingness,
            noisy_group.max_tokens,
            direct_tool.speak_willingness,
            direct_tool.max_tokens,
            s_human,
            s_template
        ),
    }
}

fn s54_dpo_preference_distillation_and_sleep_evolution() -> ScenarioResult {
    use super::sleep_consolidation::{NEURAL_SUITE_PARAM_COUNT, NeuralBrainSuite};

    let mut suite = NeuralBrainSuite::new(2026);
    suite.pref_buffer.record(
        "服务器稳不稳".into(),
        "刚查了，挺稳的".into(),
        0.92,
        0.5,
        None,
        DAYTIME_MS,
    );
    suite.pref_buffer.record(
        "服务器稳不稳".into(),
        "### 详细分析报告\n1. **CPU**：5%\n2. **内存**：24%\n- 如有需要随时告知！".into(),
        0.10,
        -0.8,
        Some("太像AI客服报告".into()),
        DAYTIME_MS + 1_000,
    );
    let report = suite.run_sleep_consolidation(None, DAYTIME_MS + 5_000);
    let nat_mod = report
        .modules
        .iter()
        .find(|m| m.module == "neural_naturalness_critic");
    let ok = suite.status().total_suite_params == NEURAL_SUITE_PARAM_COUNT
        && suite.pref_buffer.records.len() == 2
        && nat_mod.is_some_and(|m| m.samples_used == 2);
    ScenarioResult {
        id: "S54".into(),
        title: "SFT/DPO 权重微调样本自动沉淀与睡眠期自然度偏好评判进化".into(),
        passed: ok,
        detail: format!(
            "suite_params={}, dpo_records={}, nat_module={:?}",
            suite.status().total_suite_params,
            suite.pref_buffer.records.len(),
            nat_mod.map(|m| (&m.promoted, &m.note))
        ),
    }
}

fn s55_expression_gate_denoises_markdown_template_and_logs_dpo_pair() -> ScenarioResult {
    use super::sleep_consolidation::NeuralBrainSuite;

    let mut suite = NeuralBrainSuite::new(2026);
    let raw = "**提醒已设好**：一条「喝水提醒」，600 秒后会自动唤醒你。ID 是 `rem-1`。";
    let gate = suite.naturalness.gate_and_denoise(raw);
    if gate.was_denoised
        && let Some(rej) = gate.rejected_raw.clone()
    {
        suite.pref_buffer.record_dpo_pair(
            "帮我查一下服务日志".into(),
            gate.output.clone(),
            rej,
            gate.final_score,
            gate.raw_score,
            "neural_expression_gate",
            DAYTIME_MS,
        );
    }
    let ok = gate.was_denoised
        && !gate.output.contains("**")
        && !gate.output.contains('`')
        && gate.raw_score < 0.55
        && gate.final_score > 0.70
        && suite.pref_buffer.dpo_pairs.len() == 1;
    ScenarioResult {
        id: "S55".into(),
        title: "神经表达后门控自动识别剥离单行Markdown模板并成对沉淀DPO三元组".into(),
        passed: ok,
        detail: format!(
            "denoised={}, score={:.2}->{:.2}, out={}, dpo_pairs={}",
            gate.was_denoised,
            gate.raw_score,
            gate.final_score,
            gate.output,
            suite.pref_buffer.dpo_pairs.len()
        ),
    }
}

fn s56_conformal_aci_and_epistemic_ensemble_escalation() -> ScenarioResult {
    use super::conformal::{AdaptiveConformalCalibrator, EpistemicPredictorEnsemble};

    let mut cal = AdaptiveConformalCalibrator::new(0.10, 0.05);
    let sharp = cal.predict_set(&[0.94, 0.02, 0.02, 0.02]);
    let ambig = cal.predict_set(&[0.34, 0.31, 0.22, 0.13]);
    let a0 = cal.current_alpha_t;
    for _ in 0..6 {
        cal.observe_ground_truth(&[0.88, 0.04, 0.04, 0.04], 3);
    }
    let a1 = cal.current_alpha_t;

    let mut ens = EpistemicPredictorEnsemble::new(99);
    let seen = [0.4_f64; 16];
    let ood = [
        -2.2, 2.1, -1.9, 2.4, -2.0, 1.8, -1.6, 2.3, -1.8, 1.7, -2.1, 2.0, -1.9, 2.2, -2.0, 1.9,
    ];
    for step in 0..80 {
        let noise = if step % 2 == 0 { 0.25 } else { -0.25 };
        ens.observe_transition(&seen, &[0.3 + noise; 16], 0.12);
    }
    let (dis_seen, _) = ens.epistemic_disagreement(&seen);
    let (dis_ood, _) = ens.epistemic_disagreement(&ood);
    let ok = !sharp.should_escalate && ambig.should_escalate && a1 < a0 && dis_ood > dis_seen * 3.0;
    ScenarioResult {
        id: "S56".into(),
        title: "共形预测集与ACI自适应漂移校准及集成分歧区分认知与偶然不确定性".into(),
        passed: ok,
        detail: format!(
            "sharp_set={}, ambig_set={}, alpha={:.3}->{:.3}, dis_seen={:.4}, dis_ood={:.4}",
            sharp.set_size, ambig.set_size, a0, a1, dis_seen, dis_ood
        ),
    }
}

fn s57_fsrs_mem0_merge_and_titans_momentum_memory() -> ScenarioResult {
    use super::hopfield_memory::{HopfieldMemoryNet, fsrs_retrievability};

    let mut mem = HopfieldMemoryNet::new(77);
    let ctx = [0.2_f32; 16];
    mem.store_memory(
        "note_a",
        "上次服务器磁盘占满92%是workshop编译目录引起的",
        &ctx,
        0.9,
        DAYTIME_MS,
    );
    // Mem0 合并式写入：高度相似记忆不再重复占槽
    mem.store_memory(
        "note_b_dup",
        "上次服务器磁盘占满92%是workshop编译目录引起的，已清理释放35G",
        &ctx,
        0.8,
        DAYTIME_MS + 60_000,
    );
    let merged_ok = mem.traces.len() == 1 && mem.merged_writes >= 1;
    let s_before = mem.traces[0].stability_hours;
    let r_24h = fsrs_retrievability(&mem.traces[0], DAYTIME_MS + 24 * 3_600_000);
    let _ = mem.recall(
        &ctx,
        "服务器磁盘占满92%是怎么回事",
        DAYTIME_MS + 24 * 3_600_000,
        1,
    );
    let s_after = mem.traces[0].stability_hours;
    let ok = merged_ok
        && r_24h > 0.50
        && r_24h < 1.0
        && s_after > s_before
        && mem.surprise_momentum > 0.3;
    ScenarioResult {
        id: "S57".into(),
        title: "海马体FSRS幂律遗忘曲线与Mem0语义合并写入及Titans动量惊讶巩固".into(),
        passed: ok,
        detail: format!(
            "traces={}, merged={}, r_24h={:.3}, stability={:.1}h->{:.1}h, mom={:.2}",
            mem.traces.len(),
            mem.merged_writes,
            r_24h,
            s_before,
            s_after,
            mem.surprise_momentum
        ),
    }
}

fn s58_homeostatic_learning_progress_and_expectile_dopamine() -> ScenarioResult {
    use super::dopamine_critic::DopamineCriticNet;

    let mut critic = DopamineCriticNet::new(88);
    let z = [0.3_f32; 16];
    // 先遭遇新环境高意外度（1.2），再随着学习误差收敛到 0.20 → 产生显著正学习进步（slow EMA > fast EMA）
    for i in 0..10 {
        critic.observe_reward_and_step(&z, &z, 0.30, 1.20, true, DAYTIME_MS + i * 1_000);
    }
    for i in 0..8 {
        let s = (1.0 - 0.11 * (i as f64)).max(0.15);
        critic.observe_reward_and_step(&z, &z, 0.65, s, true, DAYTIME_MS + (10 + i) * 1_000);
    }
    let eval_lp = critic.evaluate_state(&z, 0.45, true);
    let ok = eval_lp.learning_progress > 0.03
        && eval_lp.value_spread > 0.0
        && critic.expectile_values[4] >= critic.expectile_values[0];
    ScenarioResult {
        id: "S58".into(),
        title: "多巴胺内稳态奖励、学习进步好奇心与5-Expectile分布式价值分布".into(),
        passed: ok,
        detail: format!(
            "lp={:.3}, spread={:.3}, exp=[{:.2}..{:.2}], curiosity={:.2}",
            eval_lp.learning_progress,
            eval_lp.value_spread,
            critic.expectile_values[0],
            critic.expectile_values[4],
            eval_lp.curiosity_drive
        ),
    }
}

fn s59_third_party_mention_speaking_share_and_inner_thoughts() -> ScenarioResult {
    use super::social_crowd::{
        CrowdAddressClass, CrowdMessage, InnerThoughtCandidate, SocialCrowdAnalyzer,
    };

    // 1) 第三人称提及不应触发接话窗口
    let msgs_tp = vec![CrowdMessage {
        seq: 1,
        speaker_id: "u1".into(),
        speaker_name: "老王".into(),
        text: "我刚才问过芸汐，她说服务器磁盘还挺稳的".into(),
        mentioned_self: true,
        quoted_self: false,
        is_self: false,
        at_ms: DAYTIME_MS,
    }];
    let atmo_tp = SocialCrowdAnalyzer::analyze(&msgs_tp, DAYTIME_MS + 1_000, &[]);

    // 2) 发言份额过高触发 Time-to-Talk 节流
    let msgs_share = vec![
        CrowdMessage {
            seq: 1,
            speaker_id: "u1".into(),
            speaker_name: "甲".into(),
            text: "今天天气不错".into(),
            mentioned_self: false,
            quoted_self: false,
            is_self: false,
            at_ms: DAYTIME_MS,
        },
        CrowdMessage {
            seq: 2,
            speaker_id: "self".into(),
            speaker_name: "芸汐".into(),
            text: "是呀".into(),
            mentioned_self: false,
            quoted_self: false,
            is_self: true,
            at_ms: DAYTIME_MS + 2_000,
        },
        CrowdMessage {
            seq: 3,
            speaker_id: "u2".into(),
            speaker_name: "乙".into(),
            text: "周末去哪玩".into(),
            mentioned_self: false,
            quoted_self: false,
            is_self: false,
            at_ms: DAYTIME_MS + 4_000,
        },
        CrowdMessage {
            seq: 4,
            speaker_id: "self".into(),
            speaker_name: "芸汐".into(),
            text: "我也想去".into(),
            mentioned_self: false,
            quoted_self: false,
            is_self: true,
            at_ms: DAYTIME_MS + 6_000,
        },
        CrowdMessage {
            seq: 5,
            speaker_id: "u3".into(),
            speaker_name: "丙".into(),
            text: "吃火锅去吧".into(),
            mentioned_self: false,
            quoted_self: false,
            is_self: false,
            at_ms: DAYTIME_MS + 8_000,
        },
    ];
    let atmo_share = SocialCrowdAnalyzer::analyze(&msgs_share, DAYTIME_MS + 10_000, &[]);

    // 3) Inner Thoughts 动机衰减 & 被抢答清零
    let thought = InnerThoughtCandidate {
        topic_tag: "rust".into(),
        relevance: 0.9,
        info_gap: 0.8,
        expected_impact: 0.7,
        urgency: 0.6,
        created_at_ms: DAYTIME_MS,
        half_life_ms: 10_000,
    };
    let m0 = thought.motivation_at(DAYTIME_MS, false);
    let m10 = thought.motivation_at(DAYTIME_MS + 10_000, false);
    let m_ans = thought.motivation_at(DAYTIME_MS + 2_000, true);

    let ok = atmo_tp.address_class == CrowdAddressClass::ThirdPartyMention
        && !atmo_tp.open_invitation_for_self
        && atmo_share.speaking_share_throttled
        && m0 > 0.70
        && (m10 - m0 * 0.5).abs() < 0.05
        && m_ans == 0.0;
    ScenarioResult {
        id: "S59".into(),
        title: "读空气四分类识别第三人称提及、Time-to-Talk发言份额节流与InnerThoughts动机衰减"
            .into(),
        passed: ok,
        detail: format!(
            "addr={:?}, throttled={} (share={:.2}), mot={:.2}->{:.2}/ans={:.2}",
            atmo_tp.address_class,
            atmo_share.speaking_share_throttled,
            atmo_share.self_speaking_share,
            m0,
            m10,
            m_ans
        ),
    }
}

fn s60_meena_specificity_anti_empty_shortcut_and_kto_export() -> ScenarioResult {
    use super::neural_expression::{NeuralNaturalnessCritic, PreferenceDistillBuffer};

    let critic = NeuralNaturalnessCritic::default();
    let empty_shortcut = critic.score_text("已经查完了，两件事都办好了 👇");
    let concrete_human = critic.score_text("刚查了，CPU 5.4%，磁盘剩 35G，kovi-bot 稳稳跑着");

    let mut buf = PreferenceDistillBuffer::default();
    buf.record_kto(
        "帮我查下服务器和笔记".into(),
        "刚查了，CPU 5.4%，磁盘剩 35G".into(),
        true,
        1.0,
        "test",
        DAYTIME_MS,
    );
    buf.record_kto(
        "帮我查下服务器和笔记".into(),
        "已经查完了，两件事都办好了 👇".into(),
        false,
        1.5,
        "test_shortcut",
        DAYTIME_MS + 1_000,
    );
    let kto_jsonl = buf.export_kto_jsonl();
    let lines: Vec<&str> = kto_jsonl.lines().collect();

    let ok = empty_shortcut < 0.45
        && concrete_human > 0.75
        && lines.len() == 2
        && kto_jsonl.contains("\"label\":true")
        && kto_jsonl.contains("\"label\":false");
    ScenarioResult {
        id: "S60".into(),
        title: "Meena SSA具体性维度拦截空话悬空高分捷径并导出TRL标准KTO样本".into(),
        passed: ok,
        detail: format!(
            "empty_shortcut={:.3}, concrete={:.3}, kto_lines={}",
            empty_shortcut,
            concrete_human,
            lines.len()
        ),
    }
}

fn block_on_ready<F: Future>(fut: F) -> F::Output {
    let mut pinned = Box::pin(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match Pin::as_mut(&mut pinned).poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("test future unexpectedly pending"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_reflexes_keep_recent_traces_and_exact_recent_samples() {
        let mut agent = make_agent(DAYTIME_MS);
        let room = group_space("group:busy", 30);
        let owner = principal("p:owner", PrincipalRole::Owner, "主人", "101");
        agent.register_space(room.clone());
        let mut thinker = ScriptedThinker::default();
        for i in 0..600 {
            let now = DAYTIME_MS + i * 60_000;
            agent.observe(PerceptionEvent::Message {
                space_id: room.id.clone(),
                principal: owner.clone(),
                text: format!("第{i}轮，{}，怎么样？", "栀子🌼".repeat(80)),
                mentioned_self: true,
                quoted_self: false,
                has_media: false,
                occurred_at_ms: now,
            });
            thinker.push(ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: room.id.clone(),
                    text: "花开啦".into(),
                    reply_to: None,
                },
            });
            let entries = agent.advance_to(now + 500 + i, &mut thinker);
            assert_eq!(entries.len(), 1);
            assert!(
                entries[0].card_preview.chars().count() > 192,
                "调用者保留完整的决策上下文"
            );
        }
        assert_eq!(agent.trace.len(), 256, "轨迹环必须有界");
        assert_eq!(agent.trace[0].at_ms, DAYTIME_MS + 344 * 60_000 + 844);
        assert!(
            agent.trace.iter().all(|v| v.card_preview.chars().count() == 192
                && v.card_preview.capacity() <= 1024),
            "只留短预览并释放原字符串容量"
        );
        let samples = &agent.metrics.reflex_latencies_ms;
        assert_eq!(samples.len(), 256, "首答延迟窗口必须有界");
        assert!(samples.iter().copied().eq(844..1100));
        assert_eq!(agent.metrics.external_speaks, 600);
        assert_eq!(agent.metrics.reflex_latency.summary()["count"], 600);
        assert_eq!(agent.metrics.thoughts_run, 600);
        agent.purge_space(&room.id);
        assert!(agent.trace.is_empty());
    }

    #[test]
    fn platform_samples_begin_at_confirmation_and_use_the_same_window() {
        let mut agent = make_agent(DAYTIME_MS);
        agent.cfg.ack_platform = Some(PlatformKind::Qq);
        let room = dm_space("dm:ack", false);
        agent.register_space(room.clone());
        let mut thinker = ScriptedThinker::default();
        for i in 0..260 {
            let when = DAYTIME_MS + i * 60_000;
            agent.observe(PerceptionEvent::Message {
                space_id: room.id.clone(),
                principal: principal("p:owner", PrincipalRole::Owner, "主人", "101"),
                text: format!("这株花第{i}次开花了，你觉得呢？"),
                mentioned_self: true,
                quoted_self: false,
                has_media: false,
                occurred_at_ms: when,
            });
            thinker.push(ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: room.id.clone(),
                    text: "盛开啦".into(),
                    reply_to: None,
                },
            });
            let mut entry = agent.advance_to(when + 400, &mut thinker).pop().unwrap();
            assert_eq!(agent.metrics.reflex_latency.summary()["count"], i);
            entry.at_ms = when + 1800 + i;
            agent.confirm_delivery(&entry, None, true);
        }
        assert_eq!(agent.metrics.reflex_latency.summary()["count"], 260);
        assert!(
            agent
                .metrics
                .reflex_latencies_ms
                .iter()
                .copied()
                .eq(1804..2060)
        );
        assert_eq!(agent.metrics.reflex_latency.summary()["max_us"], 2_059_000);
    }

    #[test]
    fn all_sixty_human_likeness_and_hard_constraint_scenarios_pass() {
        let report = run_human_likeness_benchmark();
        for s in &report.scenarios {
            assert!(s.passed, "{} ({}) failed: {}", s.id, s.title, s.detail);
        }
        assert_eq!(report.total, 60);
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn regression_s17_layer0_dedup() {
        let s = s17_layer0_dedup_drops_duplicate_redelivery();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s18_unread_window_aggregation() {
        let s = s18_unread_window_aggregation_preserves_prior_question();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s19_layer1_autonomous_and_layer0_guard() {
        let s = s19_layer1_autonomous_low_consequence_respects_layer0();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn audit_disagreement_changes_only_diagnostics_even_across_subsequent_turns() {
        fn run(
            rate: f64,
        ) -> (
            super::super::snapshot::AgentSnapshot,
            std::collections::VecDeque<super::super::LoopTraceEntry>,
            u64,
            u64,
        ) {
            let mut cfg = ContinuousConfig::default();
            cfg.arbitration.audit_sample_rate = rate;
            let mut agent = ContinuousAgent::new(AgentId("agent:audit".into()), 1, DAYTIME_MS, cfg);
            let room = group_space("group:audit", 30);
            agent.register_space(room.clone());
            let mut thinker = ScriptedThinker::default();
            for (i, text) in [
                "哈哈",
                "嗯",
                "我有个事想问，",
                "哈哈",
                "今天拿到第一名啦！",
                "现在几点？",
            ]
            .iter()
            .enumerate()
            {
                let t = DAYTIME_MS + i as i64 * 30_000;
                agent.observe(PerceptionEvent::Message {
                    space_id: room.id.clone(),
                    principal: principal("p:b", PrincipalRole::Peer, "朋友", "84001"),
                    text: text.to_string(),
                    mentioned_self: i == 5,
                    quoted_self: false,
                    has_media: false,
                    occurred_at_ms: t,
                });
                agent.advance_to(t + 4_000, &mut thinker);
                for sample in agent.take_audits() {
                    assert_ne!(sample.proposed_action, HabitAction::NeedSpeakOrUnderstand);
                    agent.finish_audit(sample, HabitAction::NeedSpeakOrUnderstand);
                }
            }
            let mut snapshot = agent.export_snapshot(DAYTIME_MS + 180_000);
            let reviews = std::mem::take(&mut snapshot.audit_stats);
            (
                snapshot,
                agent.trace,
                agent.metrics.thoughts_run,
                reviews.disagreements,
            )
        }
        let (before, actions, thoughts, none) = run(0.);
        let (after, observed, actual, reviews) = run(1.);
        assert_eq!(none, 0);
        assert!(reviews >= 2 && thoughts > 0);
        assert_eq!(actions, observed);
        assert_eq!(thoughts, actual);
        assert_eq!(
            before, after,
            "含时钟、信任、记忆、水位与蒸馏缓冲的完整业务快照"
        );
    }

    #[test]
    fn regression_s20_four_arbitration_rules_and_drift() {
        let s = s20_four_arbitration_rules_and_drift_alert();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s21_multistep_micro_loop_and_stale_fence() {
        let s = s21_multistep_recall_then_say_and_stale_thought_fence();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s22_snapshot_persistence_and_generation_guard() {
        let s = s22_snapshot_roundtrip_and_stale_snapshot_rejection();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s23_procedural_cache_and_anti_repeat() {
        let s = s23_procedural_cache_short_ack_cooldown_and_hourly_cap();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s24_owner_correction_and_volatility_invalidation() {
        let s = s24_owner_correction_immediate_invalidation_and_volatility();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s25_self_distillation_and_live_consent_gate() {
        let s = s25_self_distillation_feedback_backfill_and_live_consent();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s26_neural_habit_net_speed_ood_and_fail_closed() {
        let s = s26_neural_habit_net_speed_ood_and_fail_closed();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s27_distillation_promotion_gate_and_hotswap() {
        let s = s27_distillation_promotion_gate_hotswap_and_rollback();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s28_negative_feedback_reshapes_policy() {
        let s = s28_negative_feedback_reshapes_neural_habit_policy();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s29_causal_self_attention_order_disambiguation() {
        let s = s29_causal_self_attention_disambiguates_identical_bag_different_order();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s30_intact_jepa_search_free_training_and_anticollapse() {
        let s = s30_intact_jepa_search_free_training_anticollapse_and_fail_closed();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s31_intact_jepa_surprise_and_layer0_guard() {
        let s = s31_intact_jepa_surprise_anomaly_and_layer0_unoverridable();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s32_jarvis_headless_sensors_and_reminders() {
        let s = s32_jarvis_headless_server_sensors_and_open_loop_reminders();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s33_thirty_person_crowd_threads_and_peer_answer() {
        let s = s33_thirty_person_crowd_threads_peer_answer_and_dyadic_silence();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s34_social_jepa_counterfactual_timing() {
        let s = s34_social_jepa_counterfactual_knows_when_to_shut_up_or_chime_in();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s35_swallows_stale_reply_when_crowd_moves_on() {
        let s = s35_swallows_stale_reply_when_crowd_moves_on_mid_thought();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s36_multiplatform_headless_persona_continuity() {
        let s = s36_multiplatform_headless_persona_continuity_without_qq();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s37_embodiment_hotswap_web_to_physical_robot() {
        let s = s37_embodiment_hotswap_from_web_room_to_physical_robot();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s38_unknown_physical_living_room_cold_start() {
        let s = s38_unknown_physical_living_room_zero_rules_cautious_cold_start();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s39_online_self_supervised_jepa_new_env_adaptation() {
        let s = s39_online_self_supervised_jepa_adapts_to_brand_new_environment();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s40_physical_approval_gate_and_owner_correction() {
        let s = s40_physical_high_consequence_approval_and_owner_correction_reset();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s41_open_action_continuous_jepa_training_and_fail_closed() {
        let s = s41_open_action_continuous_jepa_training_anticollapse_and_fail_closed();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s42_open_world_chooses_search_wave_or_silence() {
        let s = s42_open_world_chooses_search_wave_or_silence_beyond_talking();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s43_zero_shot_runtime_registered_affordance() {
        let s = s43_zero_shot_runtime_registered_affordance_without_code_change();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s44_online_adaptation_updates_open_action_jepa() {
        let s = s44_online_adaptation_updates_continuous_open_action_jepa();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s45_hopfield_associative_memory() {
        let s = s45_hopfield_associative_memory_recall_and_contrastive_training();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s46_dopamine_td_critic_and_curiosity() {
        let s = s46_dopamine_td_critic_value_separation_and_curiosity_drive();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s47_set_attention_and_neural_tool_router() {
        let s = s47_set_attention_focus_and_neural_tool_router_prefetch();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s48_sleep_consolidation_joint_evolution() {
        let s = s48_sleep_consolidation_jointly_evolves_neural_suite_with_gates();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s49_zero_hardcoded_channel_names() {
        let s = s49_zero_hardcoded_channel_names_via_neural_intent_head();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s50_bi_encoder_open_tool_router() {
        let s = s50_bi_encoder_open_tool_router_hotswaps_arbitrary_new_tools();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s51_language_agnostic_neural_atmosphere_head() {
        let s = s51_language_agnostic_neural_atmosphere_head_without_wordlists();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s52_open_router_sleep_consolidation() {
        let s = s52_memory_driven_affinity_and_ten_network_sleep_consolidation();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s53_neural_prosody_and_naturalness_control() {
        let s = s53_neural_prosody_and_naturalness_control_without_prompt_rules();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s54_dpo_preference_distillation() {
        let s = s54_dpo_preference_distillation_and_sleep_evolution();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s55_expression_gate_markdown_denoise_and_dpo_pair() {
        let s = s55_expression_gate_denoises_markdown_template_and_logs_dpo_pair();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s56_conformal_aci_and_epistemic_ensemble() {
        let s = s56_conformal_aci_and_epistemic_ensemble_escalation();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s57_fsrs_mem0_and_titans_memory() {
        let s = s57_fsrs_mem0_merge_and_titans_momentum_memory();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s58_homeostatic_learning_progress_and_expectile() {
        let s = s58_homeostatic_learning_progress_and_expectile_dopamine();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s59_third_party_mention_and_speaking_share() {
        let s = s59_third_party_mention_speaking_share_and_inner_thoughts();
        assert!(s.passed, "{}", s.detail);
    }

    #[test]
    fn regression_s60_meena_specificity_and_kto_export() {
        let s = s60_meena_specificity_anti_empty_shortcut_and_kto_export();
        assert!(s.passed, "{}", s.detail);
    }
}
