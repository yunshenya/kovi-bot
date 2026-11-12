// SPDX-License-Identifier: GPL-3.0-only
//! Image-only and quoted QQ pictures reach the surf wake as bytes on the
//! user message. The tool-calling client turns those bytes into `image_url`
//! parts when `supports_vision` is on. No separate caption call lives here.

use std::time::Duration;

use surf::agent::{Completer, Completion, CompletionRequest, ProviderUsage, ToolCall, run};
use surf::inbound::{Host, HostCfg};
use surf::js::Val;
use surf::persona::RolePack;
use surf::qq_port::{BoxFuture, IMAGE_BUDGET_ERROR, ImageBytes, QqAnswer, QqPort, QqQuery};
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::store::memory::InMemoryMemoryCardStore;

/// 1x1 PNG. The port returns these bytes; the model client wraps them as a
/// data URL. Nothing here downloads a picture.
const TINY_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="; // pragma: allowlist secret (1x1 PNG test fixture)

/// 直接调 `load_wake_images` 时给的整轮预载预算；和线上 `WakeBudget::image` 同量级。
const FETCH_BUDGET: Duration = Duration::from_secs(4);

struct Recording {
    seen: Vec<Vec<ImageBytes>>,
    /// The current user turn of each completion (history ignored).
    current: Vec<String>,
    /// All `role: "tool"` bodies in each request, joined verbatim.
    tool_results: Vec<String>,
    turns: Vec<Completion>,
}

