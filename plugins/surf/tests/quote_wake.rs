// SPDX-License-Identifier: GPL-3.0-only
//! Inbound QQ reply/quote lines must carry a short quoted summary into the
//! wake's current user turn (`[引用 谁：“原文”]`). Vision already fetched
//! quoted images; text quotes need the same `get_msg` path so the model is not
//! guessing. The quote is part of the line — not a JSON field in a prompt.

use std::collections::HashSet;

use surf::agent::{Completer, Completion, CompletionRequest, run};
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::persona::RolePack;
use surf::qq_port::BoxFuture;
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::store::memory::InMemoryMemoryCardStore;
use surf::tools;

const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="; // pragma: allowlist secret (1x1 PNG test fixture)

#[derive(Default)]
struct Recording {
    /// The current user turn of each completion (history ignored).
    seen_user_turns: Vec<String>,
}

impl Completer for Recording {
    fn complete<'a>(
        &'a mut self,
        request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>> {
        let current = request
            .messages
            .iter()
            .rfind(|message| message.role == "user")
            .map(|message| message.content.clone())
            .unwrap_or_default();
        self.seen_user_turns.push(current);
        Box::pin(async move {
            Ok(Completion {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
                model: "deepseek-flash".into(),
            })
        })
    }
}

fn host() -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.owner_qq = "10001".into();
    cfg.allow_groups = vec!["42".into()];
    cfg.allow_private = vec!["10001".into()];
    cfg.self_user_id = "90000".into();
    cfg.rollout = RolloutStage::Full;
    cfg.current_mode = "reserved2".into();
    cfg.attach_inbound_images = true;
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
        "expected a wake, got {:?}",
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

