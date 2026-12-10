// SPDX-License-Identifier: GPL-3.0-only
//! P7 background loops on a synthetic clock. No chat logs, no network.
//! Postgres is used only when SURF_TEST_DATABASE_URL / DATABASE_URL is set
//! (SURF_REQUIRE_DB=1 turns a missing URL into a failure).

mod common;

use chrono::TimeZone;
use serde_json::json;
use std::collections::HashSet;
use surf::agent::{Completion, ProviderUsage, Scripted, ToolCall, run};
use surf::history::HistorySummary;
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::loops::{self, PurposeEnd, PurposeScan, ReminderEffect};
use surf::memory_card::append_memory_inbox_event;
use surf::memory_fold::flat_memory_paths;
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::purpose_engine::{self, create_purpose_state};
use surf::qq_port::{DeliverResult, MapPort};
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::slang::{self, ResearchSlang, apply_research};
use surf::social::new_conversation;
use surf::store::memory::InMemoryMemoryCardStore;
use surf::token_guard::DEFAULT_TZ;

fn at(day: u32, hour: u32, minute: u32) -> f64 {
    DEFAULT_TZ
        .with_ymd_and_hms(2026, 10, day, hour, minute, 0)
        .unwrap()
        .timestamp_millis() as f64
}

fn host() -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.owner_qq = "10001".into();
    cfg.self_user_id = "90000".into();
    cfg.rollout = RolloutStage::Full;
    cfg.background = true;
    cfg.deliver_outbound = true;
    cfg.instant_outbound = true;
    Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.0; 32])))
}

fn due_state(now: f64) -> Val {
    let mut state = create_purpose_state(now);
    state.set("nextFireAt", Val::Num(now - 1_000.0));
    state
}

fn seed_owner_chat(host: &mut Host, now: f64) {
    let mut st = new_conversation(&host.pack);
    let spoken = now - 31.0 * 60_000.0;
    st.set("lastIncomingAt", Val::Num(spoken));
    st.set(
        "recentMessages",
        Val::Arr(vec![
            Val::obj()
                .with("sender", "主人")
                .with("text", "面试怎么样了")
                .with("plain", "面试怎么样了")
                .with("time", spoken)
                .with("isOwner", true)
                .with("isSelf", false),
            Val::obj()
                .with("sender", "主人")
                .with("text", "周末有没有空")
                .with("plain", "周末有没有空")
                .with("time", spoken - 60_000.0)
                .with("isOwner", true)
                .with("isSelf", false),
        ]),
    );
    host.conversations.insert("private:10001".into(), st);
}

fn token(host: &Host, key: &str) -> String {
    host.conversations
        .get(key)
        .unwrap()
        .get("agentToken")
        .to_string_or_empty()
}

fn send_completion(key: &str, token: &str, text: &str) -> Completion {
    Completion {
        content: String::new(),
        tool_calls: vec![ToolCall {
            id: "s".into(),
            name: "qq_send_private_message".into(),
            arguments: json!({"key": key, "token": token, "userId": "10001", "message": text}),
        }],
        finish_reason: Some("tool_calls".into()),
        usage: Some(ProviderUsage {
            prompt_tokens: 20.0,
            completion_tokens: 4.0,
            cached_tokens: 0.0,
        }),
        model: "deepseek-flash".into(),
    }
}

#[test]
fn legacy_background_does_not_touch_purpose_state() {
    let mut host = host();
    host.cfg.background = false;
    host.purpose_state = due_state(at(24, 14, 0));
    let before = host.purpose_state.to_json_string();
    let scan = loops::scan_purpose(&mut host, &Val::Arr(vec![]), at(24, 14, 0), Some(true));
    assert_eq!(scan, PurposeScan::Off);
    assert_eq!(host.purpose_state.to_json_string(), before);
    assert!(loops::plan_greeting(&mut host, at(24, 9, 0)).is_none());
}

