//! Unified lifecycle for visible host-side sends that are not model reply bubbles.

use super::interrupt::{
    CommittedOutgoing, OutgoingCommitRejection, OutgoingSource, OutgoingToken, ReplyScope,
    ReplyTicket, active_ticket_locked, begin_outgoing_commit, claim_active_locked,
    contextual_outgoing_fingerprint, finish, interrupt_locked, mark_outgoing_failed,
    prepare_outgoing_with_semantic_preview,
    prepare_proactive_outgoing_if_idle_with_semantic_preview, scope_mutex,
};
use super::message_actions::MessageDestination;
use super::message_transport::MessageTransport;
use super::recall::record_standalone_bot_message;
use crate::group_access;
use kovi::{Message, RuntimeBot};
use std::future::Future;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrackedSendError {
    InvalidTarget,
    ConversationBusy,
    RevalidationRejected,
    Unauthorized,
    Stale,
    DuplicateIdempotency,
    Transport(String),
    TransportIndeterminate(String),
}

impl std::fmt::Display for TrackedSendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTarget => formatter.write_str("invalid delivery target"),
            Self::ConversationBusy => {
                formatter.write_str("conversation already has an active reply")
            }
            Self::RevalidationRejected => {
                formatter.write_str("pre-commit revalidation rejected the send")
            }
            Self::Unauthorized => formatter.write_str("delivery target is no longer authorized"),
            Self::Stale => formatter.write_str("prepared send became stale before commit"),
            Self::DuplicateIdempotency => formatter.write_str("duplicate idempotency key"),
            Self::Transport(detail) => write!(formatter, "transport failed: {detail}"),
            Self::TransportIndeterminate(detail) => {
                write!(formatter, "transport outcome is indeterminate: {detail}")
            }
        }
    }
}

impl TrackedSendError {
    /// **投递结果不确定**：平台可能已经把这条消息收下了，只是我们没等到回执。
    ///
    /// 只有这一档不能重发——重发一条可能已经送达的消息，用户就会看到两条一模一样
    /// 的。`message_transport` 那边落进这一档的只有三种，全都是"进了队列但不知道
    /// 结果"：5 秒响应超时、响应通道关闭、status=ok 却读不出 `message_id`。
    ///
    /// 其余各档（`ConversationBusy` / `Stale` / `Transport` …）都是**确定没发出去**，
    /// 重试是安全的。
    pub(crate) const fn is_indeterminate(&self) -> bool {
        matches!(self, Self::TransportIndeterminate(_))
    }
}

impl std::error::Error for TrackedSendError {}

/// **控制回执的有限重试：确定没发出去才重试，结果不确定就停。**
///
/// 三个直发重试环（群回执 / 群表情 / 私聊回执）共用这一条规矩，因为它是
/// "同一条可见消息被答两遍"那一族里最容易写错的一格：原来的环只看
/// `is_ok()`，把"确定没发出去"与"不知道发出去没有"当成同一件事，
/// 于是对一条**可能已经送达**的消息再发一遍 —— 用户看到 2~4 份一模一样的。
///
/// 抽成函数还有一个理由：它是这族缺陷里唯一能**被测到**的形状
/// （`RuntimeBot` 在 kovi 里造不出来，环里的发送动作没法在用例里驱动，
/// 但"给定一串结局，这个环会试几次"可以）。
///
/// 返回最后一次成功的 `message_id`；全部失败或中途因不确定停下则为 `None`。
pub(crate) async fn retry_tracked_send<F, Fut>(
    retry_delays_ms: &[u64],
    mut attempt_send: F,
) -> Option<i32>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<i32, TrackedSendError>>,
{
    for (attempt, delay_ms) in std::iter::once(0_u64)
        .chain(retry_delays_ms.iter().copied())
        .enumerate()
    {
        if attempt > 0 {
            kovi::tokio::time::sleep(kovi::tokio::time::Duration::from_millis(delay_ms)).await;
        }
        match attempt_send().await {
            Ok(message_id) => return Some(message_id),
            // **投递结果不确定 ⇒ 绝不重发。** 平台可能已经收下了这条消息。
            Err(error) if error.is_indeterminate() => {
                kovi::log::warn!(
                    "[WARN] 控制回执投递结果不确定，不再重发（第 {attempt} 次）：{error}"
                );
                return None;
            }
            // 确定没发出去：按既有节奏再试一次（失败本身已经在包装那层打过一行）。
            Err(_) => {}
        }
    }
    None
}

