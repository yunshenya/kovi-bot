// SPDX-License-Identifier: GPL-3.0-only
//! 用合成消息走模型回合和内存 QQ 端口，观察实际发送、已读和下一次唤醒。

use super::tests::{conversation, empty_completion, host, line, private_msg};
use super::*;
use crate::qq_port::{DeliverResult, MapPort, Outbound, QqAnswer, RecallOutcome, ToolReads};
use crate::store::memory::InMemoryMemoryCardStore;
use serde_json::json;

const GROUP: &str = "group:20002";
const NOW: f64 = 1_793_000_000_000.0;
const TOPIC: &str = "周末去看展";
const DETAIL: &str = "周六下午那场要提前预约";

fn room(directed: bool, reason: &str) -> Host {
    let mut host = host();
    host.cfg.deliver_outbound = true;
    let msg = line("甲", TOPIC, false, "", NOW)
        .with("atSelf", directed)
        .with("userId", "30003")
        .with("seq", 1.0);
    let mut st = conversation(&host, vec![msg.clone()], vec![msg], reason, NOW);
    // 不能让合成记录的水位领先于展示的消息，否则所有主动发送都会被判陈旧。
    st.set("lastUnreadSeq", Val::Num(1.0));
    host.conversations.insert(GROUP.into(), st);
    host
}

fn send(host: &Host, text: &str) -> Completion {
    let token = host.conversations[GROUP]
        .get("agentToken")
        .to_string_or_empty();
    Completion {
        tool_calls: vec![ToolCall {
            id: "send".into(),
            name: "qq_send_message".into(),
            arguments: json!({"key":GROUP, "token":token, "messages":text}),
        }],
        ..empty_completion()
    }
}

fn prose(text: &str) -> Completion {
    Completion {
        content: text.into(),
        ..empty_completion()
    }
}

fn port() -> MapPort {
    MapPort {
        deliver: true,
        ..MapPort::default()
    }
}

async fn chat(host: &mut Host, answer: Completion) -> (AgentReport, Vec<Outbound>) {
    let mut qq = port();
    let report = run(
        host,
        &mut InMemoryMemoryCardStore::new(),
        GROUP,
        "唤醒",
        &mut Scripted {
            turns: vec![answer],
        },
        &mut qq,
        NOW,
        AgentOptions::default(),
    )
    .await
    .expect_done();
    assert!(report.stopped.is_none(), "{report:?}");
    assert_eq!(report.held, 0);
    (report, qq.sent)
}

#[tokio::test]
async fn an_aside_requires_an_explicit_send_even_for_useful_text() {
    for explicit in [false, true] {
        let mut host = room(false, "probability");
        let answer = if explicit {
            send(&host, DETAIL)
        } else {
            prose(DETAIL)
        };
        let (_, sent) = chat(&mut host, answer).await;
        assert_eq!(sent.len(), usize::from(explicit));
        if explicit {
            assert!(matches!(&sent[0], Outbound::Text { text, .. } if text == DETAIL));
        }
        assert_eq!(
            host.conversations[GROUP]
                .get("lastReadThroughSeq")
                .to_number(),
            1.0
        );
    }
}

async fn first_turn(
    host: &mut Host,
    store: &mut InMemoryMemoryCardStore,
    qq: &mut impl QqPort,
) -> LiveLoop {
    let live = begin_run(host, GROUP, "唤醒", qq, NOW, AgentOptions::default()).await;
    let TurnPrep::NeedCompletion { live, .. } = prep_turn(host, store, qq, live, NOW).await else {
        panic!("应先请求模型");
    };
    *live
}

#[tokio::test]
async fn an_unseen_message_cancels_a_pending_aside_without_losing_the_new_message() {
    let mut host = room(false, "probability");
    let mut qq = port();
    let mut store = InMemoryMemoryCardStore::new();
    let live = first_turn(&mut host, &mut store, &mut qq).await;
    let answer = send(&host, DETAIL);
    another_message(&mut host);
    let result = absorb_completion(
        &mut host,
        &mut store,
        &mut qq,
        live,
        Ok(answer),
        NOW + 200.0,
    )
    .await;
    assert!(qq.sent.is_empty());
    assert!(matches!(result, TurnPrep::Done(report) if report.held == 0));
    let st = &host.conversations[GROUP];
    assert!(!st.get("agentBusy").is_true());
    let last = st.get("unread").as_array().unwrap().last().unwrap();
    assert_eq!(last.get("seq").to_number(), 2.0);
}