#[test]
fn purpose_skips_quiet_waiting_active_and_daily_max() {
    let now = at(24, 14, 0);
    let mut quiet = host();
    quiet.purpose_state = due_state(at(24, 3, 0));
    let scan = loops::scan_purpose(&mut quiet, &Val::Arr(vec![]), at(24, 3, 0), Some(true));
    match scan {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "quiet"),
        other => panic!("expected quiet skip, got {other:?}"),
    }
    assert_eq!(quiet.purpose_state.get("countToday").to_number(), 0.0);

    let mut waiting = host();
    let mut state = due_state(now);
    state.set("nextFireAt", Val::Num(now + 60.0 * 60_000.0));
    waiting.purpose_state = state;
    let scan = loops::scan_purpose(&mut waiting, &Val::Arr(vec![]), now, Some(true));
    match scan {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "waiting"),
        other => panic!("expected waiting, got {other:?}"),
    }

    let mut active = host();
    active.purpose_state = due_state(now);
    seed_owner_chat(&mut active, now);
    active
        .conversations
        .get_mut("private:10001")
        .unwrap()
        .set("lastIncomingAt", Val::Num(now - 5.0 * 60_000.0));
    let scan = loops::scan_purpose(&mut active, &Val::Arr(vec![]), now, Some(true));
    match scan {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "owner-active"),
        other => panic!("expected owner-active, got {other:?}"),
    }

    let mut full = host();
    let mut state = due_state(now);
    state.set("countToday", Val::Num(4.0));
    full.purpose_state = state;
    let scan = loops::scan_purpose(&mut full, &Val::Arr(vec![]), now, Some(true));
    match scan {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "daily-max"),
        other => panic!("expected daily-max, got {other:?}"),
    }
}

#[test]
fn fresh_purpose_state_waits_out_the_initial_delay() {
    let now = at(24, 14, 0);
    let mut host = host();
    let scan = loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true));
    match scan {
        PurposeScan::Skip {
            reason,
            next_fire_at,
        } => {
            assert_eq!(reason, "waiting");
            let delay = next_fire_at - now;
            assert!(
                (delay - 30.0 * 60_000.0).abs() < 1_000.0,
                "initial delay was {delay}"
            );
        }
        other => panic!("expected the 30 minute wait, got {other:?}"),
    }
    assert_eq!(host.purpose_state.get("countToday").to_number(), 0.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn purpose_fire_drains_then_the_gap_skips() {
    let now = at(24, 14, 0);
    let mut host = host();
    host.purpose_state = due_state(now);
    host.stickers = vec![
        Val::obj()
            .with("no", 1.0)
            .with("id", "st-1")
            .with("desc", "猫猫点头")
            .with("content", "猫猫点头")
            .with("emotion", "agree")
            .with("useCount", 1.0),
    ];
    seed_owner_chat(&mut host, now);
    let scan = loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true));
    let (key, prompt) = match scan {
        PurposeScan::Deliver { key, prompt } => (key, prompt),
        other => panic!("expected a purpose delivery, got {other:?}"),
    };
    assert_eq!(key, "private:10001");
    assert!(prompt.contains("主动找主人"));
    // 主动回合也要带表情库和「先想表情」；删掉 `purpose_sticker_block` 的追加 ⇒ 红。
    assert!(prompt.contains("【这一轮的表情包】"), "{prompt}");
    assert!(prompt.contains("猫猫点头"), "{prompt}");
    assert!(prompt.contains("【这一轮先想表情】"), "{prompt}");
    assert_eq!(host.purpose_state.get("countToday").to_number(), 1.0);
    assert_eq!(
        host.conversations
            .get(&key)
            .unwrap()
            .get("lastWakeReason")
            .as_str(),
        Some("purpose")
    );
    let tok = token(&host, &key);
    let mut port = MapPort {
        deliver: true,
        receipts: std::collections::VecDeque::from([DeliverResult::Sent {
            message_id: Some(11),
        }]),
        ..MapPort::default()
    };
    run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![send_completion(&key, &tok, "面试后来怎么样")],
        },
        &mut port,
        now,
        surf::agent::AgentOptions::default(),
    )
    .await
    .expect_done();
    let outcome = loops::settle_purpose(
        &mut host,
        now,
        PurposeEnd::Completed {
            text: String::new(),
        },
    );
    assert_eq!(outcome.as_deref(), Some("sent"));
    assert!(
        port.sent.iter().any(|item| matches!(
            item,
            surf::qq_port::Outbound::Text { text, .. } if text.contains("面试")
        )),
        "held send was not drained: {:?}",
        port.sent
    );
    // 这一条没人接：计数 +1，下一次间隔按 2 倍拉长。
    let streak = host
        .conversations
        .get(&key)
        .unwrap()
        .get("outreachUnanswered")
        .to_number();
    assert_eq!(streak, 1.0);
    let next = host.purpose_state.get("nextFireAt").to_number();
    assert!(
        next >= now + 300.0 * 60_000.0 - 1.0,
        "the unanswered gap should double, got {}",
        next - now
    );
    let again = loops::scan_purpose(&mut host, &Val::Arr(vec![]), now + 60_000.0, Some(true));
    match again {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "waiting"),
        other => panic!("gap should hold the next outreach, got {other:?}"),
    }
}

