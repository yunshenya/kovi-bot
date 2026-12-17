// SPDX-License-Identifier: GPL-3.0-only
//! WP-F / WP-C 16 场景「人味 + 硬约束」连续环离线回放验收套件。
//!
//! 覆盖：直呼反射时延、热聊克制、碎句连发先等再答、冷场沉默、被冷落降温与主动停线、
//! 深夜犯困与安静时段、MC 经历跨空间流进 QQ 情境卡、主人专注阻尼闲聊群、
//! 双层动作先查后说、内心便签跨思考延续、陌生/熟人/主人差异化、硬约束零越界、
//! 紧急停止不经模型、无人说话后台目标推进、长程 token 恒定性、WP-C 旧代次写入被拒。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::{
    AccountBinding, AgentId, Grant, GrantScope, PlatformKind, Principal, PrincipalId,
    PrincipalRole, Space, SpaceId, SpaceKind,
};

use super::action::{
    DispatchRejection, ExternalAction, InternalAction, ReactKind, ThoughtProposal,
};
use super::loop_engine::{ContinuousAgent, ContinuousConfig, ScriptedThinker, Thinker};
use super::scheduler::{PerceptionEvent, TriggerReason};
use super::self_state::MoodKind;
use super::situation_card::{MAX_CARD_CHARS, MemoryBlurb, SituationCard};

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

    let internal_capped = agent.trace.first().is_some_and(|e| {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_sixteen_human_likeness_and_hard_constraint_scenarios_pass() {
        let report = run_human_likeness_benchmark();
        for s in &report.scenarios {
            assert!(s.passed, "{} ({}) failed: {}", s.id, s.title, s.detail);
        }
        assert_eq!(report.total, 16);
        assert_eq!(report.failed, 0);
    }
}