struct PreparedTrackedSend {
    destination: MessageDestination,
    message: Message,
    audit_content: String,
    fingerprint: u64,
    idempotency_key: Option<String>,
    ticket: Option<ReplyTicket>,
    outgoing: Option<OutgoingToken>,
}

impl PreparedTrackedSend {
    async fn cancel(mut self) {
        self.cleanup().await;
    }

    async fn commit(
        mut self,
        precommit: super::interrupt::PreparedOutgoingCommit,
    ) -> Result<CommittedTrackedSend, TrackedSendError> {
        if self.outgoing.is_none() {
            return Err(TrackedSendError::Stale);
        }
        let committed = precommit
            .commit(self.fingerprint, self.idempotency_key.as_deref())
            .await
            .map_err(|rejection| match rejection {
                OutgoingCommitRejection::Stale => TrackedSendError::Stale,
                OutgoingCommitRejection::DuplicateIdempotency => {
                    TrackedSendError::DuplicateIdempotency
                }
            })?;
        self.outgoing = None;
        Ok(CommittedTrackedSend {
            destination: self.destination,
            message: std::mem::take(&mut self.message),
            audit_content: std::mem::take(&mut self.audit_content),
            ticket: self.ticket.take(),
            committed: Some(committed),
        })
    }

    async fn cleanup(&mut self) {
        if let Some(outgoing) = self.outgoing.take() {
            mark_outgoing_failed(outgoing).await;
        }
        if let Some(ticket) = self.ticket.take() {
            finish(ticket).await;
        }
    }
}

impl Drop for PreparedTrackedSend {
    fn drop(&mut self) {
        let outgoing = self.outgoing.take();
        let ticket = self.ticket.take();
        if outgoing.is_none() && ticket.is_none() {
            return;
        }
        if let Ok(runtime) = kovi::tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Some(outgoing) = outgoing {
                    mark_outgoing_failed(outgoing).await;
                }
                if let Some(ticket) = ticket {
                    finish(ticket).await;
                }
            });
        }
    }
}

struct CommittedTrackedSend {
    destination: MessageDestination,
    message: Message,
    audit_content: String,
    ticket: Option<ReplyTicket>,
    committed: Option<CommittedOutgoing>,
}

impl CommittedTrackedSend {
    async fn mark_sent(mut self, message_id: i32, record_delivery: bool) -> i32 {
        if let Some(committed) = self.committed.take() {
            committed.mark_sent().await;
        }
        if record_delivery {
            let scope = destination_scope(self.destination);
            if let Some(ticket) = self.ticket {
                record_standalone_bot_message(scope, ticket, message_id, &self.audit_content).await;
            }
        }
        self.finish().await;
        message_id
    }

    async fn mark_failed(mut self) {
        if let Some(committed) = self.committed.take() {
            committed.mark_failed().await;
        }
        self.finish().await;
    }

    async fn finish(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            finish(ticket).await;
        }
    }
}

impl Drop for CommittedTrackedSend {
    fn drop(&mut self) {
        let ticket = self.ticket.take();
        if let Some(ticket) = ticket
            && let Ok(runtime) = kovi::tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                finish(ticket).await;
            });
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TrackedSendOptions {
    record_delivery: bool,
    precommit_before_revalidation: bool,
}

/// Send a visible host-side message through the same coordinator used by Core
/// and legacy model replies. The caller's revalidation runs after preparation
/// and immediately before the adapter authorization check and commit.
pub(crate) async fn send_tracked_message_with_revalidation<Validate, ValidateFuture>(
    bot: &RuntimeBot,
    destination: MessageDestination,
    message: Message,
    source: OutgoingSource,
    idempotency_key: Option<&str>,
    revalidate: Validate,
) -> Result<i32, TrackedSendError>
where
    Validate: FnOnce() -> ValidateFuture,
    ValidateFuture: Future<Output = bool>,
{
    send_tracked_message_inner(
        bot,
        destination,
        message,
        source,
        idempotency_key,
        move || async move { revalidate().await.then_some(()) },
        TrackedSendOptions {
            record_delivery: true,
            precommit_before_revalidation: false,
        },
    )
    .await
}

/// Variant whose validator returns a guard that stays alive through commit.
/// Route and actor checks use it to close their final lookup-to-commit race
/// without holding security locks over the platform request.
pub(crate) async fn send_tracked_message_with_revalidation_guard<
    Validate,
    ValidateFuture,
    RevalidationGuard,
