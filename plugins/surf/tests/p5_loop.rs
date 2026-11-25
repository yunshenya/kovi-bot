// SPDX-License-Identifier: GPL-3.0-only
//! P5 synthetic loop: allow-list, turn guard, held send, memory, reminder,
//! closed-agent entry. No chat logs.

mod common;

use serde_json::json;
use surf::agent::{AgentOptions, Completion, ProviderUsage, Scripted, ToolCall, run};
use surf::group_policy::group_tier;
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::qq_port::{MapPort, NoQq};
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::store::memory::InMemoryMemoryCardStore;

fn host(mode: &str) -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.owner_qq = "10001".into();
    cfg.allow_groups = vec!["42".into()];
    cfg.allow_private = vec!["10001".into()];
    cfg.self_user_id = "90000".into();
    cfg.rollout = RolloutStage::Full;
    cfg.current_mode = mode.into();
    Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.2; 8])))
}

fn message(kind: Kind, id: i64, user: i64, text: &str, owner: bool) -> InboundMessage {
    InboundMessage {
        kind,
        conversation_id: id,
        user_id: user,
        self_id: 90000,
        message_id: 0,
        display_name: "甲".into(),
        plain: text.into(),
        segments: Val::Arr(vec![]),
        is_owner: owner,
        quote_target_is_self: false,
        sender_blocked: false,
    }
}

fn wake(host: &mut Host, msg: &InboundMessage) -> (String, String, f64) {
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let report = host.handle_message(msg, &mut store, now);
    assert!(
        matches!(report.decision, Decision::Wake { .. }),
        "{:?}",
        report.decision
    );
    let fired = host.pump(now + 8_000.0);
    assert_eq!(fired.len(), 1);
    let prompt = fired[0].prompt.clone().unwrap();
    (fired[0].key.clone(), prompt, now + 8_000.0)
}

