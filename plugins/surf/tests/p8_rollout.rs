// SPDX-License-Identifier: GPL-3.0-only
//! P8 stage gates and the legacy kill switch. Synthetic ids only.

use chrono::TimeZone;
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::loops::{self, PurposeScan};
use surf::persona::RolePack;
use surf::purpose_engine::create_purpose_state;
use surf::qq_port::MapPort;
use surf::rng::SeqRng;
use surf::rollout::{RolloutConfig, RolloutStage};
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::slang;
use surf::social::new_conversation;
use surf::store::memory::InMemoryMemoryCardStore;
use surf::token_guard::DEFAULT_TZ;

fn at(hour: u32, minute: u32) -> f64 {
    DEFAULT_TZ
        .with_ymd_and_hms(2026, 10, 24, hour, minute, 0)
        .unwrap()
        .timestamp_millis() as f64
}

fn opened(stage: RolloutStage) -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.owner_qq = "10001".into();
    cfg.self_user_id = "90000".into();
    cfg.rollout = stage;
    cfg.background = true;
    cfg.pilot_group = Some(42);
    Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.0; 8])))
}

fn message(kind: Kind, id: i64, user: i64, text: &str) -> InboundMessage {
    InboundMessage {
        kind,
        conversation_id: id,
        user_id: user,
        self_id: 90000,
        message_id: 0,
        display_name: "甲".into(),
        plain: text.into(),
        segments: Val::Arr(vec![]),
        is_owner: user == 10001,
        quote_target_is_self: false,
        sender_blocked: false,
    }
}

fn decision(host: &mut Host, msg: &InboundMessage) -> Decision {
    let mut store = InMemoryMemoryCardStore::new();
    host.handle_message(msg, &mut store, at(14, 0)).decision
}

#[test]
fn stage_off_is_closed_and_full_opens() {
    let cfg = RolloutConfig::default();
    assert_eq!(cfg.stage(), RolloutStage::Off);
    assert!(!cfg.tick_open());
    let full: RolloutConfig = toml::from_str("stage = \"full\"\n").unwrap();
    assert!(full.tick_open());
    assert!(toml::from_str::<RolloutConfig>("stage = \"nope\"\n").is_err());
}

#[test]
fn stage_off_stops_background_without_writing_or_sending() {
    let now = at(14, 0);
    let mut host = opened(RolloutStage::Off);
    host.purpose_state = {
        let mut state = create_purpose_state(now);
        state.set("nextFireAt", Val::Num(now - 1_000.0));
        state
    };
    let before = host.purpose_state.to_json_string();
    assert_eq!(
        loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true)),
        PurposeScan::Off
    );
    assert_eq!(host.purpose_state.to_json_string(), before);
    assert!(loops::plan_greeting(&mut host, at(9, 0)).is_none());
    assert!(loops::plan_history(&mut host, now).is_empty());
    host.plans.push(
        Val::obj()
            .with("id", "due")
            .with("key", "private:10001")
            .with("source", "self")
            .with("kind", "reminder")
            .with("title", "提醒")
            .with("goal", "不该发")
            .with("doneWhen", "")
            .with("verify", "")
            .with("dueAt", now - 1.0)
            .with("repeatKind", "none")
            .with("repeatHhmm", "")
            .with("status", "planned")
            .with("attempts", 0.0)
            .with("lastError", "")
            .with("lastResult", "")
            .with("createdAt", now)
            .with("updatedAt", now)
            .with("startedAt", 0.0)
            .with("finishedAt", 0.0),
    );
    let mut port = MapPort::default();
    let fired = tokio_fire(&mut host, &mut port, now);
    assert!(fired.is_none());
    assert!(port.sent.is_empty());
    assert_eq!(host.plans[0].get("status").as_str(), Some("planned"));
}

fn tokio_fire(
    host: &mut Host,
    port: &mut MapPort,
    now: f64,
) -> Option<surf::loops::ReminderEffect> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(loops::fire_due_reminder(host, port, now))
}