>(
    bot: &RuntimeBot,
    destination: MessageDestination,
    message: Message,
    source: OutgoingSource,
    idempotency_key: Option<&str>,
    revalidate: Validate,
) -> Result<i32, TrackedSendError>
where
    Validate: FnOnce() -> ValidateFuture,
    ValidateFuture: Future<Output = Option<RevalidationGuard>>,
{
    send_tracked_message_inner(
        bot,
        destination,
        message,
        source,
        idempotency_key,
        revalidate,
        TrackedSendOptions {
            record_delivery: true,
            precommit_before_revalidation: true,
        },
    )
    .await
}

async fn send_tracked_message_inner<Validate, ValidateFuture, RevalidationGuard>(
    bot: &RuntimeBot,
    destination: MessageDestination,
    message: Message,
    source: OutgoingSource,
    idempotency_key: Option<&str>,
    revalidate: Validate,
    options: TrackedSendOptions,
) -> Result<i32, TrackedSendError>
where
    Validate: FnOnce() -> ValidateFuture,
    ValidateFuture: Future<Output = Option<RevalidationGuard>>,
{
    let prepared = prepare_tracked_message(
        destination,
        message,
        source,
        idempotency_key.map(ToOwned::to_owned),
    )
    .await?;
    let outgoing = prepared.outgoing.ok_or(TrackedSendError::Stale)?;
    let mut precommit = if options.precommit_before_revalidation {
        Some(
            begin_outgoing_commit(outgoing)
                .await
                .map_err(map_commit_rejection)?,
        )
    } else {
        None
    };

    let Some(revalidation_guard) = revalidate().await else {
        prepared.cancel().await;
        return Err(TrackedSendError::RevalidationRejected);
    };
    if precommit.is_none() {
        precommit = Some(
            begin_outgoing_commit(outgoing)
                .await
                .map_err(map_commit_rejection)?,
        );
    }
    let authorization = match destination {
        MessageDestination::Group(group_id) => {
            match group_access::authorize_group_send(group_id).await {
                Ok(authorization) => Some(authorization),
                Err(_) => {
                    drop(revalidation_guard);
                    prepared.cancel().await;
                    return Err(TrackedSendError::Unauthorized);
                }
            }
        }
        MessageDestination::Private(_) => None,
    };

    let committed = prepared
        .commit(precommit.expect("precommit must be acquired before authorization"))
        .await?;
    drop(authorization);
    drop(revalidation_guard);
    let transport = MessageTransport::new(bot);
    let send_result = if options.record_delivery {
        transport
            .send(committed.destination, committed.message.clone())
            .await
    } else {
        transport
            .send_redacted(committed.destination, committed.message.clone())
            .await
    };
    match send_result {
        Ok(message_id) => Ok(committed
            .mark_sent(message_id, options.record_delivery)
            .await),
        Err(error) => {
            let detail = error.to_string();
            if error.is_indeterminate() {
                drop(committed);
                Err(TrackedSendError::TransportIndeterminate(detail))
            } else {
                committed.mark_failed().await;
                Err(TrackedSendError::Transport(detail))
            }
        }
    }
}

/// Tracked send for a data-erasure receipt. It participates in conversation
/// concurrency but deliberately does not recreate persisted message history
/// immediately after the user's data has been deleted.
pub(crate) async fn send_tracked_unrecorded_plain_text(
    bot: &RuntimeBot,
    destination: MessageDestination,
    content: String,
) -> Result<i32, TrackedSendError> {
    send_tracked_message_inner(
        bot,
        destination,
        Message::from(content),
        OutgoingSource::Reply,
        None,
        || async { Some(()) },
        TrackedSendOptions {
            record_delivery: false,
            precommit_before_revalidation: true,
        },
    )
    .await
}

fn map_commit_rejection(rejection: OutgoingCommitRejection) -> TrackedSendError {
    match rejection {
        OutgoingCommitRejection::Stale => TrackedSendError::Stale,
        OutgoingCommitRejection::DuplicateIdempotency => TrackedSendError::DuplicateIdempotency,
    }
}

pub(crate) async fn send_tracked_plain_text(
    bot: &RuntimeBot,
    destination: MessageDestination,
    content: String,
) -> Result<i32, TrackedSendError> {
    send_tracked_message_with_revalidation(
        bot,
        destination,
        Message::from(content),
        OutgoingSource::Reply,
        None,
        || async { true },
    )
    .await
}