fn another_message(host: &mut Host) {
    let st = host.conversations.get_mut(GROUP).unwrap();
    let next = line("乙", "改去爬山了", false, "", NOW + 100.0).with("seq", 2.0);
    for field in ["recentMessages", "unread"] {
        let mut items = st.get(field).as_array().unwrap().to_vec();
        items.push(next.clone());
        st.set(field, Val::Arr(items));
    }
    st.set("lastUnreadSeq", Val::Num(2.0));
}

#[derive(Default)]
struct RecallPort {
    reads: ToolReads,
    events: Vec<String>,
}

impl QqPort for RecallPort {
    fn query<'a>(&'a mut self, _: QqQuery) -> BoxFuture<'a, QqAnswer> {
        Box::pin(async { QqAnswer::Missing })
    }

    fn tool_reads(&mut self) -> Option<&mut ToolReads> {
        Some(&mut self.reads)
    }

    fn supports_typo_recall(&self) -> bool {
        true
    }

    fn deliver<'a>(&'a mut self, item: &'a Outbound) -> BoxFuture<'a, DeliverResult> {
        let Outbound::Text { key, text, .. } = item else {
            panic!("只应发文字")
        };
        assert_eq!(key, GROUP);
        self.events.push(text.clone());
        let message_id = Some(self.events.len() as i64);
        Box::pin(async move { DeliverResult::Sent { message_id } })
    }

    fn recall_typo<'a>(&'a mut self, id: i32) -> BoxFuture<'a, RecallOutcome> {
        self.events.push(format!("撤回{id}"));
        Box::pin(async { RecallOutcome::Recalled })
    }
}

#[tokio::test(start_paused = true)]
async fn typo_resumes_both_text_paths_once_without_reading_later_messages() {
    const TEXT: &str = "我刚才还在想呢";
    const WRONG: &str = "我刚才还再想呢";
    for explicit in [false, true] {
        let base = room(true, "atMention");
        let mut host = Host::new(
            base.pack,
            base.cfg,
            Box::new(crate::rng::SeqRng::new(vec![0.01; 16])),
        );
        host.conversations = base.conversations;
        let mut store = InMemoryMemoryCardStore::new();
        let mut qq = RecallPort::default();
        let run = first_turn(&mut host, &mut store, &mut qq).await;
        let answer = if explicit {
            send(&host, TEXT)
        } else {
            prose(TEXT)
        };
        let TurnPrep::CorrectTypo { pending, live } =
            absorb_completion(&mut host, &mut store, &mut qq, run, Ok(answer), NOW).await
        else {
            panic!("应交还宿主等待撤回，explicit={explicit}")
        };
        assert_eq!(qq.events, [WRONG]);
        let recent = host.conversations[GROUP].get("recentMessages");
        assert_eq!(recent.as_array().unwrap().len(), 1);
        another_message(&mut host);
        let result = pending.recall(&mut qq).await;
        let now = NOW + 4_000.;
        let mut prep = resume_correction(&mut host, &mut store, &mut qq, *live, result, now).await;
        if explicit {
            let TurnPrep::NeedCompletion { request, live } = prep else {
                panic!("应反馈工具回执")
            };
            let mut replies = request.messages.iter().filter(|m| m.tool_call_id == "send");
            let receipt: serde_json::Value =
                serde_json::from_str(&replies.next().unwrap().content).unwrap();
            assert_eq!(receipt["messageIds"], json!(["3"]));
            assert!(replies.next().is_none());
            prep = absorb_completion(
                &mut host,
                &mut store,
                &mut qq,
                *live,
                Ok(empty_completion()),
                now,
            )
            .await;
        }
        assert!(
            matches!(prep, TurnPrep::Done(report) if report.held == 0 && report.stopped.is_none())
        );
        assert_eq!(qq.events, [WRONG, "撤回1", TEXT]);
        let st = &host.conversations[GROUP];
        let recent = st.get("recentMessages").as_array().unwrap();
        assert_eq!(recent.len(), 3);
        assert_eq!(recent[2].get("plain").as_str(), Some(TEXT));
        assert_eq!(recent[2].get("messageId").as_str(), Some("3"));
        assert_eq!(st.get("lastReadThroughSeq").to_number(), 1.);
        let unread = st.get("unread").as_array().unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].get("seq").to_number(), 2.);
    }
}