#[test]
fn owner_stage_admits_only_the_owner_private_chat() {
    let mut host = opened(RolloutStage::Owner);
    let owner = decision(&mut host, &message(Kind::Private, 10001, 10001, "在吗"));
    assert!(matches!(owner, Decision::Wake { .. }), "{owner:?}");
    assert_eq!(
        decision(&mut host, &message(Kind::Private, 10002, 10002, "在吗")),
        Decision::Drop { reason: "rollout" }
    );
    assert_eq!(
        decision(&mut host, &message(Kind::Group, 42, 10002, "芸汐在吗")),
        Decision::Drop { reason: "rollout" }
    );
    assert!(!host.conversations.contains_key("group:42"));
    let mut seeded = new_conversation(&host.pack);
    seeded.set("bootstrapSent", Val::Bool(true));
    host.conversations.insert("group:99".into(), seeded);
    let jobs = loops::plan_history(&mut host, at(14, 0));
    assert!(
        jobs.iter().all(|job| job.key == "private:10001"),
        "{jobs:?}"
    );
    assert!(!jobs.iter().any(|job| job.key.starts_with("group:")));
}

#[test]
fn group_stage_admits_the_pilot_unless_it_is_blocked() {
    let mut host = opened(RolloutStage::Group);
    let pilot = decision(&mut host, &message(Kind::Group, 42, 10002, "芸汐在吗"));
    assert!(matches!(pilot, Decision::Wake { .. }), "{pilot:?}");
    assert_eq!(
        decision(&mut host, &message(Kind::Group, 99, 10002, "芸汐在吗")),
        Decision::Drop { reason: "rollout" }
    );
    let owner = decision(&mut host, &message(Kind::Private, 10001, 10001, "在吗"));
    assert!(matches!(owner, Decision::Wake { .. }), "{owner:?}");

    // 灰度只开 pilot_group；但黑名单同样能把它关掉。
    let mut blocked = opened(RolloutStage::Group);
    blocked.cfg.deny_groups = vec!["42".into()];
    assert_eq!(
        decision(&mut blocked, &message(Kind::Group, 42, 10002, "芸汐在吗")),
        Decision::Drop { reason: "blocked" }
    );
    assert!(blocked.conversations.is_empty());
}

/// 黑名单是排除法：**空名单 = 所有人都能说话**。这条是整套机制的分水岭，
/// 把 `blocked` 改回"不在 allow 里就拒"（白名单语义）这条必红。
/// 变异：让 `blocked` 在名单为空时返回 true，第一条断言变 `blocked`。
#[test]
fn full_stage_admits_everyone_not_blocked_and_still_honors_closed_agent() {
    let mut host = opened(RolloutStage::Full);
    let any_group = decision(&mut host, &message(Kind::Group, 7, 10002, "芸汐在吗"));
    assert!(matches!(any_group, Decision::Wake { .. }), "{any_group:?}");
    let stranger = decision(&mut host, &message(Kind::Private, 30003, 30003, "你好"));
    assert!(matches!(stranger, Decision::Wake { .. }), "{stranger:?}");

    // 命中的群与私聊各自被挡；群黑名单不该误伤同一个号的私聊，反之亦然。
    host.cfg.deny_groups = vec!["7".into()];
    assert_eq!(
        decision(&mut host, &message(Kind::Group, 7, 10002, "芸汐在吗")),
        Decision::Drop { reason: "blocked" }
    );
    host.cfg.deny_private = vec!["30003".into()];
    assert_eq!(
        decision(&mut host, &message(Kind::Private, 30003, 30003, "你好")),
        Decision::Drop { reason: "blocked" }
    );
    assert!(
        matches!(
            decision(&mut host, &message(Kind::Private, 30004, 30004, "你好")),
            Decision::Wake { .. }
        ),
        "没被拉黑的私聊仍要放行"
    );

    let mut closed = opened(RolloutStage::Full);
    closed.cfg.current_mode = "closed-agent".into();
    assert_eq!(
        decision(&mut closed, &message(Kind::Group, 42, 10002, "芸汐在吗")),
        Decision::Drop {
            reason: "closed-agent"
        }
    );
    let owner = decision(&mut closed, &message(Kind::Private, 10001, 10001, "在吗"));
    assert!(matches!(owner, Decision::Wake { .. }), "{owner:?}");
    assert!(
        closed
            .audits
            .iter()
            .any(|(stream, _)| *stream == "owner-audit")
    );
}