/// 连着三条主动私聊没人接，就不再主动开口；主人一开口才恢复。
/// 变异：去掉 `scan_purpose` 里的 `gate.blocked` 分支 ⇒ 第一条断言红。
#[test]
fn purpose_goes_silent_after_three_unanswered_outreach() {
    let now = at(24, 14, 0);
    let mut host = host();
    host.purpose_state = due_state(now);
    seed_owner_chat(&mut host, now);
    host.conversations
        .get_mut("private:10001")
        .unwrap()
        .set("outreachUnanswered", Val::Num(3.0));
    let scan = loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true));
    match scan {
        PurposeScan::Skip {
            reason,
            next_fire_at,
        } => {
            assert_eq!(reason, "owner-silent");
            assert!(next_fire_at >= now + 6.0 * 60.0 * 60_000.0 - 1.0);
            assert_eq!(
                host.purpose_state.get("lastSkip").get("reason").as_str(),
                Some("owner-silent"),
                "后台状态要能看出为什么没发"
            );
        }
        other => panic!("expected owner-silent, got {other:?}"),
    }

    // 还没到上限时照常；不能把退避做成「一条没回就永久静音」。
    host.conversations
        .get_mut("private:10001")
        .unwrap()
        .set("outreachUnanswered", Val::Num(2.0));
    host.purpose_state = due_state(now);
    let scan = loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true));
    assert!(
        matches!(scan, PurposeScan::Deliver { .. }),
        "two unanswered messages should still allow one more, got {scan:?}"
    );

    // 主人开口：计数清零，恢复。
    surf::outreach::note_owner_reply(host.conversations.get_mut("private:10001").unwrap(), now);
    host.purpose_run = Val::Null;
    let later = now + 3.0 * 60_000.0;
    host.purpose_state = due_state(later);
    let scan = loops::scan_purpose(&mut host, &Val::Arr(vec![]), later, Some(true));
    assert!(
        matches!(scan, PurposeScan::Deliver { .. }),
        "an owner reply should clear the backoff, got {scan:?}"
    );
}

/// 升级当晚就该生效：主人已经六天没回时，不要求她再发三条才收声。
/// 变异：去掉 `scan_purpose` 里的 `ensure_bootstrapped` ⇒ 这条会 Deliver，红。
#[test]
fn a_long_silence_is_bootstrapped_into_dormancy() {
    let now = at(24, 14, 0);
    let day = 24.0 * 60.0 * 60_000.0;
    let mut host = host();
    host.purpose_state = due_state(now);
    seed_owner_chat(&mut host, now);
    let st = host.conversations.get_mut("private:10001").unwrap();
    st.set("lastIncomingAt", Val::Num(now - 6.0 * day));
    st.set(
        "recentMessages",
        Val::Arr(vec![
            Val::obj()
                .with("isSelf", true)
                .with("text", "云深，早上好。")
                .with("time", now - 2.0 * day),
            Val::obj()
                .with("isSelf", true)
                .with("text", "给自己排了一件事。")
                .with("time", now - day),
            Val::obj()
                .with("isSelf", true)
                .with("text", "云深，晚上好。")
                .with("time", now - 3.0 * 60.0 * 60_000.0),
        ]),
    );
    let scan = loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true));
    match scan {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "owner-silent"),
        other => panic!("six days of silence should already be dormant, got {other:?}"),
    }
}