#[tokio::test]
async fn filler_and_echo_are_skipped_only_when_unaddressed() {
    for text in ["确实！", "周末去看展。"] {
        for directed in [false, true] {
            let mut host = room(directed, "probability");
            let answer = send(&host, text);
            let (_, sent) = chat(&mut host, answer).await;
            assert_eq!(
                sent.len(),
                usize::from(directed),
                "{text}, directed={directed}"
            );
            let st = &host.conversations[GROUP];
            assert_eq!(st.get("lastReadThroughSeq").to_number(), 1.0);
            assert!(st.get("unread").as_array().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn empty_reply_check_skips_the_model_but_a_new_mention_gets_an_answer() {
    let mut host = room(false, "replyCheck:timer");
    let st = host.conversations.get_mut(GROUP).unwrap();
    st.set("unread", Val::Arr(vec![]));
    st.set("lastReadThroughSeq", Val::Num(1.0));
    let (report, sent) = chat(&mut host, prose(DETAIL)).await;
    assert_eq!(report.steps, 0);
    assert!(sent.is_empty());
    assert!(!host.conversations[GROUP].get("agentBusy").is_true());

    let mut host = room(true, "replyCheck:timer");
    let (report, sent) = chat(&mut host, prose(DETAIL)).await;
    assert_eq!(report.steps, 1);
    assert_eq!(sent.len(), 1);
}

#[tokio::test]
async fn only_a_delivered_reply_and_a_fresh_response_shape_the_next_wake() {
    for deliver in [false, true] {
        let mut host = host();
        host.cfg.deliver_outbound = true;
        let mut store = InMemoryMemoryCardStore::new();
        let mut qq = MapPort {
            deliver,
            ..Default::default()
        };
        host.handle_message(&private_msg("周六有空吗"), &mut store, NOW);
        let first = host.pump(NOW + 8_000.0).pop().expect("首次私聊唤醒");
        assert!(!first.prompt.as_ref().unwrap().contains("【互动节奏】"));
        run(
            &mut host,
            &mut store,
            &first.key,
            first.prompt.as_deref().unwrap(),
            &mut Scripted {
                turns: vec![prose("下午有空")],
            },
            &mut qq,
            NOW + 8_000.0,
            AgentOptions::default(),
        )
        .await
        .expect_done();
        assert_eq!(qq.sent.len(), usize::from(deliver));
        let mut followup = private_msg("那去看展吗");
        followup.message_id = 2;
        host.handle_message(&followup, &mut store, NOW + 45_000.0);
        let second = host.pump(NOW + 53_000.0).pop().expect("第二次私聊唤醒");
        assert_eq!(second.key, first.key);
        assert_eq!(
            second.prompt.unwrap().contains("刚和最后发言的人有来有回"),
            deliver
        );
    }
}

#[tokio::test]
async fn a_new_mention_during_observation_gets_a_reply_without_owner_permissions() {
    let mut host = room(false, "probability");
    // 唤醒按主人那条组装，但拿锁时最后一句已经来自群友。
    host.conversations
        .get_mut(GROUP)
        .unwrap()
        .set("wakeOwner", Val::Bool(true));
    let mut qq = port();
    let mut store = InMemoryMemoryCardStore::new();
    let live = begin_run(
        &mut host,
        GROUP,
        "旁听",
        &mut qq,
        NOW,
        AgentOptions::default(),
    )
    .await;
    assert!(!host.owner_present(GROUP));
    // 同样的限制也适用于读工具展示的新一批群消息。
    let st = host.conversations.get_mut(GROUP).unwrap();
    st.set("wakeOwner", Val::Bool(true));
    let mut unread = st.get("unread").as_array().unwrap().to_vec();
    unread.push(
        line("乙", "要提前多久预约", false, "", NOW + 50.0)
            .with("seq", 2.0)
            .with("atSelf", true)
            .with("isOwner", false),
    );
    st.set("unread", Val::Arr(unread));
    st.set("lastUnreadSeq", Val::Num(2.0));
    let observe = Completion {
        tool_calls: vec![ToolCall {
            id: "read".into(),
            name: "qq_get_context_snapshot".into(),
            arguments: json!({"key":GROUP,"token":st.get("agentToken").as_str().unwrap()}),
        }],
        ..empty_completion()
    };
    let next = absorb_completion(
        &mut host,
        &mut store,
        &mut qq,
        live,
        Ok(observe),
        NOW + 100.0,
    )
    .await;
    let TurnPrep::NeedCompletion { live, .. } = next else {
        panic!("应继续回答刚读到的点名")
    };
    assert!(!host.owner_present(GROUP));
    let result = absorb_completion(
        &mut host,
        &mut store,
        &mut qq,
        *live,
        Ok(prose(DETAIL)),
        NOW + 200.0,
    )
    .await;
    assert!(matches!(result, TurnPrep::Done(_)));
    assert_eq!(qq.sent.len(), 1);
    assert_eq!(
        host.conversations[GROUP]
            .get("lastReadThroughSeq")
            .to_number(),
        2.0
    );
}
