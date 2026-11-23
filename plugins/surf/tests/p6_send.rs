// SPDX-License-Identifier: GPL-3.0-only
//! P6 send pipeline and parked waits. Synthetic ids only.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use surf::agent::{AgentOptions, Completion, LoopOutcome, ProviderUsage, Scripted, ToolCall, run};
use surf::constants::SEND_CHANNEL_SUSPEND_MS;
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::qq_port::{DeliverResult, MapPort, Outbound};
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::social::{append_message, limits};
use surf::store::memory::InMemoryMemoryCardStore;
use surf::tools;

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
            prompt_tokens: 100.0,
            completion_tokens: 10.0,
            cached_tokens: 0.0,
        }),
        model: "deepseek-flash".into(),
    }
}

fn delivering() -> MapPort {
    MapPort {
        deliver: true,
        ..MapPort::default()
    }
}

fn enable_send(host: &mut Host) {
    host.cfg.deliver_outbound = true;
    host.cfg.instant_outbound = true;
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_success_records_the_receipt_and_counters() {
    let mut host = host("reserved2");
    enable_send(&mut host);
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = delivering();
    port.receipts.push_back(DeliverResult::Sent {
        message_id: Some(42),
    });
    let report = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": tok, "messages": "在的"}),
            )])],
        },
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(report.stopped.is_none(), "{:?}", report.stopped);
    assert_eq!(port.sent.len(), 1);
    let st = host.conversations.get(&key).unwrap();
    let held = &st.get("heldOutbound").as_array().unwrap()[0];
    assert_eq!(held.get("status").as_str(), Some("sent"));
    assert_eq!(st.get("sendTimes").as_array().unwrap().len(), 1);
    assert!(st.get("heldSendTimes").as_array().unwrap().is_empty());
    assert_eq!(st.get("lastAiReplyAt").to_number(), now);
    let recent = st.get("recentMessages").as_array().unwrap();
    let mine = recent
        .iter()
        .rev()
        .find(|m| m.get("isSelf").is_true())
        .unwrap();
    assert_eq!(mine.get("messageId").as_str(), Some("42"));
    assert_eq!(mine.get("text").as_str(), Some("在的"));
    assert!(!st.get("lastSendFailed").is_true());
    assert!(host.audits.iter().any(|(stream, row)| {
        *stream == "sends"
            && row.get("status").as_str() == Some("sent")
            && row.get("messageId").to_number() == 42.0
    }));
}

/// 她说「这图我收下了」之后，对方让她「发一下」：只有 `qq_send_sticker`
/// 时她只能发表情库，发不出那张原图。这条盯住 `qq_send_image` 真的把原图
/// 排进 outbound 并按回执写历史。
/// 变异：把 dispatch 的 `SEND_IMAGE_TOOL` 分支换成 `qq_send_message` ⇒
/// 端口收到 Text，本条红。
#[tokio::test(flavor = "multi_thread")]
async fn send_image_forwards_the_original_photo() {
    let mut host = host("reserved2");
    enable_send(&mut host);
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    add_image_message(&mut host, &key, "778", now);
    let mut port = delivering();
    port.receipts.push_back(DeliverResult::Sent {
        message_id: Some(99),
    });
    let report = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_image",
                json!({"key": key, "token": tok, "messageId": "778"}),
            )])],
        },
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(report.stopped.is_none(), "{:?}", report.stopped);
    assert_eq!(port.sent.len(), 1, "{:?}", port.sent);
    match &port.sent[0] {
        Outbound::Image {
            message_id,
            image_url,
            image_base64,
            ..
        } => {
            assert_eq!(message_id, "778");
            assert_eq!(image_url.as_deref(), Some("https://example.test/photo.jpg"));
            assert!(image_base64.is_none(), "有链接时不该同时塞一份字节");
        }
        other => panic!("期望图片投递，实际是 {other:?}"),
    }
    let st = host.conversations.get(&key).unwrap();
    let held = &st.get("heldOutbound").as_array().unwrap()[0];
    assert_eq!(held.get("status").as_str(), Some("sent"));
    assert!(!st.get("lastSendFailed").is_true());
    let mine = st
        .get("recentMessages")
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m.get("isSelf").is_true())
        .unwrap();
    assert_eq!(mine.get("text").as_str(), Some("[图片]"));
    assert!(
        host.audits.iter().any(|(stream, row)| {
            *stream == "sends" && row.get("status").as_str() == Some("sent")
        })
    );
}