/// 主动回合结束后只在这条会话上记一次；他把话接走了就不算「没人理」。
/// 变异：把 `note_outreach_after_turn` 里的 lastIncomingAt 判断去掉 ⇒ 第二条断言红。
#[test]
fn an_outreach_turn_counts_only_after_silence() {
    let now = at(24, 14, 0);
    let day = 24.0 * 60.0 * 60_000.0;
    let mut host = host();
    seed_owner_chat(&mut host, now);
    let key = "private:10001";
    let st = host.conversations.get_mut(key).unwrap();
    st.set("lastIncomingAt", Val::Num(now - day));
    st.set(
        "recentMessages",
        Val::Arr(vec![
            Val::obj()
                .with("isSelf", true)
                .with("text", "云深，下午好。")
                .with("time", now),
        ]),
    );
    assert!(loops::note_outreach_after_turn(
        &mut host,
        key,
        now - 1_000.0,
        now
    ));
    let streak = host
        .conversations
        .get(key)
        .unwrap()
        .get("outreachUnanswered")
        .to_number();
    assert_eq!(streak, 1.0);

    // 这一轮里主人刚说过话：那是接话，不算主动开口。
    let st = host.conversations.get_mut(key).unwrap();
    st.set("lastIncomingAt", Val::Num(now + 1.0));
    assert!(!loops::note_outreach_after_turn(
        &mut host,
        key,
        now - 1_000.0,
        now + 2.0
    ));
}

/// 早安也走同一个闸门，不能拿定时问候去追沉默。
/// 变异：删掉 `plan_greeting` 里的 `gate.blocked` 检查 ⇒ 第一条断言红。
#[test]
fn greeting_stays_off_after_three_unanswered_outreach() {
    let now = at(24, 9, 0);
    let mut host = host();
    host.cfg.greetings_enabled = true;
    seed_owner_chat(&mut host, now);
    host.conversations
        .get_mut("private:10001")
        .unwrap()
        .set("outreachUnanswered", Val::Num(3.0));
    assert!(loops::plan_greeting(&mut host, now).is_none());

    host.conversations
        .get_mut("private:10001")
        .unwrap()
        .set("outreachUnanswered", Val::Num(2.0));
    assert!(loops::plan_greeting(&mut host, now).is_some());
}

fn reminder_plan(id: &str, key: &str, text: &str, due: f64) -> Val {
    Val::obj()
        .with("id", id)
        .with("key", key)
        .with("source", "self")
        .with("kind", "reminder")
        .with("title", "提醒")
        .with("goal", text)
        .with("doneWhen", "")
        .with("verify", "")
        .with("dueAt", due)
        .with("repeatKind", "none")
        .with("repeatHhmm", "")
        .with("status", "planned")
        .with("attempts", 0.0)
        .with("lastError", "")
        .with("lastResult", "")
        .with("createdAt", due)
        .with("updatedAt", due)
        .with("startedAt", 0.0)
        .with("finishedAt", 0.0)
}

#[tokio::test(flavor = "multi_thread")]
async fn due_reminder_fires_and_a_disallowed_one_is_cancelled() {
    let now = at(24, 14, 0);
    let mut host = host();
    // 后台循环先载入会话，提醒才会发；没载入时提醒会挂起而不是新建空白状态。
    host.conversations
        .insert("private:10001".into(), new_conversation(&host.pack));
    // 黑名单命中的会话不能发提醒；空名单里 group:99 是能说话的。
    host.cfg.deny_groups = vec!["99".into()];
    host.plans = vec![
        reminder_plan("later", "private:10001", "还没到", now + 60_000.0),
        reminder_plan("due", "private:10001", "记得面试", now - 1_000.0),
        reminder_plan("nope", "group:99", "在黑名单里", now - 1_000.0),
    ];
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let first = loops::fire_due_reminder(&mut host, &mut port, now)
        .await
        .expect("a due reminder");
    assert_eq!(
        first,
        ReminderEffect::Fired {
            id: "due".into(),
            key: "private:10001".into(),
        }
    );
    assert!(port.sent.iter().any(|item| matches!(
        item,
        surf::qq_port::Outbound::Text { text, .. } if text == "记得面试"
    )));
    let second = loops::fire_due_reminder(&mut host, &mut port, now)
        .await
        .expect("the disallowed reminder");
    assert_eq!(
        second,
        ReminderEffect::Cancelled {
            id: "nope".into(),
            reason: "not-allowed".into(),
        }
    );
    assert!(
        loops::fire_due_reminder(&mut host, &mut port, now)
            .await
            .is_none()
    );
    let later = host
        .plans
        .iter()
        .find(|row| row.get("id").as_str() == Some("later"))
        .unwrap();
    assert_eq!(later.get("status").as_str(), Some("planned"));
    let fired = host
        .plans
        .iter()
        .find(|row| row.get("id").as_str() == Some("due"))
        .unwrap();
    assert_eq!(fired.get("status").as_str(), Some("done"));

    host.cfg.background = false;
    host.plans.push(reminder_plan(
        "legacy",
        "private:10001",
        "不该发",
        now - 1.0,
    ));
    assert!(
        loops::fire_due_reminder(&mut host, &mut port, now)
            .await
            .is_none()
    );
}