#[test]
fn loop_toggles_stay_independent_of_the_stage() {
    let now = at(14, 0);
    let mut host = opened(RolloutStage::Full);
    host.purpose_state = {
        let mut state = create_purpose_state(now);
        state.set("nextFireAt", Val::Num(now - 1_000.0));
        state
    };
    let before = host.purpose_state.to_json_string();
    host.cfg.purpose_enabled = false;
    match loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true)) {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "disabled"),
        other => panic!("purpose toggle should skip, got {other:?}"),
    }
    assert_eq!(host.purpose_state.to_json_string(), before);

    host.cfg.history_enabled = false;
    let mut seeded = new_conversation(&host.pack);
    seeded.set("bootstrapSent", Val::Bool(true));
    host.conversations.insert("group:42".into(), seeded);
    assert!(loops::plan_history(&mut host, now).is_empty());

    host.cfg.greetings_enabled = false;
    assert!(loops::plan_greeting(&mut host, at(9, 0)).is_none());
    // `plan_greeting` 只在会话已从 Postgres 载入后规划；后台 tick 负责先载入。
    host.conversations
        .insert("private:10001".into(), new_conversation(&host.pack));
    host.cfg.greetings_enabled = true;
    assert!(loops::plan_greeting(&mut host, at(9, 0)).is_some());

    host.cfg.slang_auto_apply = false;
    feed_slang(&mut host, now);
    let quiet = loops::slang_pass(
        &mut host,
        &[(
            "group:42",
            Some(r#"[{"content":"yyds","meaning":"永远的神","confirmed":true}]"#),
        )],
        now,
    );
    assert_eq!(quiet.len(), 1);
    assert!(meaning_of(&host, "yyds").is_empty());

    host.cfg.slang_auto_apply = true;
    host.slang_extract_at.clear();
    feed_slang(&mut host, now + 10.0);
    let applied = loops::slang_pass(
        &mut host,
        &[(
            "group:42",
            Some(r#"[{"content":"yyds","meaning":"永远的神","confirmed":true}]"#),
        )],
        now + 10.0,
    );
    assert_eq!(applied.len(), 1);
    assert_eq!(meaning_of(&host, "yyds"), "永远的神");
    assert_eq!(status_of(&host, "yyds"), "candidate");
}

fn feed_slang(host: &mut Host, now: f64) {
    let mut window = Vec::new();
    for index in 0..10 {
        slang::feed_slang_window(
            &mut window,
            "甲",
            &format!("随便说{index}"),
            now + index as f64,
        );
    }
    let conversation = host
        .conversations
        .entry("group:42".into())
        .or_insert_with(|| new_conversation(&host.pack));
    conversation.set("slangWindow", Val::Arr(window));
}

fn meaning_of(host: &Host, content: &str) -> String {
    host.slang_entries
        .iter()
        .find(|entry| entry.get("content").as_str() == Some(content))
        .map(|entry| entry.get("meaning").to_string_or_empty())
        .unwrap_or_default()
}

fn status_of(host: &Host, content: &str) -> String {
    host.slang_entries
        .iter()
        .find(|entry| entry.get("content").as_str() == Some(content))
        .map(|entry| entry.get("status").to_string_or_empty())
        .unwrap_or_default()
}

#[test]
fn apply_does_not_rewrite_the_stored_mode() {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.current_mode = "closed-agent".into();
    let rollout: RolloutConfig = toml::from_str(
        "stage = \"group\"\npilot_group = 7\npurpose_enabled = false\ngreetings_enabled = true\nhistory_enabled = false\nslang_auto_apply = true\n",
    )
    .unwrap();
    cfg.apply_rollout(&rollout);
    assert_eq!(cfg.current_mode, "closed-agent");
    assert_eq!(cfg.rollout, RolloutStage::Group);
    assert_eq!(cfg.pilot_group, Some(7));
    assert!(!cfg.purpose_enabled);
    assert!(cfg.greetings_enabled);
    assert!(!cfg.history_enabled);
    assert!(cfg.slang_auto_apply);
    assert!(!rollout.claims_group(8));
    assert!(rollout.claims_group(7));
    assert!(rollout.validate().is_ok());
    let negative: RolloutConfig = toml::from_str("pilot_group = -1\n").unwrap();
    assert!(negative.validate().is_err());
}
