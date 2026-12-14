//! 向 QQ 发送一条消息的通道：请求入队、有界等待回执、群发送退避记账。
//!
//! 这条通道原先长在 legacy 回合模块里，surf 经 `host::transport` 复用它；
//! legacy 回合退役后实现落在 `host`，不再依赖任何回合状态机。

use kovi::bot::SendApi;
use kovi::tokio::sync::{mpsc, oneshot};
use kovi::types::ApiAndOneshot;
use kovi::{ApiReturn, Message, RuntimeBot};
use serde_json::{Value, json};
use std::time::Duration;

/// 一条消息的去处。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageDestination {
    Group(i64),
    Private(i64),
}

/// A request that cannot enter Kovi's API queue is safe to fail as unavailable:
/// dropping the timed-out send future guarantees that it was not accepted.
const API_REQUEST_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(5);

/// Once a `send_msg` request enters Kovi's API queue, a missing response does
/// not prove that OneBot rejected it. Bound the wait so a stuck websocket
/// cannot pin a reply worker forever, while retaining the indeterminate
/// delivery semantics that prevent an automatic duplicate send.
const API_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct MessageTransport<'a> {
    bot: &'a RuntimeBot,
}

#[derive(Debug)]
pub(crate) enum MessageTransportError {
    Unavailable,
    Rejected(ApiReturn),
    Indeterminate(ApiReturn),
    IndeterminateNoResponse,
    IndeterminateTimeout,
    /// 该群处于发送被拒退避中(QQ 禁言/风控),发送被本地跳过。
    GroupSendDenied {
        group_id: i64,
    },
}

impl MessageTransportError {
    pub(crate) const fn is_indeterminate(&self) -> bool {
        matches!(
            self,
            Self::Indeterminate(_) | Self::IndeterminateNoResponse | Self::IndeterminateTimeout
        )
    }
}

impl std::fmt::Display for MessageTransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("Kovi API request queue is unavailable"),
            Self::IndeterminateNoResponse => {
                formatter.write_str("Kovi API response channel closed after request enqueue")
            }
            Self::IndeterminateTimeout => formatter.write_str(
                "Kovi API response timed out after request enqueue; delivery outcome is indeterminate",
            ),
            Self::GroupSendDenied { group_id } => {
                write!(formatter, "group {group_id} is in send-denied backoff")
            }
            Self::Rejected(response) | Self::Indeterminate(response) => write!(
                formatter,
                "status={} retcode={} data={} echo={}",
                response.status, response.retcode, response.data, response.echo
            ),
        }
    }
}

async fn request_api_response(
    api_tx: &mpsc::Sender<ApiAndOneshot>,
    request: SendApi,
) -> Result<ApiReturn, MessageTransportError> {
    request_api_response_with_timeouts(
        api_tx,
        request,
        API_REQUEST_ENQUEUE_TIMEOUT,
        API_RESPONSE_TIMEOUT,
    )
    .await
}