#[test]
fn slang_pass_writes_candidates_and_does_not_confirm() {
    let now = at(24, 14, 0);
    let mut host = host();
    let mut window = Vec::new();
    for i in 0..9 {
        slang::feed_slang_window(&mut window, "甲", &format!("随便说{i}"), now + i as f64);
    }
    host.conversations.insert(
        "group:42".into(),
        new_conversation(&host.pack).with("slangWindow", Val::Arr(window.clone())),
    );
    let early = loops::slang_pass(
        &mut host,
        &[("group:42", Some("[{\"content\":\"yyds\"}]"))],
        now,
    );
    assert!(early.is_empty(), "nine lines are under the minimum");
    slang::feed_slang_window(&mut window, "甲", "这个真是 yyds", now + 9.0);
    host.conversations
        .get_mut("group:42")
        .unwrap()
        .set("slangWindow", Val::Arr(window));
    host.slang_entries.push(
        Val::obj()
            .with("id", "keep")
            .with("content", "栓Q")
            .with("meaning", "谢谢")
            .with("status", "confirmed")
            .with("count", 2.0),
    );
    let reports = loops::slang_pass(
        &mut host,
        &[(
            "group:42",
            Some(r#"[{"content":"yyds","source_id":"1","meaning":"永远的神","confirmed":true}]"#),
        )],
        now,
    );
    assert_eq!(reports.len(), 1);
    assert!(reports[0].applied);
    assert_eq!(reports[0].added, 1);
    let yyds = host
        .slang_entries
        .iter()
        .find(|entry| entry.get("content").as_str() == Some("yyds"))
        .expect("candidate");
    assert_eq!(yyds.get("status").as_str(), Some("candidate"));
    assert!(yyds.get("meaning").to_string_or_empty().is_empty());
    let kept = host
        .slang_entries
        .iter()
        .find(|entry| entry.get("content").as_str() == Some("栓Q"))
        .unwrap();
    assert_eq!(kept.get("status").as_str(), Some("confirmed"));
    let block = slang::build_slang_context(&host.slang_entries, 8.0);
    assert!(!block.contains("yyds"));
    assert!(block.contains("栓Q"));
    let research = [ResearchSlang {
        content: "yyds".into(),
        meaning: "永远的神".into(),
        usage: String::new(),
        example: String::new(),
        risk: String::new(),
        sources: Vec::new(),
        confirmed: true,
    }];
    assert_eq!(
        apply_research(&mut host.slang_entries, &research, false, now),
        0
    );
    assert!(
        host.slang_entries
            .iter()
            .find(|entry| entry.get("content").as_str() == Some("yyds"))
            .unwrap()
            .get("meaning")
            .to_string_or_empty()
            .is_empty()
    );
    let again = loops::slang_pass(
        &mut host,
        &[("group:42", Some(r#"[{"content":"xswl"}]"#))],
        now + 1_000.0,
    );
    assert!(
        again.iter().all(|report| !report.applied),
        "cooldown must hold: {again:?}"
    );
}

#[test]
fn greetings_stay_off_unless_the_flag_is_set() {
    let now = at(24, 9, 0);
    let mut host = host();
    assert!(loops::plan_greeting(&mut host, now).is_none());
    // 早安的回合会 flush 会话，所以它只在会话载入后才规划；空白状态绝不在这里造。
    host.conversations
        .insert("private:10001".into(), new_conversation(&host.pack));
    host.cfg.greetings_enabled = true;
    let greeting = loops::plan_greeting(&mut host, now).expect("flag turns greetings on");
    assert_eq!(greeting.key, "private:10001");
    assert!(greeting.prompt.contains("qq_send_private_message"));
    assert!(greeting.catch_up);
}

/// 重启后 host 的会话表是空的。早安回合结束会 flush，所以规划前必须已经
/// 从 Postgres 载入；没载入就只能不规划，绝不能新建一个空白状态。
///
/// 变异：在 `plan_greeting` 里恢复 `ensure_conversation(host, &key)` 的创建 ⇒ 红。
#[test]
fn greeting_does_not_create_a_blank_conversation() {
    let now = at(24, 9, 0);
    let mut host = host();
    host.cfg.greetings_enabled = true;
    assert!(
        loops::plan_greeting(&mut host, now).is_none(),
        "没有被适配器载入的会话时，早安不能凭空造一个"
    );
    assert!(
        !host.conversations.contains_key("private:10001"),
        "更不能把空白会话留在内存里——下一轮 flush 会覆盖库里的历史"
    );
}

/// 目的回合同样会 flush；没载入的会话只能跳过，不能新建。
///
/// 变异：在 `scan_purpose` 里恢复 `ensure_conversation(host, &key)` 的创建 ⇒ 红。
#[test]
fn purpose_does_not_create_a_blank_conversation() {
    let now = at(24, 14, 0);
    let mut host = host();
    host.purpose_state = due_state(now);
    match loops::scan_purpose(&mut host, &Val::Arr(vec![]), now, Some(true)) {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "conversation-not-loaded"),
        other => panic!("expected conversation-not-loaded, got {other:?}"),
    }
    assert!(!host.conversations.contains_key("private:10001"));
}

/// 提醒的目标会话没载入时挂起（下一轮再试），不能新建空白状态。
///
/// 变异：`fire_due_reminder` 里改成新建会话而不是挂起 ⇒ 红。
#[tokio::test(flavor = "multi_thread")]
async fn a_reminder_waits_for_its_conversation_instead_of_creating_one() {
    let now = at(24, 14, 0);
    let mut host = host();
    host.plans = vec![reminder_plan(
        "due",
        "private:10001",
        "记得面试",
        now - 1_000.0,
    )];
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let effect = loops::fire_due_reminder(&mut host, &mut port, now).await;
    match effect {
        Some(ReminderEffect::LeftPending { reason, .. }) => {
            assert_eq!(reason, "conversation-not-loaded");
        }
        other => panic!("expected a parked reminder, got {other:?}"),
    }
    assert!(!host.conversations.contains_key("private:10001"));
    assert_eq!(host.plans[0].get("status").as_str(), Some("planned"));
    assert!(port.sent.is_empty());
}

#[test]
fn history_catchup_stores_ambient_lines_without_waking() {
    let now = 1_800_000_000_000.0;
    let mut host = host();
    let mut st = new_conversation(&host.pack);
    st.set("bootstrapSent", Val::Bool(true));
    st.set("lastIncomingAt", Val::Num(now - 3_600_000.0));
    st.set(
        "recentMessages",
        Val::Arr(vec![
            Val::obj()
                .with("messageId", "seen")
                .with("time", now - 3_500_000.0)
                .with("text", "旧的"),
        ]),
    );
    host.conversations.insert("group:42".into(), st);
    let raw = Val::obj().with(
        "messages",
        Val::Arr(vec![
            Val::obj()
                .with("message_id", "seen")
                .with("time", now - 3_500_000.0)
                .with("user_id", "10002")
                .with("sender", Val::obj().with("nickname", "甲"))
                .with(
                    "message",
                    Val::Arr(vec![
                        Val::obj()
                            .with("type", "text")
                            .with("data", Val::obj().with("text", "旧的")),
                    ]),
                ),
            Val::obj()
                .with("message_id", "new")
                .with("time", now - 20_000.0)
                .with("user_id", "10002")
                .with("sender", Val::obj().with("nickname", "甲"))
                .with(
                    "message",
                    Val::Arr(vec![
                        Val::obj()
                            .with("type", "text")
                            .with("data", Val::obj().with("text", "刚到的一句")),
                    ]),
                ),
            Val::obj()
                .with("message_id", "self")
                .with("time", now - 10_000.0)
                .with("user_id", "90000")
                .with("sender", Val::obj().with("nickname", "芸汐"))
                .with(
                    "message",
                    Val::Arr(vec![
                        Val::obj()
                            .with("type", "text")
                            .with("data", Val::obj().with("text", "我自己说过")),
                    ]),
                ),
        ]),
    );
    let watermark = now - 3_600_000.0;
    let applied =
        loops::apply_history(&mut host, "group:42", &raw, watermark, now, &HashSet::new());
    assert_eq!(
        applied.summary,
        HistorySummary {
            incoming: 1.0,
            self_count: 1.0,
            total: 2.0,
        }
    );
    assert!(applied.batch_wait_ms.is_none());
    let st = host.conversations.get("group:42").unwrap();
    let unread = st.get("unread").as_array().unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].get("messageId").as_str(), Some("new"));
    assert!(unread[0].get("history").is_true());
    assert!(
        st.get("recentMessages")
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message.get("messageId").as_str() == Some("self")
                && message.get("isSelf").is_true())
    );
}