impl Completer for Recording {
    fn complete<'a>(
        &'a mut self,
        request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>> {
        let user = request
            .messages
            .iter()
            .rfind(|message| message.role == "user");
        let images = user
            .map(|message| message.images.clone())
            .unwrap_or_default();
        self.seen.push(images);
        self.current.push(
            user.map(|message| message.content.clone())
                .unwrap_or_default(),
        );
        self.tool_results.push(
            request
                .messages
                .iter()
                .filter(|message| message.role == "tool")
                .map(|message| message.content.clone())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let next = if self.turns.is_empty() {
            Completion {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
                model: "deepseek-flash".into(),
            }
        } else {
            self.turns.remove(0)
        };
        Box::pin(async move { Ok(next) })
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

fn image_segment(file: &str) -> Val {
    Val::obj()
        .with("type", "image")
        .with("data", Val::obj().with("file", file).with("url", ""))
}

fn image_media(file: &str) -> Val {
    Val::obj()
        .with("kind", "image")
        .with("file", file)
        .with("url", "")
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

struct BudgetPort {
    left: usize,
}

impl QqPort for BudgetPort {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer> {
        let answer = match query {
            QqQuery::Image { .. } => {
                if self.left == 0 {
                    QqAnswer::Error(IMAGE_BUDGET_ERROR.into())
                } else {
                    self.left -= 1;
                    QqAnswer::Image {
                        mime: "image/png".into(),
                        base64: TINY_PNG.into(),
                    }
                }
            }
            _ => QqAnswer::Missing,
        };
        Box::pin(async move { answer })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn image_only_private_message_wakes_and_its_bytes_ride_the_user_message() {
    let mut host = host();
    let mut picture = message(Kind::Private, 10001, 10001, "", true);
    picture.message_id = 42;
    picture.segments = Val::Arr(vec![image_segment("pic-1")]);
    let (key, prompt, now) = wake(&mut host, &picture);
    assert_eq!(key, "private:10001");

    let mut port = surf::qq_port::MapPort::default();
    port.images
        .insert("pic-1".into(), ("image/png".into(), TINY_PNG.into()));
    let mut completer = Recording {
        seen: Vec::new(),
        current: Vec::new(),
        tool_results: Vec::new(),
        turns: Vec::new(),
    };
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
        completer.current[0].contains("[图片]"),
        "image-only line keeps its marker: {}",
        completer.current[0]
    );
    let images = &completer.seen[0];
    assert_eq!(images.len(), 1, "{images:?}");
    assert_eq!(images[0].mime, "image/png");
    assert_eq!(images[0].base64, TINY_PNG);
}

#[tokio::test(flavor = "multi_thread")]
async fn quoted_image_is_loaded_with_get_msg_and_a_face_is_not() {
    let mut host = host();
    let mut msg = message(Kind::Group, 42, 10002, "芸汐看这张", false);
    msg.message_id = 8;
    msg.segments = Val::Arr(vec![
        Val::obj()
            .with("type", "reply")
            .with("data", Val::obj().with("id", 77_i64)),
        Val::obj()
            .with("type", "face")
            .with("data", Val::obj().with("id", "123")),
    ]);
    let (key, prompt, now) = wake(&mut host, &msg);
    let mut port = surf::qq_port::MapPort::default();
    port.messages.insert(
        77,
        serde_json::json!({
            "message_id": 77,
            "message": [
                {"type": "image", "data": {"file": "quoted-img", "url": ""}},
                {"type": "mface", "data": {"file": "mall-sticker", "url": ""}}
            ]
        }),
    );
    port.images
        .insert("quoted-img".into(), ("image/png".into(), TINY_PNG.into()));
    port.images.insert(
        "mall-sticker".into(),
        ("image/png".into(), "bWFsbA==".into()),
    );
    let mut completer = Recording {
        seen: Vec::new(),
        current: Vec::new(),
        tool_results: Vec::new(),
        turns: Vec::new(),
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
    assert_eq!(completer.seen[0].len(), 1);
    assert_eq!(completer.seen[0][0].base64, TINY_PNG);
}

#[tokio::test(flavor = "multi_thread")]
async fn qq_get_message_images_supplies_bytes_for_a_later_completion() {
    let mut host = host();
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = surf::qq_port::MapPort::default();
    port.messages.insert(
        9,
        serde_json::json!({
            "message": [{"type": "image", "data": {"file": "later-img", "url": ""}}]
        }),
    );
    port.images
        .insert("later-img".into(), ("image/png".into(), TINY_PNG.into()));
    let mut completer = Recording {
        seen: Vec::new(),
        current: Vec::new(),
        tool_results: Vec::new(),
        turns: vec![Completion {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "img".into(),
                name: "qq_get_message_images".into(),
                arguments: serde_json::json!({
                    "key": key,
                    "token": tok,
                    "messageId": "9"
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(ProviderUsage {
                prompt_tokens: 10.0,
                completion_tokens: 5.0,
                cached_tokens: 0.0,
            }),
            model: "deepseek-flash".into(),
        }],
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
        completer.seen[0].is_empty(),
        "the wake itself had no picture"
    );
    assert_eq!(completer.seen[1][0].base64, TINY_PNG);
}

/// 2026-11-10 线上事故：`qq_get_message_images` 把整张图的 base64 原样放进工具
/// 结果，模型端点把 base64 当正文计 token（8 MiB ≈ 280 万），同一份字节又作为
/// `image_url` 附件进了一次，请求到 5,514,572 token 被 400 拒绝。字节只能走
/// `ToolOutcome::images` 侧通道，模型看到的结果里只留 mime/字节数。
#[tokio::test(flavor = "multi_thread")]
async fn message_images_tool_result_carries_no_base64() {
    let mut host = host();
    let msg = message(Kind::Group, 42, 10002, "芸汐在吗", false);
    let (key, prompt, now) = wake(&mut host, &msg);
    let tok = token(&host, &key);
    let mut port = surf::qq_port::MapPort::default();
    port.messages.insert(
        9,
        serde_json::json!({
            "message": [{"type": "image", "data": {"file": "later-img", "url": ""}}]
        }),
    );
    port.images
        .insert("later-img".into(), ("image/png".into(), TINY_PNG.into()));
    let mut completer = Recording {
        seen: Vec::new(),
        current: Vec::new(),
        tool_results: Vec::new(),
        turns: vec![Completion {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "img".into(),
                name: "qq_get_message_images".into(),
                arguments: serde_json::json!({
                    "key": key,
                    "token": tok,
                    "messageId": "9"
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: None,
            model: "deepseek-flash".into(),
        }],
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

    let tool_result = &completer.tool_results[1];
    assert!(
        tool_result.contains("\"imageBytes\":true"),
        "工具结果应说明拿到了字节：{tool_result}"
    );
    assert!(
        !tool_result.contains(TINY_PNG),
        "工具结果里不该出现图片 base64：{tool_result}"
    );
    // 字节仍然要挂到视觉输入上——侧通道不能被砍掉。
    assert_eq!(completer.seen[1][0].base64, TINY_PNG);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_port_image_budget_stops_further_fetches() {
    let mut host = host();
    let mut msg = message(Kind::Group, 42, 10002, "芸汐两张图", false);
    msg.segments = Val::Arr(vec![image_segment("a"), image_segment("b")]);
    let (key, prompt, now) = wake(&mut host, &msg);
    let mut completer = Recording {
        seen: Vec::new(),
        current: Vec::new(),
        tool_results: Vec::new(),
        turns: Vec::new(),
    };
    run(
        &mut host,
        &mut surf::store::memory::InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut BudgetPort { left: 1 },
        now,
        surf::agent::AgentOptions::default(),
    )
    .await
    .expect_done();
    assert_eq!(completer.seen[0].len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn vision_attachment_stays_off_unless_the_host_asks_for_it() {
    let mut host = host();
    host.cfg.attach_inbound_images = false;
    let mut picture = message(Kind::Private, 10001, 10001, "", true);
    picture.segments = Val::Arr(vec![image_segment("pic-1")]);
    let (key, prompt, now) = wake(&mut host, &picture);
    let mut port = surf::qq_port::MapPort::default();
    port.images
        .insert("pic-1".into(), ("image/png".into(), TINY_PNG.into()));
    let mut completer = Recording {
        seen: Vec::new(),
        current: Vec::new(),
        tool_results: Vec::new(),
        turns: Vec::new(),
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
    assert!(completer.seen[0].is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn wake_prefers_newest_message_images_when_budget_is_tight() {
    let mut host = host();
    let key = "group:42";
    let mut st = surf::js::Val::obj();
    st.set(
        "unread",
        surf::js::Val::Arr(vec![
            surf::js::Val::obj()
                .with("seq", 1_i64)
                .with("messageId", "1")
                .with(
                    "media",
                    surf::js::Val::Arr(vec![
                        surf::js::Val::obj()
                            .with("kind", "image")
                            .with("file", "old-pic")
                            .with("url", ""),
                    ]),
                ),
            surf::js::Val::obj()
                .with("seq", 2_i64)
                .with("messageId", "2")
                .with(
                    "media",
                    surf::js::Val::Arr(vec![
                        surf::js::Val::obj()
                            .with("kind", "image")
                            .with("file", "new-pic")
                            .with("url", ""),
                    ]),
                ),
        ]),
    );
    host.conversations.insert(key.into(), st);

    // BudgetPort returns success for the first Image query only.
    let mut port = BudgetPort { left: 1 };
    let images =
        surf::tools::load_wake_images(&mut host, &mut port, key, 1_000.0, FETCH_BUDGET).await;
    assert_eq!(images.len(), 1);
    let ids = host
        .conversations
        .get(key)
        .unwrap()
        .get("wakeAttachedImageMessageIds");
    let ids: Vec<_> = ids.as_array().unwrap_or(&[]).to_vec();
    assert_eq!(
        ids.iter()
            .map(|v| v.to_string_or_empty())
            .collect::<Vec<_>>(),
        vec!["2".to_string()],
        "newest message should win the single wake slot, got {ids:?}"
    );
}

/// 模型看到的图片顺序必须和消息顺序一致。2026-11-06 16:56：先发的柴犬、
/// 后发的灵梦，回复却说「第一张是灵梦，第二张是柴犬」——`load_wake_images`
/// 为了限额把消息倒序取图，返回的数组也跟着倒序了。
///
/// 变异：去掉最后的 `fetched.sort_by_key(...)` ⇒ 红。
#[tokio::test(flavor = "multi_thread")]
async fn wake_attaches_images_in_message_order() {
    let mut host = host();
    let key = "group:42";
    let mut st = Val::obj();
    st.set(
        "unread",
        Val::Arr(vec![
            Val::obj().with("seq", 1_i64).with("messageId", "1").with(
                "media",
                Val::Arr(vec![image_media("first-a"), image_media("first-b")]),
            ),
            Val::obj()
                .with("seq", 2_i64)
                .with("messageId", "2")
                .with("media", Val::Arr(vec![image_media("second")])),
        ]),
    );
    host.conversations.insert(key.into(), st);

    let mut port = surf::qq_port::MapPort::default();
    port.images
        .insert("first-a".into(), ("image/png".into(), "FIRST-A".into()));
    port.images
        .insert("first-b".into(), ("image/png".into(), "FIRST-B".into()));
    port.images
        .insert("second".into(), ("image/png".into(), "SECOND".into()));

    let images =
        surf::tools::load_wake_images(&mut host, &mut port, key, 1_000.0, FETCH_BUDGET).await;
    assert_eq!(
        images
            .iter()
            .map(|image| image.image.base64.as_str())
            .collect::<Vec<_>>(),
        vec!["FIRST-A", "FIRST-B", "SECOND"],
        "图片顺序必须跟消息顺序一致，不能为了限额把消息倒序后直接交给模型"
    );
}

/// 每次都慢吞吞、最后什么也给不出来的图片端口；记下被问了几次。
struct SlowImagePort {
    queries: usize,
}

impl QqPort for SlowImagePort {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer> {
        if matches!(query, QqQuery::Image { .. }) {
            self.queries += 1;
        }
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            QqAnswer::Missing
        })
    }
}

/// 拉失败的图要短期记住：同一张坏图不该让每次唤醒都白等一遍。
/// 2026-11-12 09:44 群 784469488：两张十分钟前的旧图把 4s 预算吃光，
/// 整轮 @ 被丢；没有这条缓存，之后每次唤醒还得再赔一次等待。
///
/// 变异：去掉 `wake_image_failure_active` 检查 ⇒ 第二次仍会去拉，红。
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_wake_image_is_not_fetched_again_right_away() {
    let mut host = host();
    let key = "group:42";
    let mut st = Val::obj();
    st.set(
        "unread",
        Val::Arr(vec![
            Val::obj()
                .with("seq", 1_i64)
                .with("messageId", "1")
                .with("media", Val::Arr(vec![image_media("bad-pic")])),
        ]),
    );
    host.conversations.insert(key.into(), st);

    let mut port = SlowImagePort { queries: 0 };
    let now = 1_000.0;
    // 预算至少够 `WAKE_IMAGE_FAILURE_MIN_WAIT`：只等到几毫秒的超时不算
    // “这张图拉不动”，那种情况下不写黑名单。
    let budget = Duration::from_millis(700);
    let first = surf::tools::load_wake_images(&mut host, &mut port, key, now, budget).await;
    assert!(first.is_empty(), "超时的图不能进上下文");
    assert_eq!(port.queries, 1);

    let second =
        surf::tools::load_wake_images(&mut host, &mut port, key, now + 1_000.0, budget).await;
    assert!(second.is_empty());
    assert_eq!(port.queries, 1, "失败过的图在黑名单期内不该再拉一遍");
}

#[tokio::test(flavor = "multi_thread")]
async fn qq_get_message_images_reports_already_in_context_without_refetch() {
    let mut host = host();
    let mut picture = message(Kind::Private, 10001, 10001, "", true);
    picture.message_id = 42;
    picture.segments = Val::Arr(vec![image_segment("pic-1")]);
    let (key, prompt, now) = wake(&mut host, &picture);
    let tok = token(&host, &key);
    let mut port = surf::qq_port::MapPort::default();
    port.images
        .insert("pic-1".into(), ("image/png".into(), TINY_PNG.into()));
    let mut completer = Recording {
        seen: Vec::new(),
        current: Vec::new(),
        tool_results: Vec::new(),
        turns: vec![Completion {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "img".into(),
                name: "qq_get_message_images".into(),
                arguments: serde_json::json!({
                    "key": key,
                    "token": tok,
                    "messageId": "42"
                }),
            }],
            finish_reason: Some("tool_calls".into()),
            usage: Some(ProviderUsage {
                prompt_tokens: 10.0,
                completion_tokens: 5.0,
                cached_tokens: 0.0,
            }),
            model: "deepseek-flash".into(),
        }],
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
    // Wake attached the picture; second completion still has it.
    assert_eq!(completer.seen[0].len(), 1);
    assert_eq!(completer.seen[1].len(), 1);
}

/// 图片跟着原消息走：甲发的图只挂在甲那条消息的 turn 上，不能因为乙最后
/// 说话就挂到乙身上。2026-11-06 17:44 的「你那五张」就是这里错的。
///
/// 变异：把 `current_block` 的图片分支去掉（全部合并）⇒ 红。
#[derive(Default)]
struct UserTurns {
    turns: Vec<(String, Vec<ImageBytes>)>,
}

impl Completer for UserTurns {
    fn complete<'a>(
        &'a mut self,
        request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>> {
        self.turns = request
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .map(|message| (message.content.clone(), message.images.clone()))
            .collect();
        Box::pin(async {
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

#[tokio::test(flavor = "multi_thread")]
async fn wake_attaches_images_to_the_message_that_carried_them() {
    let mut host = host();
    let now = 1_793_000_000_000.0;
    let mut image = message(Kind::Group, 42, 10002, "", false);
    image.message_id = 1;
    image.segments = Val::Arr(vec![image_segment("pic-a")]);
    let mut text = message(Kind::Group, 42, 10003, "芸汐看这张", false);
    text.display_name = "乙".into();
    text.message_id = 2;
    text.quote_target_is_self = true;

    let mut store = InMemoryMemoryCardStore::new();
    let first = host.handle_message(&image, &mut store, now);
    assert!(
        !matches!(first.decision, Decision::Wake { .. }),
        "the image alone should not wake her"
    );
    let second = host.handle_message(&text, &mut store, now + 1_000.0);
    assert!(
        matches!(second.decision, Decision::Wake { .. }),
        "the text mention should wake her"
    );
    let fired = host.pump(now + 9_000.0);
    assert_eq!(fired.len(), 1);
    let key = fired[0].key.clone();
    let prompt = fired[0].prompt.clone().expect("wake prompt");

    let mut port = surf::qq_port::MapPort::default();
    port.images
        .insert("pic-a".into(), ("image/png".into(), TINY_PNG.into()));
    let mut completer = UserTurns::default();
    run(
        &mut host,
        &mut InMemoryMemoryCardStore::new(),
        &key,
        &prompt,
        &mut completer,
        &mut port,
        now + 9_000.0,
        surf::agent::AgentOptions::default(),
    )
    .await
    .expect_done();

    let image_turn = completer
        .turns
        .iter()
        .find(|(content, _)| content.contains("[甲]"))
        .expect("the image message keeps its own turn");
    assert_eq!(image_turn.1.len(), 1, "甲's image belongs to 甲's turn");
    let last = completer.turns.last().expect("a current turn");
    assert!(last.0.contains("[乙]"), "last turn is 乙's text: {last:?}");
    assert!(
        last.1.is_empty(),
        "乙's text turn must not inherit 甲's image: {last:?}"
    );
}
