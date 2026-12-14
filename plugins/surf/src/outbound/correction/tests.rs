// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use crate::inbound::HostCfg;
use crate::persona::RolePack;
use crate::qq_port::{BoxFuture, QqAnswer, QqQuery};
use crate::rng::SeqRng;
use crate::rollout::RolloutStage;
use crate::social;
use serde_json::json;

const GROUP: &str = "group:42";
const TEXT: &str = "我刚才还在想呢";
const WRONG: &str = "我刚才还再想呢";
const NOW: f64 = 1_793_000_000_000.;

struct Port {
    texts: Vec<String>,
    recalls: Vec<(i32, Instant)>,
    result: RecallOutcome,
    ids: [Option<i64>; 2],
    enabled: bool,
}

impl Default for Port {
    fn default() -> Self {
        Self {
            texts: vec![],
            recalls: vec![],
            result: RecallOutcome::Recalled,
            ids: [Some(31), Some(32)],
            enabled: true,
        }
    }
}

impl QqPort for Port {
    fn query<'a>(&'a mut self, _: QqQuery) -> BoxFuture<'a, QqAnswer> {
        Box::pin(async { QqAnswer::Missing })
    }
    fn supports_typo_recall(&self) -> bool {
        self.enabled
    }
    fn deliver<'a>(&'a mut self, item: &'a Outbound) -> BoxFuture<'a, DeliverResult> {
        let Outbound::Text { text, .. } = item else {
            panic!("只应发送文字")
        };
        let message_id = self.ids[self.texts.len()];
        self.texts.push(text.clone());
        Box::pin(async move { DeliverResult::Sent { message_id } })
    }
    fn recall_typo<'a>(&'a mut self, id: i32) -> BoxFuture<'a, RecallOutcome> {
        self.recalls.push((id, Instant::now()));
        Box::pin(async move {
            if self.result == RecallOutcome::Unknown {
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
            self.result
        })
    }
}

fn host(draw: f64) -> Host {
    with_draws(vec![draw; 16])
}

fn with_draws(draws: Vec<f64>) -> Host {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.self_user_id = "90".into();
    cfg.rollout = RolloutStage::Full;
    cfg.deliver_outbound = true;
    cfg.instant_outbound = true;
    let mut host = Host::new(pack, cfg, Box::new(SeqRng::new(draws)));
    for key in [GROUP, "private:41", "group:43"] {
        let mut st = social::new_conversation(&host.pack);
        st.set(
            "unread",
            Val::from_json(&json!([{"plain":"说说看嘛","seq":1}])),
        );
        st.set("agentToken", Val::str("test-session"));
        host.conversations.insert(key.into(), st);
    }
    host
}

async fn begin_send(h: &mut Host, port: &mut Port, key: &str, now: f64) -> ToolOutcome {
    tools::invoke(
        h,
        port,
        "qq_send_message",
        &json!({"key":key,"token":"test-session","messages":TEXT}),
        now,
    )
    .await
}

async fn send(h: &mut Host, port: &mut Port, key: &str, now: f64) -> ToolOutcome {
    let start = Instant::now();
    let outcome = begin_send(h, port, key, now).await;
    if let Some(pending) = outcome.correction {
        let result = pending.recall(port).await;
        result
            .finish(h, port, now + start.elapsed().as_secs_f64() * 1000.)
            .await
    } else {
        outcome
    }
}

#[tokio::test(start_paused = true)]
async fn confirmed_recall_replaces_history_and_cannot_be_backfilled() {
    let mut h = host(0.);
    let mut port = Port::default();
    let start = Instant::now();
    let result = send(&mut h, &mut port, GROUP, NOW).await;
    assert!(!result.is_error, "{:?}", result.value);
    assert_eq!(port.texts, [WRONG, TEXT]);
    assert_eq!(port.recalls, [(31, start + Duration::from_secs(1))]);
    assert_eq!(result.value.get("messageIds").to_json(), json!(["32"]));
    let st = &h.conversations[GROUP];
    assert_eq!(array(st.get("sendTimes")).len(), 2);
    assert!(array(st.get("heldSendTimes")).is_empty());
    assert_eq!(st.get("tokenTurnSent").to_number(), 1.);
    let recent = array(st.get("recentMessages"));
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].get("plain").as_str(), Some(TEXT));
    let saved = social::export_conversation(st);
    let mut restored = host(0.);
    restored.restore_conversation(GROUP, saved, NOW + 2000.);
    let raw = Val::from_json(&json!([
        {"message_id":31,"user_id":90,"time":NOW,"raw_message":WRONG},
        {"message_id":33,"user_id":90,"time":NOW+10.,"raw_message":"别的消息"}
    ]));
    let applied = crate::loops::apply_history(
        &mut restored,
        GROUP,
        &raw,
        NOW - 1000.,
        NOW + 2000.,
        &Default::default(),
    );
    assert_eq!(applied.summary.self_count, 1.);
    assert!(
        !restored.conversations[GROUP]
            .get("recentMessages")
            .to_json_string()
            .contains(WRONG)
    );
}