async fn prepare_tracked_message(
    destination: MessageDestination,
    message: Message,
    source: OutgoingSource,
    idempotency_key: Option<String>,
) -> Result<PreparedTrackedSend, TrackedSendError> {
    if destination_id(destination) <= 0 {
        return Err(TrackedSendError::InvalidTarget);
    }
    let scope = destination_scope(destination);
    let audit_content = message.to_human_string();
    let fingerprint =
        tracked_message_fingerprint(destination, &message, idempotency_key.as_deref());
    let (ticket, outgoing) = if source == OutgoingSource::Proactive {
        let outgoing = prepare_proactive_outgoing_if_idle_with_semantic_preview(
            scope,
            fingerprint,
            Some(&audit_content),
        )
        .await
        .ok_or(TrackedSendError::ConversationBusy)?;
        (outgoing.ticket(), outgoing)
    } else {
        let ticket = {
            let lock = scope_mutex(scope);
            let _scope_guard = lock.lock().await;
            if active_ticket_locked(scope).await.is_some() {
                return Err(TrackedSendError::ConversationBusy);
            }
            let ticket = interrupt_locked(scope).await;
            if !claim_active_locked(ticket).await {
                return Err(TrackedSendError::Stale);
            }
            ticket
        };
        let Some(outgoing) = prepare_outgoing_with_semantic_preview(
            ticket,
            fingerprint,
            source,
            Some(&audit_content),
        )
        .await
        else {
            finish(ticket).await;
            return Err(TrackedSendError::Stale);
        };
        (ticket, outgoing)
    };
    Ok(PreparedTrackedSend {
        destination,
        message,
        audit_content,
        fingerprint,
        idempotency_key,
        ticket: Some(ticket),
        outgoing: Some(outgoing),
    })
}

fn tracked_message_fingerprint(
    destination: MessageDestination,
    message: &Message,
    idempotency_key: Option<&str>,
) -> u64 {
    let serialized =
        kovi::serde_json::to_string(message).unwrap_or_else(|_| message.to_human_string());
    contextual_outgoing_fingerprint(
        destination_scope(destination),
        &serialized,
        None,
        &[],
        idempotency_key,
    )
}

const fn destination_scope(destination: MessageDestination) -> ReplyScope {
    match destination {
        MessageDestination::Group(group_id) => ReplyScope::Group(group_id),
        MessageDestination::Private(user_id) => ReplyScope::Private(user_id),
    }
}

