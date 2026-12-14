// SPDX-License-Identifier: GPL-3.0-only
//! 从真实私聊入站起步，确认主动回合的正文、工具和发布权限各走各的路径。
use super::tests::{empty_completion, host, private_msg};
use super::*;
use crate::{blog, qq_port::MapPort, store::memory::InMemoryMemoryCardStore};
use serde_json::json;

const KEY: &str = "private:10001";
const NOW: f64 = 1_793_000_000_000.0;
const MEMO: &str = "【目的】无\n【状态】跳过";

fn incoming(text: &str) -> Host {
    let mut host = host();
    host.cfg.deliver_outbound = true;
    host.handle_message(&private_msg(text), &mut InMemoryMemoryCardStore::new(), NOW);
    host
}

fn opts(mode: TurnMode) -> AgentOptions {
    AgentOptions {
        mode,
        ..Default::default()
    }
}

#[tokio::test]
async fn background_notes_never_speak_or_ack_a_concurrent_question() {
    for content in [MEMO, "这次先不打扰他", "刚听到一首歌"] {
        let mut host = incoming("芸汐在吗");
        let mut port = MapPort {
            deliver: true,
            ..Default::default()
        };
        let mut model = Scripted {
            turns: vec![Completion {
                content: content.into(),
                ..empty_completion()
            }],
        };
        let report = run(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            KEY,
            "主动回合",
            &mut model,
            &mut port,
            NOW,
            opts(TurnMode::Background),
        )
        .await
        .expect_done();
        assert_eq!(report.text, content);
        assert!(port.sent.is_empty());
        assert_eq!(
            host.conversations[KEY]
                .get("unread")
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn explicit_background_send_keeps_memos_out_of_text_and_voice() {
    for (name, text, sent) in [
        ("qq_send_message", MEMO, 0),
        ("qq_send_voice", MEMO, 0),
        ("qq_send_private_message", "晚上一起看月亮吗", 1),
    ] {
        let mut host = incoming("在吗");
        let tok = host.conversations[KEY].get("agentToken").as_str().unwrap();
        let mut port = MapPort {
            deliver: true,
            ..Default::default()
        };
        let mut model = Scripted {
            turns: vec![
                Completion {
                    tool_calls: vec![ToolCall {
                        name: name.into(),
                        id: "t".into(),
                        arguments: json!({"key": KEY, "token": tok, "messages":text, "text":text, "message":text}),
                    }],
                    ..empty_completion()
                },
                Completion {
                    content: MEMO.into(),
                    ..empty_completion()
                },
            ],
        };
        let report = run(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            KEY,
            "主动回合",
            &mut model,
            &mut port,
            NOW,
            opts(TurnMode::Background),
        )
        .await
        .expect_done();
        assert_eq!(report.text, MEMO);
        assert_eq!(port.sent.len(), sent, "{name}");
    }
}

#[tokio::test]
async fn only_current_private_instructions_authorize_the_named_destination_once() {
    for (text, mode, allowed) in [
        (
            "帮我发空间：今晚的月亮",
            TurnMode::Chat,
            Some(blog::QZONE_POST_TOOL),
        ),
        (
            "发到博客：今天的记录",
            TurnMode::Chat,
            Some(blog::POST_MOMENT_TOOL),
        ),
        ("发空间是什么意思", TurnMode::Chat, None),
        ("不要发空间", TurnMode::Chat, None),
        ("发空间：先别发", TurnMode::Chat, None),
        ("发空间：今晚的月亮", TurnMode::Background, None),
        ("先帮我写写看", TurnMode::Chat, None),
    ] {
        let mut host = incoming(text);
        let mut port = MapPort::default();
        let mut live = begin_run(&mut host, KEY, "发空间", &mut port, NOW, opts(mode)).await;
        let specs = live.state.specs(&host);
        for name in [
            blog::QZONE_POST_TOOL,
            blog::POST_MOMENT_TOOL,
            blog::QZONE_DELETE_TOOL,
        ] {
            assert_eq!(
                specs.iter().any(|s| s["function"]["name"] == name),
                allowed == Some(name),
                "{text} {mode:?} {name}"
            );
        }
        let name = allowed.unwrap_or(blog::QZONE_POST_TOOL);
        let call = ToolCall {
            name: name.into(),
            id: "t".into(),
            arguments: json!({"key":KEY,"token":"invalid"}),
        };
        if allowed.is_some() {
            account_tool(
                &mut host,
                &mut live.state,
                &call,
                &ToolOutcome::from_parts(Val::obj().with("ok", true), false, false, false),
                NOW,
            );
        }
        live.state.pending_tools = vec![call];
        drain_pending(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            &mut port,
            &mut live.state,
            NOW,
        )
        .await;
        let result = &live.state.messages.last().unwrap().content;
        assert!(result.contains("需要主人"), "{text} {result}");
    }
}