#[tokio::test(start_paused = true)]
async fn rejected_or_timed_out_recall_only_sends_the_word() {
    for result in [RecallOutcome::Rejected, RecallOutcome::Unknown] {
        let mut h = host(0.);
        let mut port = Port {
            result,
            ..Default::default()
        };
        let start = Instant::now();
        let out = send(&mut h, &mut port, GROUP, NOW).await;
        assert_eq!(port.recalls.len(), 1);
        assert_eq!(port.texts, [WRONG, "*还在"]);
        assert!(start.elapsed() <= Duration::from_secs(3));
        assert_eq!(out.value.get("messageIds").to_json(), json!(["31", "32"]));
        let item = latest_any(&h, GROUP).unwrap();
        assert_eq!(item.get("messages").to_json(), json!([WRONG, "*还在"]));
        assert_eq!(array(h.conversations[GROUP].get("recentMessages")).len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn invalid_receipts_never_recall_or_replay() {
    for first in [None, Some(0), Some(-1), Some(i64::MAX)] {
        let mut h = host(0.);
        let mut port = Port {
            ids: [first, Some(32)],
            ..Default::default()
        };
        let outcome = send(&mut h, &mut port, GROUP, NOW).await;
        assert!(outcome.is_error && outcome.settle_turn);
        assert_eq!(port.texts, [WRONG]);
        assert!(port.recalls.is_empty());
        assert!(latest_held(&h, GROUP).is_none());
    }
    let mut h = host(0.);
    let mut port = Port {
        ids: [Some(31), None],
        ..Default::default()
    };
    assert!(send(&mut h, &mut port, GROUP, NOW).await.is_error);
    assert_eq!(port.texts, [WRONG, TEXT]);
    assert!(array(h.conversations[GROUP].get("recentMessages")).is_empty());
    assert!(latest_held(&h, GROUP).is_none());
}

#[tokio::test(start_paused = true)]
async fn slips_obey_probability_room_cooldown_and_budget() {
    let mut h = with_draws(vec![0.01999, 0.99999]);
    let mut port = Port::default();
    let start = Instant::now();
    send(&mut h, &mut port, GROUP, NOW).await;
    assert_eq!(port.texts, [WRONG, TEXT]);
    assert_eq!(port.recalls, [(31, start + Duration::from_secs(3))]);
    let saved = social::export_conversation(&h.conversations[GROUP]);
    for (key, delta, expected) in [
        (GROUP, 86_399_999., TEXT),
        (GROUP, 86_400_000., WRONG),
        ("group:43", 1., WRONG),
    ] {
        let mut restored = host(0.);
        restored.restore_conversation(GROUP, saved.clone(), NOW + delta);
        let mut port = Port::default();
        send(&mut restored, &mut port, key, NOW + delta).await;
        assert_eq!(port.texts[0], expected);
    }
    for (draw, used, words, enabled, key) in [
        (0.02, 0, "哈哈", true, GROUP),
        (0., 7, "哈哈", true, GROUP),
        (0., 0, "要住院了", true, GROUP),
        (0., 0, "哈哈", false, GROUP),
        (0., 0, "哈哈", true, "private:41"),
    ] {
        let mut h = host(draw);
        let st = h.conversations.get_mut(key).unwrap();
        st.set("sendTimes", Val::Arr(vec![Val::Num(NOW - 10.); used]));
        st.set("unread", Val::from_json(&json!([{"plain":words}])));
        let mut port = Port {
            enabled,
            ..Default::default()
        };
        send(&mut h, &mut port, key, NOW).await;
        assert_eq!(port.texts, [TEXT]);
    }
}

#[tokio::test(start_paused = true)]
async fn only_unadorned_chat_can_start_a_correction() {
    use crate::store::memory::InMemoryMemoryCardStore;
    use tools::TurnMode::{Background, Chat};
    for (mode, name, extra, eligible) in [
        (Chat, "qq_send_group_message", json!({}), true),
        (Chat, "qq_send_message", json!({"atUserId":"41"}), false),
        (
            Chat,
            "qq_send_message",
            json!({"replyToMessageId":"1"}),
            false,
        ),
        (Chat, "qq_send_burst", json!({}), false),
        (Background, "qq_send_message", json!({}), false),
    ] {
        let mut h = host(0.);
        h.conversations.get_mut(GROUP).unwrap().set(
            "recentMessages",
            Val::from_json(&json!([{"plain":"说说看嘛","messageId":"1"}])),
        );
        let mut port = Port::default();
        let mut args = json!({"key":GROUP,"token":"test-session","messages":[TEXT]});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let outcome = tools::invoke_with_store(
            &mut h,
            &mut InMemoryMemoryCardStore::new(),
            &mut port,
            name,
            &args,
            NOW,
            mode,
        )
        .await;
        assert!(!outcome.is_error, "{name}: {:?}", outcome.value);
        assert_eq!(outcome.correction.is_some(), eligible, "{name}");
        assert_eq!(port.texts, [if eligible { WRONG } else { TEXT }]);
    }
    let mut h = host(0.);
    let mut port = Port::default();
    let outcome = tools::deliver_plain(&mut h, &mut port, GROUP, TEXT, NOW).await;
    assert!(!outcome.is_error && outcome.correction.is_none());
    assert_eq!(port.texts, [TEXT]);
}

#[tokio::test(start_paused = true)]
async fn revoked_access_stops_followup_and_keeps_other_queue_entries() {
    let mut h = host(0.);
    let mut port = Port::default();
    let pending = begin_send(&mut h, &mut port, GROUP, NOW)
        .await
        .correction
        .unwrap();
    let st = h.conversations.get_mut(GROUP).unwrap();
    let mut queue = array(st.get("heldOutbound"));
    queue.push(Val::obj().with("status", "held").with("kind", "sticker"));
    st.set("heldOutbound", Val::Arr(queue));
    h.cfg.paused = true;
    let result = pending.recall(&mut port).await;
    let outcome = result.finish(&mut h, &mut port, NOW + 1000.).await;
    assert!(outcome.is_error && outcome.settle_turn);
    assert_eq!(port.texts, [WRONG]);
    assert_eq!(
        latest_held(&h, GROUP).unwrap().get("kind").as_str(),
        Some("sticker")
    );
    assert!(array(h.conversations[GROUP].get("heldSendTimes")).is_empty());
}