#[test]
fn history_marks_self_messages_not_sent_by_this_bot_as_unverified() {
    let now = 1_800_000_000_000.0;
    let mut host = host();
    let mut st = new_conversation(&host.pack);
    st.set("bootstrapSent", Val::Bool(true));
    host.conversations.insert("group:42".into(), st);
    let raw = Val::obj().with(
        "messages",
        Val::Arr(vec![
            Val::obj()
                .with("message_id", "known")
                .with("time", (now - 20_000.0) / 1000.0)
                .with("user_id", "90000")
                .with("sender", Val::obj().with("nickname", "芸汐"))
                .with(
                    "message",
                    Val::Arr(vec![
                        Val::obj()
                            .with("type", "text")
                            .with("data", Val::obj().with("text", "这个 bot 发的")),
                    ]),
                ),
            Val::obj()
                .with("message_id", "unknown")
                .with("time", (now - 10_000.0) / 1000.0)
                .with("user_id", "90000")
                .with("sender", Val::obj().with("nickname", "芸汐"))
                .with(
                    "message",
                    Val::Arr(vec![
                        Val::obj()
                            .with("type", "text")
                            .with("data", Val::obj().with("text", "别处登录这个号发的")),
                    ]),
                ),
        ]),
    );
    let sent = HashSet::from(["known".to_string()]);
    loops::apply_history(&mut host, "group:42", &raw, now - 3_600_000.0, now, &sent);
    let recent = host
        .conversations
        .get("group:42")
        .unwrap()
        .get("recentMessages")
        .as_array()
        .unwrap();
    let known = recent
        .iter()
        .find(|m| m.get("messageId").as_str() == Some("known"))
        .unwrap();
    assert_eq!(known.get("sender").as_str(), Some("我"));
    assert_eq!(known.get("origin").as_str(), Some("bot"));
    assert!(!known.get("identityUncertain").is_true());
    let unknown = recent
        .iter()
        .find(|m| m.get("messageId").as_str() == Some("unknown"))
        .unwrap();
    assert_eq!(unknown.get("sender").as_str(), Some("我"));
    assert_eq!(unknown.get("origin").as_str(), Some("self_unverified"));
    assert!(unknown.get("identityUncertain").is_true());
    assert!(unknown.get("isSelf").is_true());
}

