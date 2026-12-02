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
    assert!(sent_texts(&port).is_empty());
    assert_eq!(unread_len(&host, &key).await, 1, "没说话就不该把未读标掉");
}

/// 模型把 `[表情包:…]` 当成“发表情”的语法写进正文时，标记不能当台词发出去。
/// 真实事故：2026-11-05 09:44 group:641996763，那一轮 `tool_calls=0`，
/// 整行 `[表情包:灰棕发兽耳少女死鱼眼面无表情] 乱说的…` 被当成文本发进了群。
#[tokio::test(flavor = "multi_thread")]
async fn a_marker_the_model_wrote_itself_is_not_sent_as_text() {
    let mut host = host();
    let (key, prompt, now) = wake(&mut host, "在吗");
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![text_only(
            "[表情包:灰棕发兽耳少女死鱼眼面无表情] 乱说的那就等小猫修好了再看呗",
        )],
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
    assert_eq!(sent_texts(&port), ["乱说的那就等小猫修好了再看呗"]);
}

/// 只有标记、没有台词：不发明空气泡，也不算“这一轮已经开过口”。
#[tokio::test(flavor = "multi_thread")]
async fn a_marker_only_reply_sends_nothing() {
    let mut host = host();
    let (key, prompt, now) = wake(&mut host, "在吗");
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![text_only("[表情包:猫耳害羞趴趴]")],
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
    assert!(sent_texts(&port).is_empty(), "只有标记时不该发消息");
}

/// 真表情发送成功后，历史里只留中性标记 `[表情]`。带标签的
/// `[表情包:{label}]` 会被模型当成可照抄的语法（上一条测试守的就是这个后果）。
/// 标签仍然留在 `sticker.desc` 里。
#[tokio::test(flavor = "multi_thread")]
async fn a_real_sticker_is_recorded_as_a_neutral_marker() {
    let mut host = host();
    host.stickers = vec![
        Val::obj()
            .with("id", "s1")
            .with("no", 1.0)
            .with("desc", "猫耳害羞趴趴")
            .with("file", "base64://QUJD"),
    ];
    let (key, prompt, now) = wake(&mut host, "来张表情");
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
                    name: "qq_send_sticker".into(),
                    arguments: json!({"key": key, "token": tok, "stickerId": "#01"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            },
            text_only("怎么样"),
        ],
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
    assert!(
        port.sent
            .iter()
            .any(|item| matches!(item, Outbound::Sticker { .. })),
        "表情没走 sticker 投递：{:?}",
        port.sent
    );
    let recent = host.conversations.get(&key).unwrap().get("recentMessages");
    let texts: Vec<String> = recent
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.get("text").to_string_or_empty())
        .collect();
    assert!(
        texts.iter().any(|text| text == "[表情]"),
        "表情历史应当记成中性标记：{texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("表情包")),
        "历史里不该再出现可照抄的 [表情包:标签]：{texts:?}"
    );
    let sticker = recent
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m.get("text").to_string_or_empty() == "[表情]")
        .unwrap();
    assert_eq!(
        sticker.get("sticker").get("desc").to_string_or_empty(),
        "猫耳害羞趴趴"
    );
}

/// 主人私聊不受「今日花费」闸约束：2026-12-01 18:22 主人在私聊要一句语音，
/// 被 ¥8/日 的成本闸拦在唤醒之前，他以为语音坏了。
///
/// 这条同时盯住两处：唤醒判定（`Host::cost_bypass`）和一轮之内的
/// `TURN_BUDGET_EXHAUSTED`——只放开前者，她会在第一轮后被腰斩，仍然没回。
/// 变异：去掉任一处的 bypass ⇒ 这里拿不到回复。
#[tokio::test(flavor = "multi_thread")]
async fn owner_private_still_replies_when_daily_cost_is_exhausted() {
    let mut host = host();
    host.cfg.daily_cost_cny = 99.0;
    let (key, prompt, now) = wake(&mut host, "发一句语音");
    let mut port = MapPort {
        deliver: true,
        ..MapPort::default()
    };
    let mut completer = Scripted {
        turns: vec![text_only("嗯，我说一句。")],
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
    assert_eq!(sent_texts(&port), ["嗯，我说一句。"]);
}

/// 花费豁免只给主人：陌生人私聊照样停在成本闸上，别把预算的口子开到所有人。
#[tokio::test(flavor = "multi_thread")]
async fn stranger_private_is_still_stopped_by_the_cost_cap() {
    let mut host = host();
    host.cfg.daily_cost_cny = 99.0;
    let mut msg = message("在吗");
    msg.conversation_id = 20002;
    msg.user_id = 20002;
    msg.is_owner = false;
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let _ = host.handle_message(&msg, &mut store, now);
    let fired = host.pump(now + 8_000.0);
    assert_eq!(fired.len(), 1);
    assert!(
        matches!(
            fired[0].decision,
            Decision::Blocked {
                gate: "tokenGuard",
                ..
            }
        ),
        "{:?}",
        fired[0].decision
    );
}

/// 跨天之后昨天累计的 ¥99 不能继续拦今天：闸门必须读滚动后的值。
///
/// 变异：把 `Host::fire` 里的 `self.cfg.daily_cost(now)` 改回直接读
/// `self.cfg.daily_cost_cny` ⇒ 本条红（2026-12-01 的 ¥8.01 就是这种读法）。
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_cost_day_does_not_block_today() {
    let mut host = host();
    host.cfg.daily_cost_cny = 99.0;
    host.cfg.cost_day = Some("1970-01-01".to_string());
    let mut msg = message("在吗");
    msg.conversation_id = 20002;
    msg.user_id = 20002;
    msg.is_owner = false;
    let mut store = InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let _ = host.handle_message(&msg, &mut store, now);
    let fired = host.pump(now + 8_000.0);
    assert_eq!(fired.len(), 1);
    assert!(
        !matches!(
            fired[0].decision,
            Decision::Blocked {
                gate: "tokenGuard",
                ..
            }
        ),
        "{:?}",
        fired[0].decision
    );
}