const fn destination_id(destination: MessageDestination) -> i64 {
    match destination {
        MessageDestination::Group(group_id) => group_id,
        MessageDestination::Private(user_id) => user_id,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TrackedSendError, prepare_tracked_message, retry_tracked_send, tracked_message_fingerprint,
    };
    use crate::model::ConversationCoordinator;
    use crate::model::interrupt::{
        OutgoingSource, ReplyScope, begin_outgoing_commit, finish, interrupt, is_active,
        is_current, mark_active,
    };
    use crate::model::message_actions::MessageDestination;
    use kovi::Message;
    use kovi::bot::message::Segment;
    use kovi::serde_json::json;

    #[test]
    fn structured_reply_and_mention_segments_change_the_envelope_fingerprint() {
        let destination = MessageDestination::Group(9_110_000);
        let first = Message::from(vec![
            Segment::new("reply", json!({"id": 41})),
            Segment::new("at", json!({"qq": 51})),
            Segment::new("text", json!({"text": "相同正文"})),
        ]);
        let different_reply = Message::from(vec![
            Segment::new("reply", json!({"id": 42})),
            Segment::new("at", json!({"qq": 51})),
            Segment::new("text", json!({"text": "相同正文"})),
        ]);
        let different_mention = Message::from(vec![
            Segment::new("reply", json!({"id": 41})),
            Segment::new("at", json!({"qq": 52})),
            Segment::new("text", json!({"text": "相同正文"})),
        ]);

        let first = tracked_message_fingerprint(destination, &first, None);
        assert_ne!(
            first,
            tracked_message_fingerprint(destination, &different_reply, None)
        );
        assert_ne!(
            first,
            tracked_message_fingerprint(destination, &different_mention, None)
        );
    }

    #[test]
    fn direct_control_response_survives_its_own_ingress_reservation() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_110_006);
                let admission = ConversationCoordinator::begin_incoming(scope).await;
                assert!(
                    ConversationCoordinator::resolve_active_reply_for_direct_response(admission)
                        .await,
                    "空闲会话里的控制命令必须判定为可以直发"
                );

                let result = prepare_tracked_message(
                    MessageDestination::Group(9_110_006),
                    Message::from("禁言成功"),
                    OutgoingSource::Reply,
                    None,
                )
                .await;

                assert!(
                    result.is_ok(),
                    "控制回执不能被命令自己那次入站预留挡住: {:?}",
                    result.err()
                );
                result.expect("已断言成功").cancel().await;
                // 预留已经在直发前交还；调用方随后的第二次 abandon 是幂等的空操作。
                assert!(!ConversationCoordinator::abandon_incoming(admission).await);
            });
    }

    #[test]
    fn host_side_send_never_borrows_an_unrelated_active_ticket() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_110_001);
                let ticket = interrupt(scope).await;
                assert!(mark_active(ticket).await);

                let result = prepare_tracked_message(
                    MessageDestination::Group(9_110_001),
                    Message::from("确认消息"),
                    OutgoingSource::Reply,
                    None,
                )
                .await;
                assert!(matches!(result, Err(TrackedSendError::ConversationBusy)));

                assert!(is_current(ticket).await);
                assert!(is_active(scope).await);
                finish(ticket).await;
            });
    }

    #[test]
    fn proactive_send_yields_to_an_active_reactive_ticket() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_110_002);
                let ticket = interrupt(scope).await;
                assert!(mark_active(ticket).await);

                let result = prepare_tracked_message(
                    MessageDestination::Private(9_110_002),
                    Message::from("主动消息"),
                    OutgoingSource::Proactive,
                    None,
                )
                .await;
                assert!(matches!(result, Err(TrackedSendError::ConversationBusy)));
                assert!(is_current(ticket).await);

                finish(ticket).await;
            });
    }

    #[test]
    fn proactive_send_yields_to_an_admitted_but_not_yet_active_inbound() {
        kovi::tokio::runtime::Runtime::new()
            .expect("should create test runtime")
            .block_on(async {
                let scope = ReplyScope::Private(9_110_005);
                let admission = ConversationCoordinator::begin_incoming(scope).await;

                let result = prepare_tracked_message(
                    MessageDestination::Private(9_110_005),
                    Message::from("proactive must wait"),
                    OutgoingSource::Proactive,
                    None,
                )
                .await;

                assert!(matches!(result, Err(TrackedSendError::ConversationBusy)));
                assert!(is_current(admission.ticket).await);
                assert!(ConversationCoordinator::abandon_incoming(admission).await);

                let prepared = prepare_tracked_message(
                    MessageDestination::Private(9_110_005),
                    Message::from("proactive after release"),
                    OutgoingSource::Proactive,
                    None,
                )
                .await
                .expect("released reservation must not block the scope permanently");
                prepared.cancel().await;
            });
    }

    #[test]
    fn inbound_turn_supersedes_a_prepared_proactive_send() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_110_003);
                let prepared = prepare_tracked_message(
                    MessageDestination::Group(9_110_003),
                    Message::from("主动消息"),
                    OutgoingSource::Proactive,
                    None,
                )
                .await
                .expect("空闲会话应允许准备主动消息");

                let inbound = interrupt(scope).await;
                let outgoing = prepared
                    .outgoing
                    .expect("prepared send must retain its token");
                assert!(matches!(
                    begin_outgoing_commit(outgoing).await,
                    Err(crate::model::OutgoingCommitRejection::Stale)
                ));
                assert!(is_current(inbound).await);
            });
    }

    #[test]
    fn cancelling_an_owned_prepared_send_keeps_the_scope_idle() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Group(9_110_004);
                let prepared = prepare_tracked_message(
                    MessageDestination::Group(9_110_004),
                    Message::from("主动消息"),
                    OutgoingSource::Proactive,
                    None,
                )
                .await
                .expect("空闲会话应允许准备主动消息");
                assert!(!is_active(scope).await);

                prepared.cancel().await;
                assert!(!is_active(scope).await);
            });
    }

    /// **"这一档能不能重发"必须逐档点名，不能默认。**
    ///
    /// 八个变体全部列出来判一次：漏掉一个、或者将来加一个忘了判，
    /// 那个变体就会悄悄落进"可以重发"那一侧——而重发一条**可能已经送达**的
    /// 消息，用户看到的是两条一模一样的。
    ///
    /// 变异对照：把 `is_indeterminate` 改成 `!matches!(self, Self::InvalidTarget)`
    /// （或者任何"默认可重发"的写法）⇒ 这条红。
    #[test]
    fn only_an_indeterminate_transport_outcome_blocks_a_retry() {
        // **不确定：不能重发。** `message_transport` 里落进这一档的只有三种，
        // 全都是"进了队列但不知道结果"——响应超时、响应通道关闭、
        // status=ok 却读不出 message_id。
        assert!(
            TrackedSendError::TransportIndeterminate("timeout".to_string()).is_indeterminate(),
            "投递结果不确定的必须被认出来，否则重试环会对可能已送达的消息再发一遍"
        );
        // **确定没发出去：重试是安全的。** 逐档点名，别用"其余的默认"。
        for error in [
            TrackedSendError::InvalidTarget,
            TrackedSendError::ConversationBusy,
            TrackedSendError::RevalidationRejected,
            TrackedSendError::Unauthorized,
            TrackedSendError::Stale,
            TrackedSendError::DuplicateIdempotency,
            TrackedSendError::Transport("connection reset".to_string()),
        ] {
            assert!(
                !error.is_indeterminate(),
                "{error:?} 是「确定没发出去」，重试安全"
            );
        }
    }

    /// **"同一条消息答两遍"那一格的网**：给定一串结局，这个环到底试几次。
    ///
    /// 这是这一族缺陷里唯一能测到的形状——`RuntimeBot` 在 kovi 里造不出来，
    /// 环里的发送动作没法在用例里驱动，但"试了几次"可以：把发送动作换成一个
    /// 会记账的闭包，喂进脚本化的结局即可。
    ///
    /// 变异对照（三处，各自对应一段）：
    /// ① 把 `is_indeterminate` 那一支并进"继续重试" ⇒ 第一段红；
    /// ② 让 `Ok` 之后继续循环 ⇒ 第二段红；
    /// ③ 把"确定失败就重试"改成"确定失败也停" ⇒ 第三段红。
    #[test]
    fn the_retry_loop_stops_immediately_when_the_outcome_is_indeterminate() {
        use std::cell::Cell;
        use std::rc::Rc;

        let delays = [1_u64, 1, 1];

        // 一段：第一次就是"不确定" ⇒ **只许试一次**，绝不重发。
        // 这一条就是"同一条可见消息投递 2~4 份"的正面防线。
        let attempts = Rc::new(Cell::new(0_u32));
        let counter = Rc::clone(&attempts);
        let result = kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async move {
                retry_tracked_send(&delays, || {
                    counter.set(counter.get() + 1);
                    async { Err(TrackedSendError::TransportIndeterminate("超时".into())) }
                })
                .await
            });
        assert!(result.is_none());
        assert_eq!(
            attempts.get(),
            1,
            "投递结果不确定时**一次都不许重发**：重发一条可能已送达的消息，\
             用户看到的就是两条一模一样的"
        );

        // 二段：第二次成功 ⇒ 试两次，两次都是"确定没发出去"。
        let attempts = Rc::new(Cell::new(0_u32));
        let counter = Rc::clone(&attempts);
        let result = kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async move {
                retry_tracked_send(&delays, || {
                    let nth = counter.get() + 1;
                    counter.set(nth);
                    async move {
                        if nth == 1 {
                            Err(TrackedSendError::ConversationBusy)
                        } else {
                            Ok(4242)
                        }
                    }
                })
                .await
            });
        assert_eq!(result, Some(4242), "确定没发出去之后重试，第二次该成功");
        assert_eq!(attempts.get(), 2);

        // 三段：一路"确定没发出去" ⇒ 试满（首次 + 每个延迟各一次），仍然失败。
        let attempts = Rc::new(Cell::new(0_u32));
        let counter = Rc::clone(&attempts);
        let result = kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async move {
                retry_tracked_send(&delays, || {
                    counter.set(counter.get() + 1);
                    async { Err(TrackedSendError::Transport("连接被重置".into())) }
                })
                .await
            });
        assert!(result.is_none());
        assert_eq!(
            attempts.get(),
            1 + delays.len() as u32,
            "确定没发出去时该按既有节奏试满，不能被这一改动顺手砍掉"
        );
    }
}