/// 发一次 `send_msg`，并把结果记进**群发送退避**，然后原样返回结果。
///
/// 收 `api_tx` 而不是 `&RuntimeBot`，是为了这段记账**能被测到**：`RuntimeBot` 的
/// `api_tx` 在 kovi 里是 `pub(crate)`，测试里造不出来；而这段记账正是本模块出过
/// 两次错的地方，两次都无声：
///
/// 1. **记账写在 `?` 后面**。平台拒绝时 `request_api_response` 回的是
///    `Err(Rejected)`（kovi 只在 `status.to_lowercase() == "ok"` 时才给 `Ok`），
///    `?` 直接返回 ⇒ 那一支**永远走不到** ⇒ Host 链路的退避账从不武装，
///    被禁言时仍反复尝试发送——正是本模块头注释说它要治的现象。
/// 2. **剩下的那一支比的是 `response.status != "ok"`（大小写敏感）**。
///    平台回 `OK`/`Ok` 时它成立，于是一次**成功**的发送给整群压上 60 秒退避，
///    随后非管理员的消息被静默跳过。状态大小写由 kovi 判断，这里还要核对返回码。
async fn send_msg_with_backoff_bookkeeping(
    api_tx: &mpsc::Sender<ApiAndOneshot>,
    destination: MessageDestination,
    params: Value,
) -> Result<ApiReturn, MessageTransportError> {
    let outcome = match request_api_response(api_tx, SendApi::new("send_msg", params)).await {
        // kovi 只按 status 区分 Ok / Err。矛盾回执不能清除退避或作为撤回凭据。
        Ok(response) if response.retcode != 0 => {
            Err(MessageTransportError::Indeterminate(response))
        }
        other => other,
    };
    match &outcome {
        Ok(_) => {
            if let MessageDestination::Group(group_id) = destination {
                crate::model::send_guard::record_success(group_id).await;
            }
        }
        // **只有平台明确拒绝才武装退避。** `Indeterminate*`（进了队列但没等到回执）
        // 与 `Unavailable`（根本没进队列）都证明不了"这个群在拒收"，
        // 拿它们武装退避等于因为一次本地超时把整群静音。
        Err(MessageTransportError::Rejected(response)) => {
            if let MessageDestination::Group(group_id) = destination {
                crate::model::send_guard::record_rejection(group_id).await;
                kovi::log::warn!(
                    "[MUTE] 群 {} 发送被拒 (status={} retcode={})，进入发送退避",
                    group_id,
                    response.status,
                    response.retcode,
                );
            }
        }
        Err(_) => {}
    }
    outcome
}

async fn request_api_response_with_timeouts(
    api_tx: &mpsc::Sender<ApiAndOneshot>,
    request: SendApi,
    enqueue_timeout: Duration,
    response_timeout: Duration,
) -> Result<ApiReturn, MessageTransportError> {
    let (response_tx, response_rx) = oneshot::channel();
    // Tokio's bounded `send` is cancellation-safe: when the timeout wins, the
    // request is guaranteed not to have entered the queue. Unlike
    // `Permit::send`, it also reports a receiver that closes at the capacity
    // boundary instead of silently dropping the request.
    kovi::tokio::time::timeout(enqueue_timeout, api_tx.send((request, Some(response_tx))))
        .await
        .map_err(|_| MessageTransportError::Unavailable)?
        .map_err(|_| MessageTransportError::Unavailable)?;
    kovi::tokio::time::timeout(response_timeout, response_rx)
        .await
        .map_err(|_| MessageTransportError::IndeterminateTimeout)?
        .map_err(|_| MessageTransportError::IndeterminateNoResponse)?
        .map_err(MessageTransportError::Rejected)
}

impl<'a> MessageTransport<'a> {
    pub(crate) const fn new(bot: &'a RuntimeBot) -> Self {
        Self { bot }
    }

    pub(crate) async fn send(
        &self,
        destination: MessageDestination,
        message: Message,
    ) -> Result<i32, MessageTransportError> {
        self.send_with_audit(destination, message, true).await
    }