/// 会话里先有一条别人发的图片消息，`qq_send_image` 靠它找字节。
fn add_image_message(host: &mut Host, key: &str, message_id: &str, now: f64) {
    let st = host.conversations.get_mut(key).unwrap();
    let mut recent = surf::social::array_of(st.get("recentMessages"));
    recent.push(
        Val::obj()
            .with("seq", 1.0)
            .with("messageId", message_id)
            .with("sender", "乙")
            .with("userId", "10002")
            .with("text", "[图片]")
            .with("plain", "[图片]")
            .with("isSelf", false)
            .with("time", now)
            .with(
                "media",
                Val::Arr(vec![
                    Val::obj()
                        .with("url", "https://example.test/photo.jpg")
                        .with("file", "photo.jpg")
                        .with("kind", "image"),
                ]),
            ),
    );
    st.set("recentMessages", Val::Arr(recent));
}

/// 模型在消息里写空行时，发给 QQ 的文本要压成单行：否则气泡中间会出现
/// 一大段空白，看起来像消息断了。
/// 变异：`drain_texts` 里去掉 `single_line_for_qq`，这条红。
#[tokio::test(flavor = "multi_thread")]
async fn paragraph_breaks_are_flattened_before_delivery() {
    let mut host = host("reserved2");
    enable_send(&mut host);
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = delivering();
    port.receipts.push_back(DeliverResult::Sent {
        message_id: Some(7),
    });
    let report = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_message",
                json!({
                    "key": key,
                    "token": tok,
                    "messages": "发过去了，南竹那个群。\n\n不过这话我替你说了。"
                }),
            )])],
        },
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(report.stopped.is_none(), "{:?}", report.stopped);
    let text = match port.sent.first() {
        Some(Outbound::Text { text, .. }) => text.clone(),
        other => panic!("期望一条文本投递，得到 {other:?}"),
    };
    assert_eq!(text, "发过去了，南竹那个群。 不过这话我替你说了。");
    assert!(!text.contains('\n'), "气泡里不能带换行：{text:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn drain_failure_leaves_the_item_held_and_does_not_count_it_sent() {
    let mut host = host("reserved2");
    enable_send(&mut host);
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = delivering();
    port.receipts.push_back(DeliverResult::Failed {
        error: "retcode=1200".into(),
    });
    let _ = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": tok, "messages": "在的"}),
            )])],
        },
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    let st = host.conversations.get(&key).unwrap();
    let held = &st.get("heldOutbound").as_array().unwrap()[0];
    assert_eq!(held.get("status").as_str(), Some("held"));
    assert!(held.get("error").to_string_or_empty().contains("1200"));
    assert!(st.get("sendTimes").as_array().unwrap().is_empty());
    assert_eq!(st.get("lastAiReplyAt").to_number(), 0.0);
    assert!(
        st.get("recentMessages")
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m.get("isSelf").is_true())
    );
    assert!(st.get("lastSendFailed").is_true());
    assert_eq!(st.get("sendFailureStreak").to_number(), 1.0);
    assert!(host.audits.iter().any(|(stream, row)| {
        *stream == "sends" && row.get("status").as_str() == Some("failed")
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn counters_update_only_after_a_successful_receipt() {
    let mut host = host("reserved2");
    enable_send(&mut host);
    let mut store = surf::store::memory::InMemoryMemoryCardStore::new();
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = delivering();
    port.receipts.push_back(DeliverResult::Failed {
        error: "先失败".into(),
    });
    let _ = run(
        &mut host,
        &mut store,
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": tok, "messages": ["没发出去"]}),
            )])],
        },
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    // 群聊一轮 1 条，失败与成功必须分两轮；先确认失败那一轮没有动计数。
    let st = host.conversations.get(&key).unwrap();
    assert!(st.get("sendTimes").as_array().unwrap().is_empty());
    assert_eq!(st.get("lastAiReplyAt").to_number(), 0.0);
    assert!(
        st.get("recentMessages")
            .as_array()
            .unwrap()
            .iter()
            .all(|m| !m.get("isSelf").is_true())
    );

    let later = now + 130_000.0;
    let again = host.handle_message(
        &message(Kind::Group, 42, 10002, "芸汐还在吗", false),
        &mut store,
        later,
    );
    assert!(
        matches!(again.decision, Decision::Wake { .. }),
        "{:?}",
        again.decision
    );
    let fired = host.pump(later + 8_000.0);
    assert_eq!(fired.len(), 1);
    let later_prompt = fired[0].prompt.clone().unwrap();
    let later_token = token(&host, &key);
    port.receipts.push_back(DeliverResult::Sent {
        message_id: Some(7),
    });
    let _ = run(
        &mut host,
        &mut store,
        &key,
        &later_prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": later_token, "messages": ["发出去了"]}),
            )])],
        },
        &mut port,
        later + 8_000.0,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    let st = host.conversations.get(&key).unwrap();
    assert_eq!(st.get("sendTimes").as_array().unwrap().len(), 1);
    assert_eq!(st.get("lastAiReplyAt").to_number(), later + 8_000.0);
    let self_lines: Vec<_> = st
        .get("recentMessages")
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m.get("isSelf").is_true())
        .collect();
    assert_eq!(self_lines.len(), 1);
    assert_eq!(self_lines[0].get("text").as_str(), Some("发出去了"));
    assert_eq!(self_lines[0].get("messageId").as_str(), Some("7"));
    let held = &st.get("heldOutbound").as_array().unwrap()[0];
    assert_eq!(held.get("status").as_str(), Some("held"));
    assert_eq!(
        held.get("messages").as_array().unwrap()[0].as_str(),
        Some("没发出去")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn three_channel_failures_suspend_auto_wakes() {
    let mut host = host("reserved2");
    enable_send(&mut host);
    let mut store = surf::store::memory::InMemoryMemoryCardStore::new();
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = delivering();
    // 群聊一轮最多发 1 条（`DEFAULT_GROUP_MAX_OUTBOUND_PER_TURN`），三次连续
    // 通道失败必须跨三轮。第 3 轮排在第 1 轮 10 分钟后，避开「3 轮/10 分钟」
    // 的直呼节流；否则这里会先撞上节流而不是通道失败。
    for _ in 0..3 {
        port.receipts.push_back(DeliverResult::Failed {
            error: "通道断开".into(),
        });
    }
    let _ = run(
        &mut host,
        &mut store,
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": tok, "messages": ["一"]}),
            )])],
        },
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert_eq!(
        host.conversations
            .get(&key)
            .unwrap()
            .get("sendFailureStreak")
            .to_number(),
        1.0
    );

    for (index, at) in [now + 130_000.0, now + 610_000.0].iter().enumerate() {
        // 每次叫醒要避开「同一会话两次苏醒至少隔 120 秒」的闸。
        let again = host.handle_message(
            &message(Kind::Group, 42, 10002, "芸汐还在吗", false),
            &mut store,
            *at,
        );
        assert!(
            matches!(again.decision, Decision::Wake { .. }),
            "{:?}",
            again.decision
        );
        let fired = host.pump(*at + 8_000.0);
        assert_eq!(fired.len(), 1);
        let later_prompt = fired[0].prompt.clone().unwrap();
        let later_token = token(&host, &key);
        let _ = run(
            &mut host,
            &mut store,
            &key,
            &later_prompt,
            &mut Scripted {
                turns: vec![completion(vec![call(
                    "s",
                    "qq_send_message",
                    json!({"key": key, "token": later_token, "messages": [format!("第{}条", index + 2)]}),
                )])],
            },
            &mut port,
            *at + 8_000.0,
            AgentOptions::default(),
        )
        .await
        .expect_done();
        assert_eq!(
            host.conversations
                .get(&key)
                .unwrap()
                .get("sendFailureStreak")
                .to_number(),
            index as f64 + 2.0
        );
    }

    let st = host.conversations.get(&key).unwrap();
    assert!(st.get("sendTimes").as_array().unwrap().is_empty());
    assert_eq!(st.get("sendFailureStreak").to_number(), 3.0);
    assert_eq!(
        st.get("wakeSuspendedUntil").to_number(),
        now + 610_000.0 + 8_000.0 + SEND_CHANNEL_SUSPEND_MS
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn outbound_stays_held_when_delivery_is_off() {
    let mut host = host("reserved2");
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = delivering();
    port.receipts.push_back(DeliverResult::Sent {
        message_id: Some(1),
    });
    let _ = run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut Scripted {
            turns: vec![completion(vec![call(
                "s",
                "qq_send_message",
                json!({"key": key, "token": tok, "messages": "不该发出去"}),
            )])],
        },
        &mut port,
        now,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(port.sent.is_empty());
    let st = host.conversations.get(&key).unwrap();
    assert_eq!(
        st.get("heldOutbound").as_array().unwrap()[0]
            .get("status")
            .as_str(),
        Some("held")
    );
    assert!(st.get("sendTimes").as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_parks_without_holding_the_session_for_the_timeout() {
    let host = host("reserved2");
    let lock = Arc::new(tokio::sync::Mutex::new(host));
    let probe = Arc::clone(&lock);
    let acquired = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&acquired);
    let probe_task = tokio::spawn(async move {
        for _ in 0..40 {
            if probe.try_lock().is_ok() {
                flag.store(true, Ordering::SeqCst);
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let started = Instant::now();
    let (parked, key, now) = {
        let mut host = lock.lock().await;
        let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
        let (key, prompt, now) = wake(&mut host, &msg);
        {
            let st = host.conversations.get_mut(&key).unwrap();
            let seqs: Vec<Val> = st
                .get("unread")
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m.get("seq").clone())
                .collect();
            let last = st.get("lastUnreadSeq").clone();
            st.set("modelSeenSeqs", Val::Arr(seqs));
            st.set("lastReadThroughSeq", last);
        }
        let tok = token(&host, &key);
        let outcome = run(
            &mut host,
            &mut surf::store::memory::InMemoryMemoryCardStore::new(),
            &key,
            &prompt,
            &mut Scripted {
                turns: vec![completion(vec![call(
                    "w",
                    "qq_wait_for_messages",
                    json!({"key": key, "token": tok, "purpose": "messages", "timeoutMs": 600_000, "quietMs": 10_000}),
                )])],
            },
            &mut MapPort::default(),
            now,
            AgentOptions::default(),
        )
        .await;
        match outcome {
            LoopOutcome::Parked(park) => {
                assert!(
                    park.resume_at - now >= 100_000.0,
                    "{}",
                    park.resume_at - now
                );
                (park, key, now)
            }
            LoopOutcome::Done(report) => panic!("wait returned inline: {:?}", report.stopped),
        }
    };
    let elapsed = started.elapsed();
    probe_task.await.expect("probe");
    assert!(
        elapsed < Duration::from_secs(1),
        "wait blocked for {elapsed:?}"
    );
    assert!(
        acquired.load(Ordering::SeqCst),
        "session lock stayed held across the park"
    );
    let parked = {
        let mut host = lock.lock().await;
        let (recent_limit, unread_limit) = limits();
        append_message(
            host.conversations.get_mut(&key).unwrap(),
            "乙",
            "后一句",
            "后一句",
            false,
            false,
            "2",
            "",
            &Val::Arr(vec![]),
            "10003",
            &[],
            false,
            "",
            now + 500.0,
            recent_limit,
            unread_limit,
        );
        let early = surf::agent::resume(
            &mut host,
            &mut surf::store::memory::InMemoryMemoryCardStore::new(),
            parked,
            &mut Scripted { turns: vec![] },
            &mut MapPort::default(),
            now + 1_000.0,
        )
        .await;
        let LoopOutcome::Parked(again) = early else {
            panic!("a new message inside the quiet window must keep the wait parked");
        };
        again
    };
    let mut host = lock.lock().await;
    let done = surf::agent::resume(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        parked,
        &mut Scripted { turns: vec![] },
        &mut MapPort::default(),
        now + 600_000.0,
    )
    .await
    .expect_done();
    assert!(done.stopped.is_none(), "{:?}", done.stopped);
    let st = host.conversations.get(&key).unwrap();
    assert!(!st.get("pendingWait").is_object());
    assert!(
        st.get("modelSeenSeqs")
            .as_array()
            .unwrap()
            .iter()
            .any(|seq| seq.to_number() == 2.0)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn forward_history_and_image_bytes_use_the_port() {
    let mut host = host("reserved2");
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, _prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let st = host.conversations.get_mut(&key).unwrap();
    st.set("seenForwardIds", Val::Arr(vec![Val::str("fwd-1")]));
    let mut unread = st.get("unread").as_array().unwrap().to_vec();
    unread[0].set(
        "media",
        Val::Arr(vec![Val::obj().with("kind", "image").with("file", "img-1")]),
    );
    unread[0].set("hasMedia", Val::Bool(true));
    unread[0].set("messageId", Val::str("5"));
    st.set("unread", Val::Arr(unread));
    let mut port = MapPort::default();
    port.forwards.insert(
        "fwd-1".into(),
        json!({"messages":[{"sender":{"nickname":"甲","user_id":10002},"message":[{"type":"text","data":{"text":"转发正文"}}]}]}),
    );
    port.images
        .insert("img-1".into(), ("image/png".into(), "aGk=".into()));
    let forward = tools::invoke(
        &mut host,
        &mut port,
        "qq_get_forward_msg",
        &json!({"key": key, "token": tok, "id": "fwd-1"}),
        now,
    )
    .await;
    assert!(!forward.is_error, "{}", forward.value.to_json_string());
    assert_eq!(forward.value.get("platform").as_str(), Some("QQ"));
    assert!(
        forward.value.get("messages").as_array().unwrap()[0]
            .get("text")
            .to_string_or_empty()
            .contains("转发正文")
    );
    let images = tools::invoke(
        &mut host,
        &mut port,
        "qq_get_message_images",
        &json!({"key": key, "token": tok, "messageId": "5"}),
        now,
    )
    .await;
    assert!(!images.is_error, "{}", images.value.to_json_string());
    assert!(images.value.get("imageBytes").is_true());
    // 2026-11-10：base64 不能留在工具结果里——那会被模型端点当正文计 token。
    let media = &images.value.get("images").as_array().unwrap()[0];
    assert!(
        media.get("base64").as_str().is_none(),
        "工具结果不该带图片字节: {}",
        images.value.to_json_string()
    );
    assert_eq!(media.get("mime").as_str(), Some("image/png"));
    // 字节改走 `ToolOutcome::images` 侧通道，循环据此挂成视觉输入。
    assert_eq!(images.images.len(), 1);
    assert_eq!(images.images[0].base64, "aGk=");
    host.cfg.current_mode = "closed-agent".into();
    port.history.insert(
        42,
        json!({"messages":[{"message_id":1,"raw_message":"早"}]}),
    );
    let history = tools::invoke(
        &mut host,
        &mut port,
        "qq_get_group_history",
        &json!({"groupId": "42", "count": 5}),
        now,
    )
    .await;
    assert!(!history.is_error, "{}", history.value.to_json_string());
    assert_eq!(
        history.value.get("messages").as_array().unwrap()[0]
            .get("raw_message")
            .as_str(),
        Some("早")
    );
    let missing = MapPort::default();
    let gap = tools::invoke(
        &mut host,
        &mut { missing },
        "qq_get_group_history",
        &json!({"groupId": "42"}),
        now,
    )
    .await;
    assert!(
        gap.value
            .get("error")
            .to_string_or_empty()
            .contains("get_group_msg_history")
    );
    let voice = tools::invoke(
        &mut host,
        &mut MapPort::default(),
        "qq_send_voice",
        &json!({}),
        now,
    )
    .await;
    // 语音工具现在是真的实现了：缺 key/token 时先被鉴权挡住，而不是固定返回
    // 「工具未启用」。真正的投递由宿主端口负责（见 model::qq_voice）。
    assert!(
        voice
            .value
            .get("error")
            .to_string_or_empty()
            .contains("key")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_persists_a_successful_drain() {
    let Some(db) = common::test_db("p6").await else {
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
    session.host.cfg.deliver_outbound = true;
    session.host.cfg.instant_outbound = true;
    let now = 1_793_000_000_000.0;
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    session.handle(&msg, now).await.expect("handle");
    let fired = session.pump(now + 8_000.0).await.expect("pump");
    let prompt = fired[0].prompt.clone().unwrap();
    let key = fired[0].key.clone();
    let tok = token(&session.host, &key);
    let mut port = delivering();
    port.receipts.push_back(DeliverResult::Sent {
        message_id: Some(9),
    });
    session
        .run_agent(
            &key,
            &prompt,
            &mut Scripted {
                turns: vec![completion(vec![
                    call(
                        "s",
                        "qq_send_message",
                        json!({"key": key, "token": tok, "messages": "在"}),
                    ),
                    call(
                        "d",
                        "qq_mark_read",
                        json!({"key": key, "token": tok, "throughSeq": 1}),
                    ),
                ])],
            },
            &mut port,
            now + 8_000.0,
        )
        .await
        .expect("loop")
        .expect_done();
    let sent: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT jsonb_array_length(runtime->'sendTimes')::bigint FROM surf_conversations WHERE key = $1",
    )
    .bind(&key)
    .fetch_one(session.pool())
    .await
    .expect("sendTimes");
    assert_eq!(sent, 1);
    let audits: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT COUNT(*) FROM surf_audit_events WHERE stream = 'sends'",
    )
    .fetch_one(session.pool())
    .await
    .expect("audits");
    assert!(audits >= 1);
    db.drop_schema().await;
}