#[test]
fn history_catchup_arms_a_wake_when_the_missed_line_calls_her() {
    let now = 1_800_000_000_000.0;
    let mut host = host();
    let mut st = new_conversation(&host.pack);
    st.set("bootstrapSent", Val::Bool(true));
    host.conversations.insert("group:42".into(), st);
    let raw = Val::obj().with(
        "messages",
        Val::Arr(vec![
            Val::obj()
                .with("message_id", "named")
                .with("time", (now - 20_000.0) / 1000.0)
                .with("user_id", "10002")
                .with("sender", Val::obj().with("nickname", "甲"))
                .with(
                    "message",
                    Val::Arr(vec![
                        Val::obj()
                            .with("type", "text")
                            .with("data", Val::obj().with("text", "芸汐在吗")),
                    ]),
                ),
        ]),
    );
    let applied = loops::apply_history(
        &mut host,
        "group:42",
        &raw,
        now - 3_600_000.0,
        now,
        &HashSet::new(),
    );
    assert!(applied.batch_wait_ms.unwrap() >= 1_000.0);
    let unread = host
        .conversations
        .get("group:42")
        .unwrap()
        .get("unread")
        .as_array()
        .unwrap();
    assert_eq!(unread[0].get("messageId").as_str(), Some("named"));
    assert_eq!(unread[0].get("plain").as_str(), Some("芸汐在吗"));
}