    async fn send_with_audit(
        &self,
        destination: MessageDestination,
        message: Message,
        include_payload: bool,
    ) -> Result<i32, MessageTransportError> {
        // QQ 禁言/风控退避:到期前直接跳过群发送,不做无意义重试。
        if let MessageDestination::Group(group_id) = destination
            && crate::model::send_guard::is_send_rejected(group_id).await
        {
            kovi::log::info!(
                "[MUTE] 群 {} 发送处于被拒退避,跳过可见消息: {:?}",
                group_id,
                message.to_human_string()
            );
            return Err(MessageTransportError::GroupSendDenied { group_id });
        }
        if include_payload {
            let human_text = message.to_human_string();
            match destination {
                MessageDestination::Group(group_id) => {
                    println!("[send] [to group {group_id}]: {human_text}");
                }
                MessageDestination::Private(user_id) => {
                    println!("[send] [to private {user_id}]: {human_text}");
                }
            }
        } else {
            println!("[send] [redacted delivery]");
        }
        let params = structured_send_params(destination, message);

        let response =
            send_msg_with_backoff_bookkeeping(&self.bot.api_tx, destination, params).await?;
        let message_id = response
            .data
            .get("message_id")
            .and_then(|message_id| message_id.as_i64())
            .and_then(|message_id| i32::try_from(message_id).ok())
            .filter(|message_id| *message_id > 0);
        let Some(message_id) = message_id else {
            return Err(MessageTransportError::Indeterminate(response));
        };
        // 记账结果：`[send]` 只证明"我们提交了一次发送"，这行才证明"平台受理了并且给了
        // 消息号"。2026-09-12 排查"她说发了但对方没收到"时，缺的正是这条配对信息——
        // 当时只能看到 `[send]`，分不清是没发、还是发了但平台侧没送达。
        println!(
            "[sent] message_id={message_id} status={} destination={}",
            response.status,
            destination_label(destination),
        );
        Ok(message_id)
    }
}

/// `[sent]` 日志里的目标标签，避免把"私聊/群聊"混在一起看。
fn destination_label(destination: MessageDestination) -> String {
    match destination {
        MessageDestination::Group(group_id) => format!("group:{group_id}"),
        MessageDestination::Private(user_id) => format!("private:{user_id}"),
    }
}