#[tokio::test(flavor = "multi_thread")]
async fn text_quote_is_inlined_into_the_wake_prompt() {
    let mut host = host();
    let mut msg = message(Kind::Private, 10001, 10001, "老实交代", true);
    msg.message_id = 9;
    msg.segments = Val::Arr(vec![
        Val::obj()
            .with("type", "reply")
            .with("data", Val::obj().with("id", 77_i64)),
        Val::obj()
            .with("type", "text")
            .with("data", Val::obj().with("text", "老实交代")),
    ]);
    let (key, prompt, now) = wake(&mut host, &msg);
    assert!(
        !prompt.contains("replyMessageId") && !prompt.contains("quotedText"),
        "the wake context is not a message snapshot: {prompt}"
    );

    let mut port = surf::qq_port::MapPort::default();
    port.messages.insert(
        77,
        serde_json::json!({
            "message_id": 77,
            "user_id": 10001,
            "sender": {"user_id": 10001, "nickname": "甲"},
            "message": [{"type": "text", "data": {"text": "这句话你说的"}}]
        }),
    );
    let mut completer = Recording::default();
    run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut port,
        now,
        surf::agent::AgentOptions::default(),
    )
    .await
    .expect_done();
    let current = &completer.seen_user_turns[0];
    assert!(
        current.contains("[引用 甲：“这句话你说的”]"),
        "the quote is inlined into the user turn: {current}"
    );
    let st = host.conversations.get(&key).unwrap();
    let unread = st.get("unread").as_array().unwrap();
    assert_eq!(
        unread.last().unwrap().get("quotedText").as_str(),
        Some("这句话你说的")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn quote_self_keeps_reply_id_and_uses_local_text_when_present() {
    let mut host = host();
    let mut prior = message(Kind::Private, 10001, 10001, "我说过这句话", true);
    prior.message_id = 50;
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let _ = host.handle_message(&prior, &mut store, now);
    let _ = host.pump(now + 8_000.0);

    let mut reply = message(Kind::Private, 10001, 10001, "你再说一遍", true);
    reply.message_id = 51;
    reply.quote_target_is_self = true;
    reply.segments = Val::Arr(vec![
        Val::obj()
            .with("type", "reply")
            .with("data", Val::obj().with("id", 50_i64)),
        Val::obj()
            .with("type", "text")
            .with("data", Val::obj().with("text", "你再说一遍")),
    ]);
    let report = host.handle_message(&reply, &mut store, now + 20_000.0);
    assert!(matches!(report.decision, Decision::Wake { .. }));
    let fired = host.pump(now + 28_000.0);
    let key = fired[0].key.clone();
    let prompt = fired[0].prompt.clone().unwrap();

    let mut port = surf::qq_port::MapPort::default();
    // No get_msg entry on purpose: local recent should supply the quote.
    let mut completer = Recording::default();
    run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut port,
        now + 28_000.0,
        surf::agent::AgentOptions::default(),
    )
    .await
    .expect_done();
    let current = &completer.seen_user_turns[0];
    assert!(
        current.contains("[引用 甲：“我说过这句话”]"),
        "local quote body missing: {current}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn image_quote_summary_and_bytes_still_attach() {
    let mut host = host();
    let mut msg = message(Kind::Group, 42, 10002, "芸汐看这张", false);
    msg.message_id = 8;
    msg.segments = Val::Arr(vec![
        Val::obj()
            .with("type", "reply")
            .with("data", Val::obj().with("id", 77_i64)),
        Val::obj()
            .with("type", "text")
            .with("data", Val::obj().with("text", "芸汐看这张")),
    ]);
    let (key, prompt, now) = wake(&mut host, &msg);
    let mut port = surf::qq_port::MapPort::default();
    port.messages.insert(
        77,
        serde_json::json!({
            "message_id": 77,
            "group_id": 42,
            "sender": {"user_id": 10003, "nickname": "乙"},
            "message": [
                {"type": "image", "data": {"file": "quoted-img", "url": ""}}
            ]
        }),
    );
    port.images
        .insert("quoted-img".into(), ("image/png".into(), TINY_PNG.into()));
    let mut completer = Recording::default();
    let done = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut port,
        now,
        surf::agent::AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(done.stopped.is_none(), "{:?}", done.stopped);
    assert!(
        completer.seen_user_turns[0].contains("[引用 乙：“[图片]”]"),
        "{}",
        completer.seen_user_turns[0]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn face_only_quote_gets_a_placeholder_summary() {
    let mut host = host();
    let mut msg = message(Kind::Private, 10001, 10001, "这啥意思", true);
    msg.message_id = 12;
    msg.segments = Val::Arr(vec![
        Val::obj()
            .with("type", "reply")
            .with("data", Val::obj().with("id", 66_i64)),
        Val::obj()
            .with("type", "text")
            .with("data", Val::obj().with("text", "这啥意思")),
    ]);
    let (key, _prompt, now) = wake(&mut host, &msg);
    let mut port = surf::qq_port::MapPort::default();
    port.messages.insert(
        66,
        serde_json::json!({
            "message_id": 66,
            "user_id": 10001,
            "sender": {"user_id": 10001, "nickname": "甲"},
            "message": [{"type": "face", "data": {"id": "123"}}]
        }),
    );
    let changed = tools::enrich_quoted_summaries(&mut host, &mut port, &key).await;
    assert!(changed, "the face-only quote should resolve");
    let chat = surf::chat_turns::build(
        host.conversations.get_mut(&key).expect("conversation"),
        now,
        "direct",
        "芸汐",
        &HashSet::new(),
    );
    let current = chat
        .current
        .iter()
        .map(|turn| turn.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        current.contains("[引用 甲：“[表情]”]"),
        "face-only quote should summarize: {current}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_quoted_id_keeps_reply_id_without_inventing_text() {
    let mut host = host();
    let mut msg = message(Kind::Private, 10001, 10001, "？", true);
    msg.message_id = 13;
    msg.segments = Val::Arr(vec![
        Val::obj()
            .with("type", "reply")
            .with("data", Val::obj().with("id", 999_i64)),
        Val::obj()
            .with("type", "text")
            .with("data", Val::obj().with("text", "？")),
    ]);
    let (key, _prompt, now) = wake(&mut host, &msg);
    let mut port = surf::qq_port::MapPort::default();
    let changed = tools::enrich_quoted_summaries(&mut host, &mut port, &key).await;
    assert!(!changed, "nothing resolved for 999");
    let chat = surf::chat_turns::build(
        host.conversations.get_mut(&key).expect("conversation"),
        now,
        "direct",
        "芸汐",
        &HashSet::new(),
    );
    let current = chat
        .current
        .iter()
        .map(|turn| turn.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(current.contains("[引用一条消息"), "{current}");
    assert!(
        current.contains("内容未取到"),
        "missing get_msg must not invent quote text: {current}"
    );
    assert!(!current.contains("原文"), "{current}");
}

#[tokio::test(flavor = "multi_thread")]
async fn qq_get_message_detail_falls_back_to_get_msg() {
    let mut host = host();
    let msg = message(Kind::Private, 10001, 10001, "芸汐在吗", true);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = surf::qq_port::MapPort::default();
    port.messages.insert(
        4242,
        serde_json::json!({
            "message_id": 4242,
            "user_id": 10001,
            "sender": {"user_id": 10001, "nickname": "甲"},
            "raw_message": "历史里的一句",
            "message": [{"type": "text", "data": {"text": "历史里的一句"}}]
        }),
    );
    let mut completer = ScriptedDetail {
        key: key.clone(),
        token: tok,
        turns: 0,
        detail_text: String::new(),
    };
    run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut port,
        now,
        surf::agent::AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(
        completer.detail_text.contains("历史里的一句"),
        "{}",
        completer.detail_text
    );
}

struct ScriptedDetail {
    key: String,
    token: String,
    turns: u8,
    detail_text: String,
}

impl Completer for ScriptedDetail {
    fn complete<'a>(
        &'a mut self,
        request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>> {
        self.turns += 1;
        if self.turns == 1 {
            let key = self.key.clone();
            let token = self.token.clone();
            return Box::pin(async move {
                Ok(Completion {
                    content: String::new(),
                    tool_calls: vec![surf::agent::ToolCall {
                        id: "d".into(),
                        name: "qq_get_message_detail".into(),
                        arguments: serde_json::json!({
                            "key": key,
                            "token": token,
                            "messageId": "4242"
                        }),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    usage: None,
                    model: "deepseek-flash".into(),
                })
            });
        }
        // Capture the tool result from the prior assistant/tool exchange.
        if let Some(tool_msg) = request.messages.iter().rev().find(|m| m.role == "tool") {
            self.detail_text = tool_msg.content.clone();
        }
        Box::pin(async move {
            Ok(Completion {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
                model: "deepseek-flash".into(),
            })
        })
    }
}
