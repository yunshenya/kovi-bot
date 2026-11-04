// SPDX-License-Identifier: GPL-3.0-only
//! 文本就是回复：只写文本的回合必须发出去；已经用发送工具发过就不重复。
//!
//! 契约来自 surfcore 的 social 模式（回合结束把最终文本当回复发出），
//! reserved2 只保留“工具用于动作”的部分。

use serde_json::json;
use surf::agent::{AgentOptions, Completion, Scripted, ToolCall, run};
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::persona::RolePack;
use surf::qq_port::{MapPort, Outbound};
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::store::memory::InMemoryMemoryCardStore;

fn host() -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.owner_qq = "10001".into();
    cfg.allow_private = vec!["10001".into()];
    cfg.self_user_id = "90000".into();
    cfg.rollout = RolloutStage::Full;
    cfg.deliver_outbound = true;
    cfg.instant_outbound = true;
    Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.2; 8])))
}

fn message(text: &str) -> InboundMessage {
    InboundMessage {
        kind: Kind::Private,
        conversation_id: 10001,
        user_id: 10001,
        self_id: 90000,
        message_id: 1,
        display_name: "甲".into(),
        plain: text.into(),
        segments: Val::Arr(vec![]),
        is_owner: true,
        quote_target_is_self: false,
        sender_blocked: false,
    }
}

fn wake(host: &mut Host, text: &str) -> (String, String, f64) {
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let report = host.handle_message(&message(text), &mut store, now);
    assert!(
        matches!(report.decision, Decision::Wake { .. }),
        "{:?}",
        report.decision
    );
    let fired = host.pump(now + 8_000.0);
    assert_eq!(fired.len(), 1);
    (
        fired[0].key.clone(),
        fired[0].prompt.clone().unwrap(),
        now + 8_000.0,
    )
}

fn token(host: &Host, key: &str) -> String {
    host.conversations
        .get(key)
        .unwrap()
        .get("agentToken")
        .to_string_or_empty()
}

fn text_only(content: &str) -> Completion {
    Completion {
        content: content.into(),
        tool_calls: Vec::new(),
        finish_reason: Some("stop".into()),
        usage: None,
        model: "deepseek-flash".into(),
    }
}

fn sent_texts(port: &MapPort) -> Vec<String> {
    port.sent
        .iter()
        .filter_map(|item| match item {
            Outbound::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

async fn unread_len(host: &Host, key: &str) -> usize {
    host.conversations
        .get(key)
        .unwrap()
        .get("unread")
        .as_array()
        .map_or(0, <[Val]>::len)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_only_turn_is_the_reply() {
    let mut host = host();
    let (key, prompt, now) = wake(&mut host, "在吗");
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![text_only("我在")],
    };
    let report = run(
        &mut host,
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
    assert_eq!(sent_texts(&port), ["我在"]);
    // 回了就等于看过：未读被确认，下一轮不会重复回答。
    assert_eq!(unread_len(&host, &key).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_already_sent_through_a_tool_does_not_send_its_text_again() {
    let mut host = host();
    let (key, prompt, now) = wake(&mut host, "在吗");
    let tok = token(&host, &key);
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![
            Completion {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "1".into(),
                    name: "qq_send_message".into(),
                    arguments: json!({"key": key, "token": tok, "messages": "我在"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            },
            text_only("好，那我先潜水了"),
        ],
    };
    let report = run(
        &mut host,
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
    assert_eq!(
        sent_texts(&port),
        ["我在"],
        "文本不能盖过已经用工具发出去的话"
    );
    assert_eq!(unread_len(&host, &key).await, 0);
}

/// 代发到**别的群**不等于"这一轮已经在私聊开过口"：回执必须照发。
/// 变异：`account_tool` 里不区分 `key`，这条红。
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_to_another_group_does_not_swallow_the_reply_to_the_owner() {
    let mut host = host();
    host.cfg.allow_groups = vec!["42".into()];
    host.group_speakers
        .insert("group:42".into(), vec!["南竹".into()]);
    let (key, prompt, now) = wake(&mut host, "去南竹那个群发一句：在吗");
    let tok = token(&host, &key);
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![
            Completion {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "1".into(),
                    name: "qq_relay_group_message".into(),
                    arguments: json!({
                        "key": key,
                        "token": tok,
                        "group": "南竹",
                        "message": "在吗"
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            },
            text_only("发了"),
        ],
    };
    let report = run(
        &mut host,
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
    let sent: Vec<(String, String)> = port
        .sent
        .iter()
        .filter_map(|item| match item {
            Outbound::Text { key, text, .. } => Some((key.clone(), text.clone())),
            _ => None,
        })
        .collect();
    assert!(
        sent.contains(&("group:42".to_string(), "在吗".to_string())),
        "代发没出去：{sent:?}"
    );
    assert!(
        sent.contains(&(key.clone(), "发了".to_string())),
        "代发之后还要回主人一句：{sent:?}"
    );
}

/// 收尾工具已经结束了这一轮：不该再要一次模型，更不该把随后的文本静默丢掉。
/// 变异：把 `prep_turn` 里的 `|| live.state.closed` 去掉，这条红（steps 变 2）。
#[tokio::test(flavor = "multi_thread")]
async fn a_closing_tool_ends_the_turn_without_asking_the_model_again() {
    let mut host = host();
    let (key, prompt, now) = wake(&mut host, "晚安");
    let tok = token(&host, &key);
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![
            Completion {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "1".into(),
                    name: "qq_close_conversation".into(),
                    arguments: json!({
                        "key": key,
                        "token": tok,
                        "summary": "互道晚安"
                    }),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            },
            text_only("晚安"),
        ],
    };
    let report = run(
        &mut host,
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
    assert_eq!(report.steps, 1, "收尾后不该再要一次模型");
    assert!(sent_texts(&port).is_empty(), "收尾后不该再发消息");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_turn_sends_nothing_and_keeps_the_unread() {
    let mut host = host();
    let (key, prompt, now) = wake(&mut host, "在吗");
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![text_only("")],
    };
    let report = run(
        &mut host,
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
    assert!(sent_texts(&port).is_empty());
    assert_eq!(unread_len(&host, &key).await, 1, "没说话就不该把未读标掉");
}