fn token(host: &Host, key: &str) -> String {
    host.conversations
        .get(key)
        .unwrap()
        .get("agentToken")
        .to_string_or_empty()
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

fn completion(calls: Vec<ToolCall>) -> Completion {
    Completion {
        content: String::new(),
        tool_calls: calls,
        finish_reason: Some("tool_calls".into()),
        usage: Some(ProviderUsage {
            prompt_tokens: 1_000.0,
            completion_tokens: 100.0,
            cached_tokens: 200.0,
        }),
        model: "deepseek-flash".into(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_list_rejects_shell_and_repeated_legacy_reads_stop_the_turn() {
    let mut host = host("reserved2");
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let mut completer = Scripted {
        turns: vec![completion(vec![
            call("1", "bash", json!({})),
            call(
                "2",
                "qq_sticker_note",
                json!({"key": key, "token": token(&host, &key), "stickerId": "missing"}),
            ),
            call(
                "3",
                "qq_sticker_note",
                json!({"key": key, "token": token(&host, &key), "stickerId": "missing"}),
            ),
            call(
                "4",
                "qq_sticker_note",
                json!({"key": key, "token": token(&host, &key), "stickerId": "missing"}),
            ),
        ])],
    };
    let report = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut NoQq,
        now,
        AgentOptions {
            max_steps: 40.0,
            max_repeated_errors: 3.0,
            call_mode: false,
            tick_mode: false,
        },
    )
    .await
    .expect_done();
    assert_eq!(report.stopped.as_deref(), Some("同一工具错误连续出现 3 次"));
    let audits: Vec<_> = host
        .audits
        .iter()
        .filter(|(stream, _)| *stream == "tool-calls")
        .map(|(_, row)| row.get("tool").to_string_or_empty())
        .collect();
    assert!(audits.iter().any(|name| name == "bash"));
    let bash = host
        .audits
        .iter()
        .find(|(_, row)| {
            row.get("tool").to_string_or_empty() == "bash"
                && row.get("type").as_str() == Some("result")
        })
        .unwrap();
    assert!(bash.1.get("error").to_string_or_empty().contains("白名单"));
    assert!(
        host.ledger
            .iter()
            .any(|line| line.get("cny").to_number() > 0.0)
    );
    assert!(host.cfg.daily_cost_cny > 0.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn send_memory_and_reminder_are_held_then_the_turn_closes() {
    let mut host = host("reserved2");
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    host.conversations
        .get_mut(&key)
        .unwrap()
        .set("lastIncomingAt", Val::Num(now - 400_000.0));
    let mut completer = Scripted {
        turns: vec![completion(vec![
            call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": tok, "messages": "在的"}),
            ),
            call(
                "m",
                "qq_memory_append",
                json!({"key": key, "token": tok, "category": "activeTopic", "content": "甲在找芸汐"}),
            ),
            call(
                "r",
                "qq_set_reminder",
                json!({"key": key, "token": tok, "message": "提醒甲喝水", "delayMs": 60_000}),
            ),
            call(
                "d",
                "qq_mark_read",
                json!({"key": key, "token": tok, "throughSeq": 1}),
            ),
        ])],
    };
    let mut port = MapPort::default();
    let report = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(report.stopped.is_none(), "{:?}", report.stopped);
    assert_eq!(report.held, 1);
    let st = host.conversations.get(&key).unwrap();
    let held = st.get("heldOutbound").as_array().unwrap();
    assert_eq!(held[0].get("status").as_str(), Some("held"));
    assert_eq!(
        held[0].get("messages").as_array().unwrap()[0].as_str(),
        Some("在的")
    );
    assert!(st.get("sendTimes").as_array().unwrap().is_empty());
    assert_eq!(
        st.get("activeTopics").as_array().unwrap()[0]
            .get("text")
            .as_str(),
        Some("甲在找芸汐")
    );
    assert_eq!(host.plans.len(), 1, "提醒现在记在 plans 里");
    assert_eq!(host.plans[0].get("goal").as_str(), Some("提醒甲喝水"));
    assert_eq!(host.plans[0].get("kind").as_str(), Some("reminder"));
    assert!(!st.get("modelTurns").as_array().unwrap().is_empty());
    assert_eq!(st.get("lastReadThroughSeq").to_number(), 1.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn reply_target_uses_get_msg_when_the_id_is_not_local() {
    let mut host = host("reserved2");
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = MapPort::default();
    port.messages.insert(
        77,
        json!({"group_id": 42, "message_id": 77, "raw_message": "更早的那句", "sender": {"user_id": 10002, "nickname": "甲"}}),
    );
    let mut completer = Scripted {
        turns: vec![completion(vec![call(
            "s",
            "qq_send_message",
            json!({"key": key, "token": tok, "messages": "接那句", "replyToMessageId": "77"}),
        )])],
    };
    let report = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(report.stopped.is_none(), "{:?}", report.stopped);
    let held = host
        .conversations
        .get(&key)
        .unwrap()
        .get("heldOutbound")
        .as_array()
        .unwrap();
    assert_eq!(held[0].get("replyToMessageId").as_str(), Some("77"));
    assert!(
        held[0]
            .get("quoted")
            .get("text")
            .to_string_or_empty()
            .contains("更早")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn closed_agent_runs_the_same_loop_for_the_owner_only() {
    let mut host = host("closed-agent");
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let outsider = message(Kind::Group, 42, 10002, "芸汐", false);
    let dropped = host.handle_message(&outsider, &mut store, now);
    assert!(matches!(
        dropped.decision,
        Decision::Drop { reason: "unauth" }
    ));
    assert!(
        host.audits
            .iter()
            .any(|(_, row)| { row.get("event").as_str() == Some("closed-agent.access") })
    );
    let owner = message(Kind::Private, 10001, 10001, "在吗", true);
    let (key, prompt, at) = wake(&mut host, &owner);
    assert_eq!(key, "private:10001");
    let tok = token(&host, &key);
    let mut completer = Scripted {
        turns: vec![completion(vec![call(
            "d",
            "qq_mark_read",
            json!({"key": key, "token": tok, "throughSeq": 1}),
        )])],
    };
    let report = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut NoQq,
        at,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(report.stopped.is_none(), "{:?}", report.stopped);
    assert!(
        !host
            .conversations
            .get(&key)
            .unwrap()
            .get("modelTurns")
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn large_group_tier_reads_the_member_count_the_adapter_stores() {
    let mut host = host("reserved2");
    host.cfg.member_count = 240.0;
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let _ = host.handle_message(
        &message(Kind::Group, 42, 10002, "芸汐在吗", false),
        &mut store,
        now,
    );
    let count = host
        .conversations
        .get("group:42")
        .unwrap()
        .get("memberCount")
        .to_number();
    assert_eq!(count, 240.0);
    assert!(group_tier("group:42", count, 0.0, &Val::Undefined).large);
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_persists_the_loop() {
    let Some(db) = common::test_db("p5").await else {
        return;
    };
    let pack = RolePack::yunxi();
    let mut session = Session::open(db.pool.clone(), pack, Box::new(SeqRng::new(vec![0.2; 8])))
        .await
        .expect("open");
    session.host.cfg.rollout = RolloutStage::Full;
    session.allow("group", 42).await.expect("allow");
    session.host.cfg.owner_qq = "10001".into();
    session.host.cfg.self_user_id = "90000".into();
    let now = 1_793_000_000_000.0;
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    session.handle(&msg, now).await.expect("handle");
    let fired = session.pump(now + 8_000.0).await.expect("pump");
    let prompt = fired[0].prompt.clone().unwrap();
    let key = fired[0].key.clone();
    let tok = token(&session.host, &key);
    let mut completer = Scripted {
        turns: vec![completion(vec![
            call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": tok, "messages": "在"}),
            ),
            call(
                "r",
                "qq_set_reminder",
                json!({"key": key, "token": tok, "message": "喝水", "delayMs": 120_000}),
            ),
            call(
                "d",
                "qq_mark_read",
                json!({"key": key, "token": tok, "throughSeq": 1}),
            ),
        ])],
    };
    session
        .run_agent(&key, &prompt, &mut completer, &mut NoQq, now + 8_000.0)
        .await
        .expect("loop")
        .expect_done();
    let held: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT jsonb_array_length(runtime->'heldOutbound')::bigint FROM surf_conversations WHERE key = $1",
    )
    .bind(&key)
    .fetch_one(session.pool())
    .await
    .expect("held");
    assert_eq!(held, 1);
    let reminders: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT COUNT(*) FROM surf_plans WHERE kind = 'reminder'",
    )
    .fetch_one(session.pool())
    .await
    .expect("reminders");
    assert_eq!(reminders, 1, "提醒现在落在 surf_plans");
    let calls: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT COUNT(*) FROM surf_audit_events WHERE stream = 'tool-calls'",
    )
    .fetch_one(session.pool())
    .await
    .expect("audits");
    assert!(calls >= 2);
    let session_id: String = sqlx_core::query_scalar::query_scalar(
        "SELECT dsh_session_id FROM surf_sessions WHERE key = $1",
    )
    .bind(&key)
    .fetch_one(session.pool())
    .await
    .expect("session");
    assert_eq!(session_id, format!("surf:{key}"));
    let cny: f64 = sqlx_core::query_scalar::query_scalar(
        "SELECT COALESCE(SUM(cny), 0)::float8 FROM surf_token_ledger",
    )
    .fetch_one(session.pool())
    .await
    .expect("ledger");
    assert!(cny > 0.0);
    db.drop_schema().await;
}
