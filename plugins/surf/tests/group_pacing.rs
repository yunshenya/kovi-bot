// SPDX-License-Identifier: GPL-3.0-only
//! Group pacing: cold bootstrap stays quiet, wake-config stops spinning,
//! and an unsolicited history turn cannot send.

use serde_json::json;
use surf::agent::{AgentOptions, Completion, Scripted, ToolCall, run};
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::persona::RolePack;
use surf::qq_port::NoQq;
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::store::memory::InMemoryMemoryCardStore;
use surf::tools;

fn host() -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.owner_qq = "10001".into();
    cfg.allow_groups = vec!["42".into()];
    cfg.allow_private = vec!["10001".into()];
    cfg.self_user_id = "90000".into();
    cfg.rollout = RolloutStage::Full;
    cfg.current_mode = "reserved2".into();
    cfg.token_guard.enabled = false;
    Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.9; 8])))
}

fn message(text: &str) -> InboundMessage {
    InboundMessage {
        kind: Kind::Group,
        conversation_id: 42,
        user_id: 10002,
        self_id: 90000,
        message_id: 7,
        display_name: "甲".into(),
        plain: text.into(),
        segments: Val::Arr(vec![]),
        is_owner: false,
        quote_target_is_self: false,
        sender_blocked: false,
    }
}

fn token(host: &Host) -> String {
    host.conversations
        .get("group:42")
        .unwrap()
        .get("agentToken")
        .to_string_or_empty()
}

fn call(id: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "qq_set_wake_config".into(),
        arguments,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_wake_config_stops_the_turn() {
    let mut host = host();
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let report = host.handle_message(&message("芸汐在吗"), &mut store, now);
    assert!(matches!(report.decision, Decision::Wake { .. }));
    let fired = host.pump(now + 8_000.0);
    let prompt = fired[0].prompt.clone().unwrap();
    let key = fired[0].key.clone();
    let tok = token(&host);
    let mut completer = Scripted {
        turns: vec![
            Completion {
                content: String::new(),
                tool_calls: vec![call(
                    "1",
                    json!({"key": key, "token": tok, "active": true, "atMention": true, "nameMention": true}),
                )],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            },
            Completion {
                content: String::new(),
                tool_calls: vec![call(
                    "2",
                    json!({"key": key, "token": tok, "active": true, "atMention": true, "nameMention": true}),
                )],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            },
            Completion {
                content: String::new(),
                tool_calls: vec![call(
                    "3",
                    json!({"key": key, "token": tok, "active": true, "atMention": true, "nameMention": true}),
                )],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            },
        ],
    };
    let done = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut NoQq,
        now + 8_000.0,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(done.stopped.is_none(), "{:?}", done.stopped);
    assert!(
        done.steps <= 2,
        "wake config kept going for {} steps",
        done.steps
    );
    assert_eq!(
        host.conversations
            .get("group:42")
            .unwrap()
            .get("wakeConfig")
            .get("mode")
            .as_str(),
        Some("active")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn history_turn_does_not_send_into_cold_traffic() {
    let mut host = host();
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let _ = host.handle_message(&message("有什么用"), &mut store, now);
    let key = "group:42";
    let tok = token(&host);
    let st = host.conversations.get_mut(key).unwrap();
    st.set("agentBusy", Val::Bool(true));
    st.set("lastWakeReason", Val::str("history"));
    let outcome = tools::invoke(
        &mut host,
        &mut NoQq,
        "qq_send_message",
        &json!({"key": key, "token": tok, "messages": "什么有什么用啊"}),
        now,
    )
    .await;
    assert!(outcome.is_error, "{}", outcome.value.to_json_string());
    assert!(
        outcome
            .value
            .get("error")
            .to_string_or_empty()
            .contains("不是在叫你")
    );
}