fn structured_send_params(destination: MessageDestination, message: Message) -> Value {
    match destination {
        MessageDestination::Group(group_id) => json!({
            "message_type": "group",
            "group_id": group_id,
            "message": message,
            "auto_escape": false,
        }),
        MessageDestination::Private(user_id) => json!({
            "message_type": "private",
            "user_id": user_id,
            "message": message,
            "auto_escape": false,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MessageDestination, MessageTransportError, request_api_response,
        request_api_response_with_timeouts, send_msg_with_backoff_bookkeeping,
        structured_send_params,
    };
    use kovi::Message;
    use kovi::bot::SendApi;
    use kovi::bot::message::Segment;
    use kovi::serde_json::json;
    use kovi::tokio::sync::mpsc;
    use kovi::types::ApiAndOneshot;
    use std::future::pending;
    use std::time::Duration;

    #[test]
    fn structured_messages_keep_at_segments_and_disable_auto_escape() {
        let message = Message::from(vec![
            Segment::new("at", json!({"qq": "42"})),
            Segment::new("text", json!({"text": "你好"})),
        ]);

        let params = structured_send_params(MessageDestination::Group(7), message);

        assert_eq!(params["auto_escape"], false);
        assert_eq!(params["message"][0]["type"], "at");
        assert_eq!(params["message"][0]["data"]["qq"], "42");
        assert_eq!(params["message"][1]["type"], "text");
    }

    #[test]
    fn closed_api_queue_is_a_definite_transport_failure() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (api_tx, api_rx) = mpsc::channel::<ApiAndOneshot>(1);
                drop(api_rx);

                let error = request_api_response(
                    &api_tx,
                    SendApi::new("send_msg", json!({"message": "test"})),
                )
                .await
                .expect_err("关闭的请求队列必须返回错误");

                assert!(matches!(error, MessageTransportError::Unavailable));
                assert!(!error.is_indeterminate());
            });
    }

    #[test]
    fn cancelled_response_channel_is_indeterminate_without_panicking() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (api_tx, mut api_rx) = mpsc::channel::<ApiAndOneshot>(1);
                let consumer = kovi::tokio::spawn(async move {
                    let (_, response_tx) = api_rx.recv().await.expect("请求必须已入队");
                    drop(response_tx);
                });

                let error = request_api_response(
                    &api_tx,
                    SendApi::new("send_msg", json!({"message": "test"})),
                )
                .await
                .expect_err("响应取消后结果必须不确定");
                consumer.await.expect("消费任务不应 panic");

                assert!(matches!(
                    error,
                    MessageTransportError::IndeterminateNoResponse
                ));
                assert!(error.is_indeterminate());
            });
    }

    #[test]
    fn missing_response_times_out_as_indeterminate_without_retrying() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (api_tx, mut api_rx) = mpsc::channel::<ApiAndOneshot>(1);
                let consumer = kovi::tokio::spawn(async move {
                    let (_, response_tx) = api_rx.recv().await.expect("请求必须已入队");
                    // Keep the response channel open to distinguish a timeout
                    // from the already-covered receiver-closed case.
                    let _response_tx = response_tx;
                    pending::<()>().await;
                });

                let error = request_api_response_with_timeouts(
                    &api_tx,
                    SendApi::new("send_msg", json!({"message": "test"})),
                    Duration::from_millis(10),
                    Duration::from_millis(10),
                )
                .await
                .expect_err("没有 API 响应时必须在有界时间内返回");

                assert!(matches!(error, MessageTransportError::IndeterminateTimeout));
                assert!(error.is_indeterminate());
                assert!(error.to_string().contains("timed out"));

                consumer.abort();
                let _ = consumer.await;
            });
    }

    #[test]
    fn full_request_queue_times_out_as_unavailable_before_enqueue() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let (api_tx, mut api_rx) = mpsc::channel::<ApiAndOneshot>(1);
                api_tx
                    .send((SendApi::new("occupied", json!({})), None))
                    .await
                    .expect("应填满测试队列");

                let error = request_api_response_with_timeouts(
                    &api_tx,
                    SendApi::new("send_msg", json!({"message": "test"})),
                    Duration::from_millis(10),
                    Duration::from_millis(10),
                )
                .await
                .expect_err("API 队列持续满载时必须在有界时间内返回");

                assert!(matches!(error, MessageTransportError::Unavailable));
                assert!(!error.is_indeterminate());
                assert_eq!(
                    api_rx.recv().await.expect("原有请求应保留").0.action,
                    "occupied"
                );
                assert!(api_rx.try_recv().is_err(), "超时请求不得在之后悄悄入队");
            });
    }

    #[tokio::test]
    async fn conflicting_send_receipt_never_confirms_an_id_or_clears_backoff() {
        let group = 9_400_002;
        let (tx, mut rx) = mpsc::channel::<ApiAndOneshot>(1);
        crate::model::send_guard::record_rejection(group).await;
        let respond = async {
            let (request, response) = rx.recv().await.unwrap();
            assert_eq!(request.action, "send_msg");
            response
                .unwrap()
                .send(Ok(kovi::ApiReturn {
                    status: "ok".into(),
                    retcode: 1,
                    data: json!({"message_id": 4242}),
                    echo: String::new(),
                }))
                .unwrap();
        };
        let send =
            send_msg_with_backoff_bookkeeping(&tx, MessageDestination::Group(group), json!({}));
        let (outcome, ()) = tokio::join!(send, respond);
        assert!(matches!(
            outcome,
            Err(MessageTransportError::Indeterminate(_))
        ));
        assert!(crate::model::send_guard::is_send_rejected(group).await);
        crate::model::send_guard::clear(group).await;
    }

    /// **群发送退避的记账接线**——本模块出过两次错的那一格。
    ///
    /// 两次都无声：① 记账写在 `?` 后面，而平台拒绝时函数回的是 `Err(Rejected)`，
    /// 于是那一支永远走不到（被禁言时退避账从不武装）；② 剩下那一支比的是
    /// `response.status != "ok"`（大小写敏感），平台回 `OK` 时把**成功**记成被拒。
    ///
    /// 三条分支各一段。变异对照：
    /// ① 删掉 `Err(Rejected(..))` 那一支 ⇒ 第一段红；
    /// ② 把 `Err(_) => {}` 改成也记拒绝 ⇒ 第二段红；
    /// ③ 把 `Ok(_)` 那一支改回按字符串比大小写 ⇒ 第三段红。
    #[test]
    fn a_platform_rejection_arms_the_group_backoff_and_a_success_clears_it() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let group = 9_400_001_i64;
                let rejected = || {
                    Err(kovi::ApiReturn {
                        status: "failed".to_string(),
                        retcode: 1200,
                        data: json!({}),
                        echo: "e".to_string(),
                    })
                };
                let accepted = || {
                    Ok(kovi::ApiReturn {
                        status: "OK".to_string(),
                        retcode: 0,
                        data: json!({"message_id": 4242}),
                        echo: "e".to_string(),
                    })
                };
                // 脚本里的 `None` = **不回执**（丢掉发送端）⇒ 调用方拿到
                // `IndeterminateNoResponse`，也就是"不知道发出去没有"。
                let (api_tx, mut api_rx) = mpsc::channel::<ApiAndOneshot>(4);
                let (scripted_tx, mut scripted_rx) =
                    mpsc::channel::<Option<Result<kovi::ApiReturn, kovi::ApiReturn>>>(4);
                let responder = kovi::tokio::spawn(async move {
                    while let Some((_api, response_tx)) = api_rx.recv().await {
                        let Some(response_tx) = response_tx else {
                            continue;
                        };
                        let Some(scripted) = scripted_rx.recv().await else {
                            return;
                        };
                        match scripted {
                            Some(response) => {
                                let _ = response_tx.send(response);
                            }
                            None => drop(response_tx),
                        }
                    }
                });
                let send = |message: &str| {
                    send_msg_with_backoff_bookkeeping(
                        &api_tx,
                        MessageDestination::Group(group),
                        json!({"message": message}),
                    )
                };

                // 一段：平台明确拒绝 ⇒ 必须武装退避。
                crate::model::send_guard::clear(group).await;
                scripted_tx.send(Some(rejected())).await.expect("预设响应");
                let outcome = send("被禁言的一次").await;
                assert!(
                    matches!(outcome, Err(MessageTransportError::Rejected(_))),
                    "平台拒绝必须以 Rejected 返回"
                );
                assert!(
                    crate::model::send_guard::is_send_rejected(group).await,
                    "平台明确拒绝必须武装群退避——记账要写在 `?` 之前，就为了这一格"
                );
                // **首档是 30 秒**（`SEND_DENIED_BASE_BACKOFF`，也是模块头那张档位表
                // 的第一格）。`failures` 是"含这一次"的计数，不减一就整体错开一档：
                // 第一次被拒就退避两倍时长。
                let remaining = crate::model::send_guard::rejection_remaining(group)
                    .await
                    .expect("刚记过拒绝，应当在退避中");
                assert!(
                    remaining <= Duration::from_secs(30),
                    "首档退避应为 30 秒，实际 {remaining:?}"
                );

                // 二段：**不确定**的结局不武装退避——一次本地超时不能把整群静音。
                crate::model::send_guard::clear(group).await;
                scripted_tx.send(None).await.expect("预设不回执");
                let outcome = send("不确定的一次").await;
                assert!(
                    matches!(outcome, Err(MessageTransportError::IndeterminateNoResponse)),
                    "不回执必须落成 indeterminate"
                );
                assert!(
                    !crate::model::send_guard::is_send_rejected(group).await,
                    "「不知道发出去没有」不能武装退避：它证明不了这个群在拒收"
                );

                // 三段：平台受理 ⇒ 清退避，而不是记成被拒。
                crate::model::send_guard::record_rejection(group).await;
                assert!(crate::model::send_guard::is_send_rejected(group).await);
                scripted_tx.send(Some(accepted())).await.expect("预设响应");
                let outcome = send("成功的一次").await;
                assert!(outcome.is_ok(), "平台受理必须以 Ok 返回");
                assert!(
                    !crate::model::send_guard::is_send_rejected(group).await,
                    "一次成功的发送必须清掉退避：原来大小写敏感的比较会把 `OK` 记成被拒，\
                     反过来给整群压上退避"
                );

                responder.abort();
                let _ = responder.await;
                crate::model::send_guard::clear(group).await;
            });
    }
}