#[test]
fn memory_maintain_runs_on_its_interval_and_not_sooner() {
    let now = at(24, 14, 0);
    let mut host = host();
    let mut store = InMemoryMemoryCardStore::new();
    let paths = flat_memory_paths();
    append_memory_inbox_event(
        &mut store,
        &paths,
        &Val::obj()
            .with("kind", "private")
            .with("sender", "主人")
            .with("senderId", "10001")
            .with("isOwner", true)
            .with("private", true)
            .with("text", "今天也最喜欢角色了"),
        1_000_000.0,
        now,
    );
    assert!(loops::maintain_memory_if_due(&mut host, &mut store, now));
    assert!(
        host.memory_prompt.contains("角色") || store.text("memory-card-prompt-qq.md").is_some()
    );
    assert!(!loops::maintain_memory_if_due(
        &mut host,
        &mut store,
        now + 60_000.0
    ));
    assert!(loops::maintain_memory_if_due(
        &mut host,
        &mut store,
        now + loops::MEMORY_MAINTAIN_INTERVAL_MS + 1.0
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_records_a_fired_reminder_and_a_purpose_skip() {
    let Some(db) = common::test_db("p7").await else {
        return;
    };
    let mut session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.0; 8])),
    )
    .await
    .expect("open");
    session.host.cfg.owner_qq = "10001".into();
    session.host.cfg.rollout = RolloutStage::Full;
    session.host.cfg.background = true;
    session.host.cfg.deliver_outbound = true;
    session.host.cfg.instant_outbound = true;
    let now = at(24, 3, 0);
    session.host.purpose_state = due_state(now);
    let scan = loops::scan_purpose(&mut session.host, &Val::Arr(vec![]), now, Some(true));
    match scan {
        PurposeScan::Skip { reason, .. } => assert_eq!(reason, "quiet"),
        other => panic!("expected quiet, got {other:?}"),
    }
    session.save_background().await.expect("purpose");
    let reason: String = sqlx_core::query_scalar::query_scalar(
        "SELECT state->'lastSkip'->>'reason' FROM surf_purpose_state WHERE character_id = $1",
    )
    .bind(&session.host.cfg.character_id)
    .fetch_one(session.pool())
    .await
    .expect("purpose row");
    assert_eq!(reason, "quiet");

    session.host.plans.push(reminder_plan(
        "rem-1",
        "private:10001",
        "记得面试",
        now - 1_000.0,
    ));
    session.host.plans_dirty = true;
    session
        .save_background()
        .await
        .expect("insert reminder plan");
    // 生产路径里 `hydrate_background_conversations` 已经载入目标会话；提醒本身
    // 不再新建空白状态，所以这里显式补上这一步。
    assert!(
        session
            .ensure_conversation_loaded("private:10001", now)
            .await
    );
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let effect = loops::fire_due_reminder(&mut session.host, &mut port, now)
        .await
        .expect("due");
    assert!(matches!(effect, ReminderEffect::Fired { .. }));
    session.save_background().await.expect("fired");
    let status: String =
        sqlx_core::query_scalar::query_scalar("SELECT status FROM surf_plans WHERE id = 'rem-1'")
            .fetch_one(session.pool())
            .await
            .expect("status");
    assert_eq!(status, "done");
    db.drop_schema().await;
}

#[test]
fn purpose_engine_thresholds_match_the_ported_defaults() {
    let config = purpose_engine::default_purpose_config();
    assert_eq!(config.get("gapMinMs").to_number(), 150.0 * 60_000.0);
    assert_eq!(config.get("gapMaxMs").to_number(), 300.0 * 60_000.0);
    assert_eq!(config.get("initialDelayMinMs").to_number(), 30.0 * 60_000.0);
    assert_eq!(config.get("dailyMax").to_number(), 4.0);
    assert_eq!(config.get("quietStart").as_str(), Some("23:30"));
    assert_eq!(config.get("quietEnd").as_str(), Some("08:30"));
    assert_eq!(config.get("idleThresholdMs").to_number(), 30.0 * 60_000.0);
    assert_eq!(loops::PURPOSE_TICK_MS, 60_000.0);
    assert_eq!(loops::PURPOSE_RECEIPT_MS, 20.0 * 60.0 * 1000.0);
}
