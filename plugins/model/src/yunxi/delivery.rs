//! QQ delivery adapter for platform-neutral actions.
//!
//! Core only exposes opaque people and conversation IDs. This module is the
//! only place where those IDs are translated to concrete QQ destinations or
//! Kovi API calls. Legacy proactive-chat delivery remains below as a small
//! compatibility helper; new actions use [`QqActionAdapter`].

use super::core_model::HostToolTurnRegistry;
use super::delivery_ledger::{
    DeliveryActionKind, DeliveryAttempt, DeliveryCommitError, DeliveryCommitOutcome,
    DeliveryDestinationKind, DeliveryStatus, DeliveryTarget, PostgresDeliveryLedger,
};
use super::identity_store::PostgresIdentityStore;
use crate::model::tool_access::{
    ToolEffectRevalidationFuture, ToolEffectRevalidator, ToolRegistry,
};
use crate::model::{
    MessageDestination, MessageTransport, OutgoingCommitRejection, OutgoingSource, OutgoingToken,
    ReplyScope, ToolExecutionContext, action_outgoing_fingerprint, begin_outgoing_commit,
    begin_protected_outgoing_commit, contextual_outgoing_fingerprint, find_prepared_outgoing,
    find_prepared_outgoing_by_fingerprint, finish, is_current, mark_active, mark_outgoing_failed,
    outgoing_fingerprint, prepare_proactive_outgoing_if_idle_with_semantic_preview,
    record_standalone_bot_message, tool_registry,
};
use kovi::bot::message::Segment;
use kovi::serde_json::json;
use kovi::tokio::sync::Mutex;
use kovi::{Message, RuntimeBot};
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use thiserror::Error;
use yunxi_core::{
    ActAction, ActOutcome, ActionCapability, ActionDescriptor, ActionPort, ActionPortError,
    ActionScope, ChannelAdapter, ConversationId, ConversationKind, ConversationMemberStore,
    DeliveryResolutionError, DeliveryResolver, DeliveryResolverFuture, DeliveryRoute,
    EnvironmentCapabilities, ExecutionTimer, ExpressionOutcome, MAX_TOOL_ERROR_DETAIL_BYTES,
    MAX_TOOL_ERROR_DETAIL_CHARS, MAX_TOOL_RESULT_BYTES, MAX_TOOL_RESULT_CHARS, MessageContent,
    MessageId, PlatformId, PortAnswer, SpeakTarget,
};
/// **这次主动接触该不该改走电话**——宿主那两条纯配置判据。
///
/// 抽成自由函数是为了能单测：剩下的那一步（`can_dial`）要问桥，而"动机在不在白名单、
/// 通话通道开没开"是纯配置判据。它的错法是**安静的**——配了 `call_motives` 却一直发消息，
/// 运行时不报任何错，只是"她从来不打"。
///
/// 与并进回合之前相比，判据一条没变，变的是**谁来问**：以前是宿主在组织措辞之前问
/// （它那时自己造动作），现在在投递层问——于是它对 Core 发起的主动接触同样生效。
pub(crate) fn call_medium_wanted(motive: yunxi_core::ProactiveMotive) -> bool {
    crate::config::get().proactive().may_call_for(motive) && crate::qq_call::outgoing_available()
}

/// 把一次主动接触**重建成通话动作**（同一个动作、换宿主声明的通话媒介）。
///
/// 重建而不是"照消息的路由拨号"：媒介是动作的一部分，换成通话媒介之后 Core 自己的
/// 判据（`rings_peer` 要求目标是个人、`speech_only` 要求内容说得出来）仍然在
/// `validate()` 里跑一遍——宿主因此不需要在投递层再抄一份"什么内容能打电话"。
///
/// 重建失败（内容说不出来、目标不是人）时调用方退回消息：那正是"这句话不该用电话说"。
fn call_action_for(speak: &yunxi_core::SpeakAction) -> Option<yunxi_core::SpeakAction> {
    yunxi_core::SpeakAction::with_metadata(
        speak.target,
        crate::yunxi::host_mediums::qq_call_medium(),
        speak.content.clone(),
        speak.is_turn_output,
        speak.reply_to,
        speak.motive,
        speak.metadata.clone(),
    )
    .ok()
}

/// 判断一次发送失败是否像"群被禁言/被平台拒绝"(QQ sendMsg 的
/// status=failed retcode=1200 / EventChecker Failed 一类)。只有确定拒绝
/// (非 indeterminate)才进入退避,网络/超时类保持原重试语义。
fn qq_rejection_looks_muted(error: &crate::model::MessageTransportError) -> bool {
    let text = error.to_string();
    text.contains("retcode=1200")
        || text.contains("EventChecker Failed")
        || (text.contains("sendMsg") && text.contains("status=failed"))
}

/// Concrete QQ destination after a canonical Core conversation has been
/// resolved. The enum is intentionally private so platform identifiers do not
/// leak through the Core-facing traits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QqDestination {
    Group(i64),
    Private(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryRevalidationTarget {
    Conversation(ConversationId),
    Person(yunxi_core::PersonId),
}

/// **她这一句是冲着谁说的**（第 3 步"找谁"那一格的第一条读数）。
///
/// §9.88 查明"找谁"**已经是模型决定的**（`CognitiveIntent::Speak { target, reply_to }`），
/// 但那一格此前**没有任何读数**——于是"她选得对不对"这句话在数据上无从谈起，
/// 而计划里写着"要谈交给权重，得先能量"。
///
/// 这里量的是**发出去的那一份**（解析后的回复段），不是意图里的原始字段：
/// 意图说"回某条"而映射失败时，实际发出去的是没有回复段的一条——那种情况按
/// `Room` 记才对（她被降级成"说给房间听"，那正是用户看到的样子）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyTarget {
    /// 没有回复段：说给房间听。
    Room,
    /// 回复段指的是**这一轮在答的那条**（当下这条）——手写公式的默认行为就是它。
    Current,
    /// 回复段指的是**别的一条**：更早的，或她自己说的。
    Earlier,
}

impl ReplyTarget {
    const fn label(self) -> &'static str {
        match self {
            Self::Room => "没指名",
            Self::Current => "当下这条",
            Self::Earlier => "更早的一条",
        }
    }
}

/// **判据是纯函数**：它判反的症状是**分布错了而总数照样对**——
/// 真机上看起来只是"她老在回更早的那条"，没人能从数上发现。
/// 变异：两个分支对调 ⇒ `the_reply_target_reading_separates_the_three_cases` 红。
#[must_use]
pub(crate) fn classify_reply_target(
    delivered_reply_to: Option<i64>,
    sources: &[i32],
) -> ReplyTarget {
    match delivered_reply_to {
        None => ReplyTarget::Room,
        Some(id) => {
            if sources.iter().any(|source| i64::from(*source) == id) {
                ReplyTarget::Current
            } else {
                ReplyTarget::Earlier
            }
        }
    }
}

/// 三个格子的累计（本进程）。**挂在发送那一行上打出来**（可见回复本身就被限速，
/// 同群最多 4 条/10 分钟，所以这一行不会吵）——与 §9.93 的晋升账本同一个形状：
/// 分布与状态摆在一条会定期出现的日志上，而不是等人去 grep。
static REPLY_TARGET_TALLY: StdMutex<ReplyTargetTally> = StdMutex::new(ReplyTargetTally {
    room: 0,
    current: 0,
    earlier: 0,
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReplyTargetTally {
    pub(crate) room: u64,
    pub(crate) current: u64,
    pub(crate) earlier: u64,
}

impl ReplyTargetTally {
    #[must_use]
    pub(crate) fn describe(&self) -> String {
        format!(
            "这条读数累计（本进程）：当下这条 {}／更早的一条 {}／没指名 {}",
            self.current, self.earlier, self.room
        )
    }
}

fn bump_reply_target(target: ReplyTarget) {
    if let Ok(mut tally) = REPLY_TARGET_TALLY.lock() {
        match target {
            ReplyTarget::Room => tally.room += 1,
            ReplyTarget::Current => tally.current += 1,
            ReplyTarget::Earlier => tally.earlier += 1,
        }
    }
}

/// 本进程的"找谁"分布快照。
#[must_use]
pub(crate) fn reply_target_tally() -> ReplyTargetTally {
    REPLY_TARGET_TALLY
        .lock()
        .map(|tally| *tally)
        .unwrap_or_default()
}

impl DeliveryRevalidationTarget {
    const fn ledger_action_kind(self) -> DeliveryActionKind {
        match self {
            Self::Conversation(_) => DeliveryActionKind::SendMessage,
            Self::Person(_) => DeliveryActionKind::ReachOut,
        }
    }

    const fn ledger_target(self) -> DeliveryTarget {
        match self {
            Self::Conversation(conversation_id) => DeliveryTarget::Conversation(conversation_id),
            Self::Person(person_id) => DeliveryTarget::Person(person_id),
        }
    }
}

impl QqDestination {
    fn message_destination(self) -> MessageDestination {
        match self {
            Self::Group(group_id) => MessageDestination::Group(group_id),
            Self::Private(user_id) => MessageDestination::Private(user_id),
        }
    }

    fn reply_scope(self) -> crate::model::ReplyScope {
        match self {
            Self::Group(group_id) => crate::model::ReplyScope::Group(group_id),
            Self::Private(user_id) => crate::model::ReplyScope::Private(user_id),
        }
    }

    const fn ledger_kind(self) -> DeliveryDestinationKind {
        match self {
            Self::Group(_) => DeliveryDestinationKind::Group,
            Self::Private(_) => DeliveryDestinationKind::Private,
        }
    }

    const fn external_id(self) -> i64 {
        match self {
            Self::Group(group_id) => group_id,
            Self::Private(user_id) => user_id,
        }
    }
}

/// 发送链路各级的预算（毫秒）。
///
/// 为什么要有：线上 2026-09-14 21:16 一次群聊发送卡了整整 30 秒，最后只留下
/// `action execution timed out after 30000ms`——连 `[send]` 都没打，查不出卡在
/// 哪一级。发送前有两次查库（会话路由、群白名单）与一次内存仲裁，任何一级撞上
/// 连接池饥饿都会把整轮回复拖死（当时池是 5 条连接、acquire 超时 30 秒，和卡住
/// 的时长完全一致）。各级单独设预算：超时能指名道姓，而且**在跨过不可逆边界
/// 之前**超时可以安全重试。
const SEND_STAGE_RESOLVE_BUDGET: std::time::Duration = std::time::Duration::from_secs(6);
const SEND_STAGE_AUTHORIZE_BUDGET: std::time::Duration = std::time::Duration::from_secs(6);
/// 预提交这一级要等同一条票据上更早的语义准入 resolve（`begin_outgoing_commit`）。
/// 准入预留租期是 180 秒，但这一级必须在外层动作超时之前结束，**连同一次重试**。
/// 外层是 [`yunxi_core::ACTION_DISPATCH_TIMEOUT`]（30 秒）：阶段预算比它长时，
/// 仲裁器会先报 `DeliveryIndeterminate`
/// （`action execution timed out after 30000ms`），把
/// `send_stage_timeout:begin_outgoing_commit` 盖掉。线上 2026-10-21
/// 群 784469488 就是这样：回复已经生成，提交卡在 `active_incoming` 上，
/// 日志里没有 `[send]`。
///
/// 8 秒 ×（1 + [`SEND_PIPELINE_RETRIES`]）= 16 秒，小于 30 秒。原先的 3 秒会把
/// "前一条回合还在跑"当成失败、丢掉已经生成的回复（2026-09-15）；60 秒又永远
/// 赶不上外层超时。卡住的准入由接续路径交还预留来解开，这里只负责在解不开时
/// 先报出阶段名，并且还能再试一次。
const SEND_STAGE_COMMIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);
/// 真正调 QQ 接口那一级：超过它说明平台侧没有及时回应，此时**不能**断定没发出去，
/// 所以这一级超时按"结果未知"处理，而不是可重试。
const SEND_STAGE_TRANSPORT_BUDGET: std::time::Duration = std::time::Duration::from_secs(12);

/// "确定没发出去"的失败最多再试几次（每次都是一条新的完整尝试）。
///
/// 线上 2026-09-15 18:13 与 19:27 两次丢回复：回复已经生成好，收尾阶段超时，
/// 失败标记明明是 `retryable: true`——但那个标记只释放幂等预留，pipeline 里没有
/// 任何路径真的重发，于是整条回复就这么没了。这里把"真的重发一次"补上。
const SEND_PIPELINE_RETRIES: usize = 1;

/// 一次 Core 工具动作在宿主侧最多允许跑多久（含工具执行与票释放）。
///
/// **Core 内部没有超时设施**（平台中立、不依赖 tokio），所以"端口不返回"就是整个认知
/// 循环停摆：2026-09-16 12:17 实测过一次——拨号失败那一支之后她 6.5 分钟一句话没说、
/// 连回合收尾记录都没有，直到进程重启。端口必须自己兜底：超时也要**回一个结果**
/// （`ToolFailed`），让 Core 照常收尾、照常给她一轮跟进，而不是把整个世界挂在等它。
const CORE_TOOL_ACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// 释放那张工具票的等待上限。
///
/// 票自带租期（台账 §17：宿主投机领的东西，寿命由宿主负责），所以**宁可让它过期，
/// 也不能让"释放"这一步拖住回合**。
const TOOL_TICKET_RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 这个失败能不能断定"一条消息都没发出去"，因而可以安全重试。
///
/// 发送链路在真正调 QQ 之前有两级查库（会话路由、群白名单）与一次内存预提交，它们
/// 超时都意味着**没跨过不可逆边界**（`send_stage_timeout_error` 的注释）；真正调 QQ
/// 那一级（`transport_send`）超时是"结果未知"，走 `DeliveryIndeterminate`，压根不会
/// 变成这里能看到的错误类别——重发它会重复发消息。所以判据只认前两级加预提交。
fn send_failure_is_definitely_not_sent(error: &ActionPortError) -> bool {
    let Some(stage) = error.category.strip_prefix(SEND_STAGE_TIMEOUT_PREFIX) else {
        return false;
    };
    matches!(
        stage,
        SEND_STAGE_RESOLVE | SEND_STAGE_AUTHORIZE | SEND_STAGE_COMMIT
    )
}

/// "确定没发出去就再试一次"的循环。
///
/// 抽成独立函数是为了能直接测它：真正的发送链路要机器人运行时，测不动；而"重试几次、
/// 什么情况下不重试"恰恰是最容易写错、代价又最大的地方（少重试一次＝丢一条回复，
/// 多重试一次＝重复发消息）。
async fn retry_definitely_not_sent<T, F, Fut>(mut attempt_once: F) -> Result<T, ActionPortError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ActionPortError>>,
{
    let mut attempt = 0_usize;
    loop {
        match attempt_once().await {
            Err(error)
                if attempt < SEND_PIPELINE_RETRIES
                    && send_failure_is_definitely_not_sent(&error) =>
            {
                attempt += 1;
                kovi::log::warn!(
                    "Yunxi send retry after a definitely-not-sent failure: attempt={attempt}/{SEND_PIPELINE_RETRIES} category={}",
                    error.category,
                );
            }
            other => return other,
        }
    }
}

/// 给发送链路的一个阶段套预算，超时时留下**带阶段名**的一行。
async fn with_send_stage_budget<T>(
    stage: &'static str,
    budget: std::time::Duration,
    conversation_id: ConversationId,
    future: impl std::future::Future<Output = T>,
) -> Option<T> {
    match kovi::tokio::time::timeout(budget, future).await {
        Ok(value) => Some(value),
        Err(_) => {
            kovi::log::warn!(
                "Yunxi send stage timed out: stage={stage} budget_ms={} conversation_id={conversation_id} action=abort_before_send",
                budget.as_millis(),
            );
            None
        }
    }
}

/// 发送链路各阶段的名字与超时错误类别前缀。
///
/// 阶段名在三个地方用到（打预算时、造错误时、判断"能不能安全重试"时），所以只在这里
/// 写一次：靠字面量在三处各写一遍，改一处就会让重试判据悄悄失效。
const SEND_STAGE_RESOLVE: &str = "resolve_destination";
const SEND_STAGE_AUTHORIZE: &str = "authorize_group";
const SEND_STAGE_COMMIT: &str = "begin_outgoing_commit";
const SEND_STAGE_TIMEOUT_PREFIX: &str = "send_stage_timeout:";

/// 发送前阶段超时的统一文案：没跨过不可逆边界，所以可重试。
fn send_stage_timeout_error(stage: &str) -> ActionPortError {
    ActionPortError::new(format!("{SEND_STAGE_TIMEOUT_PREFIX}{stage}"), true)
}

#[derive(Clone, Copy)]
struct QqSendContext<'a> {
    revalidation_target: DeliveryRevalidationTarget,
    expected_destination: QqDestination,
    content: &'a MessageContent,
    reply_to: Option<MessageId>,
    expected_conversation_id: ConversationId,
    idempotency_key: &'a str,
    outgoing: OutgoingToken,
    /// Addressed / must-handle turn: a Mind snapshot change must not drop the
    /// already-written reply.
    must_handle: bool,
}

#[derive(Clone)]
struct CoreToolEffectRevalidator {
    adapter: QqActionAdapter,
    registry: Arc<ToolRegistry>,
    action: ActAction,
    ticket: crate::model::ReplyTicket,
    source_message_id: Option<i32>,
    expected_actor_user_id: i64,
    expected_conversation_id: ConversationId,
    expected_destination: QqDestination,
}

impl ToolEffectRevalidator for CoreToolEffectRevalidator {
    fn revalidate(&self) -> ToolEffectRevalidationFuture<'_> {
        Box::pin(async move { self.adapter.revalidate_tool_effect(self).await })
    }
}

#[derive(Debug, Error)]
#[error("QQ delivery adapter {operation} failed: {detail}")]
struct QqAdapterFailure {
    operation: &'static str,
    detail: String,
}

impl QqAdapterFailure {
    fn new(operation: &'static str, detail: impl Into<String>) -> Self {
        Self {
            operation,
            detail: detail.into(),
        }
    }
}

/// Kovi host implementation of both Core delivery resolution and action
/// execution. A single adapter keeps the login identity and mapping policy
/// consistent between `ReachOut` resolution and actual sends.
#[derive(Clone)]
pub(crate) struct QqActionAdapter {
    bot: Arc<RuntimeBot>,
    identity_store: Arc<PostgresIdentityStore>,
    delivery_ledger: Arc<PostgresDeliveryLedger>,
    tool_turns: Arc<HostToolTurnRegistry>,
    /// Login info is stable for a running Kovi bot. Cache it after the first
    /// successful lookup, but leave it unset when the API is temporarily down
    /// so a later action can retry.
    self_id: Arc<Mutex<Option<i64>>>,
}

impl fmt::Debug for QqActionAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QqActionAdapter")
            .field(
                "self_id_cached",
                &self.self_id.try_lock().ok().and_then(|id| *id),
            )
            .finish_non_exhaustive()
    }
}

impl QqActionAdapter {
    pub(crate) fn new(
        bot: Arc<RuntimeBot>,
        identity_store: Arc<PostgresIdentityStore>,
        tool_turns: Arc<HostToolTurnRegistry>,
    ) -> Arc<Self> {
        let delivery_ledger = super::delivery_ledger()
            .expect("Yunxi delivery ledger must be initialized before the action adapter");
        Arc::new(Self {
            bot,
            identity_store,
            delivery_ledger,
            tool_turns,
            self_id: Arc::new(Mutex::new(None)),
        })
    }

    /// 主动接触发出去之前，让世界模型影子模拟一次（不影响发送）。
    fn simulate_reach_out_delivery(&self) {
        if let Ok(host) = yunxi_core::HostId::new("qq")
            && let Some(batch) = crate::yunxi::world_model::simulate_delivery(&host)
        {
            kovi::log::debug!(
                "[YUNXI_WORLD] delivery_simulate results={}",
                batch.results().len()
            );
        }
    }

    /// 一次主动接触该按电话投吗。
    ///
    /// 四条：**是主动接触**（不是本轮的回复——回话不该因为对方在通话名单里就变成一通
    /// 电话）、动机过白名单且通道可用、内容说得出来、对方此刻真的拨得通。
    /// 任何一条不成立都照消息发。
    async fn should_place_reach_out_call(&self, speak: &yunxi_core::SpeakAction) -> bool {
        if speak.is_turn_output {
            return false;
        }
        let Some(motive) = speak.motive else {
            return false;
        };
        if !call_medium_wanted(motive) {
            return false;
        }
        let Some(person_id) = speak.person_id() else {
            return false;
        };
        let Ok(peer) = self.resolve_tool_actor_user_id(person_id).await else {
            return false;
        };
        let config = crate::config::get().qq_call().clone();
        let main_admin = self.bot.get_main_admin().ok();
        crate::qq_call::can_dial(&config, main_admin, peer).await
    }

    async fn resolve_tool_actor_user_id(
        &self,
        actor: yunxi_core::PersonId,
    ) -> Result<i64, ActionPortError> {
        self.identity_store
            .qq_external_identity_for_delivery(actor)
            .await
            .map_err(|error| {
                ActionPortError::new(format!("tool_actor_lookup_failed:{error}"), true)
            })?
            .and_then(|value| parse_positive_i64(&value))
            .ok_or_else(|| ActionPortError::new("tool_actor_route_unavailable", false))
    }

    /// 一次"用电话主动接触"的投递。
    ///
    /// 映射到 `ActionOutcome` 的划分是刻意的：
    /// - 拿到 AVSDK 回执 = 邀请真的发出去了 → `Delivered`（"她联系上了他"这件事成立）；
    /// - 桥受理了却没回执 → `DeliveryIndeterminate`（跨过了不可逆边界，但无法证明平台收了）；
    /// - 正在通话中 → `Deferred`（等这通结束还能再来，不是失败）；
    /// - 名单外 / 通道关掉 → 非重试错误：这是策略拒绝，重试一万次也一样；
    /// - 桥不可用 → 可重试错误。
    ///
    /// 把"名单外"错报成 `Deferred` 会让主动接触无限重试；错报成 `Delivered` 会在
    /// 记录里留下一通根本没拨出去的电话。
    async fn place_reach_out_call(
        &self,
        speak: &yunxi_core::SpeakAction,
    ) -> Result<PortAnswer<ExpressionOutcome>, ActionPortError> {
        // 走到这里说明动作是"说给某个人"（`SpeakTarget::Person`），构造时就把
        // 目标类型钉住了，所以这里不会落空。
        let person = speak
            .person_id()
            .ok_or_else(|| ActionPortError::new("call_target_is_not_a_person", false))?;
        let (route, _destination) = self
            .resolve_person_destination(person)
            .await
            .map_err(|error| ActionPortError::new(error.to_string(), true))?;
        let peer = self
            .resolve_tool_actor_user_id(person)
            .await
            .map_err(|error| ActionPortError::new(format!("call_peer_lookup:{error}"), true))?;
        let config = crate::config::get().qq_call().clone();
        let main_admin = self.bot.get_main_admin().ok();
        kovi::log::info!(
            "Yunxi proactive reach-out by call: person={person} peer={peer} motive={:?}",
            speak.motive,
        );
        match crate::qq_call::dial_peer_with_opening(
            &config,
            main_admin,
            peer,
            Some(speak.content.as_text()),
        )
        .await
        {
            crate::qq_call::DialOutcome::Dialed => {
                Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("qq_call".to_string()),
                    message_id: None,
                    conversation_id: Some(route.conversation_id),
                }))
            }
            crate::qq_call::DialOutcome::NoReceipt => Ok(PortAnswer::Outcome(
                ExpressionOutcome::DeliveryIndeterminate {
                    reason: "call_no_avsdk_receipt".to_string(),
                    conversation_id: Some(route.conversation_id),
                },
            )),
            crate::qq_call::DialOutcome::AlreadyInCall => Ok(PortAnswer::Deferred {
                reason: "call_already_in_progress".to_string(),
            }),
            // 静默时段与频次都是"此刻不行、以后可以"：报 Deferred 让主动接触按自己的
            // 冷却重排，而不是记成永久失败。报成非重试错误会让这次机会直接作废。
            crate::qq_call::DialOutcome::QuietHours => Ok(PortAnswer::Deferred {
                reason: "call_quiet_hours".to_string(),
            }),
            crate::qq_call::DialOutcome::RateLimited => Ok(PortAnswer::Deferred {
                reason: "call_rate_limited".to_string(),
            }),
            crate::qq_call::DialOutcome::BridgeUnavailable(error) => {
                Err(ActionPortError::new(format!("call_bridge:{error}"), true))
            }
            crate::qq_call::DialOutcome::Disabled => {
                Err(ActionPortError::new("call_channel_disabled", false))
            }
            crate::qq_call::DialOutcome::OutgoingDisabled => {
                Err(ActionPortError::new("call_outgoing_disabled", false))
            }
            crate::qq_call::DialOutcome::NotAuthorized => {
                Err(ActionPortError::new("call_peer_not_authorized", false))
            }
        }
    }

    async fn revalidate_tool_effect(
        &self,
        binding: &CoreToolEffectRevalidator,
    ) -> Result<ToolExecutionContext, String> {
        let actor = binding
            .action
            .actor()
            .ok_or_else(|| "tool_actor_required".to_string())?;
        let route_guard = crate::yunxi::pin_delivery_routes().await;
        let actor_user_id = self
            .resolve_tool_actor_user_id(actor)
            .await
            .map_err(|error| error.to_string())?;
        if actor_user_id != binding.expected_actor_user_id {
            return Err("tool_actor_route_changed_at_effect_boundary".to_string());
        }
        if let ActionScope::Conversation(conversation_id) = binding.action.scope {
            match self.identity_store.get(conversation_id, actor).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err("tool_scope_membership_revoked_at_effect_boundary".to_string());
                }
                Err(error) => {
                    return Err(format!(
                        "tool_scope_membership_effect_revalidation_failed:{error}"
                    ));
                }
            }
        }
        let current_route = match binding.action.scope {
            ActionScope::Conversation(conversation_id) => self
                .resolve_conversation_destination_without_authorization(conversation_id)
                .await
                .map(|destination| (conversation_id, destination))
                .map_err(|error| error.to_string())?,
            ActionScope::Person(person_id) => self
                .resolve_person_destination(person_id)
                .await
                .map(|(route, destination)| (route.conversation_id, destination))
                .map_err(|error| error.to_string())?,
            ActionScope::Global => return Err("global_tool_scope_rejected".to_string()),
        };
        if !delivery_route_is_unchanged(
            binding.expected_conversation_id,
            binding.expected_destination,
            Some(current_route),
        ) {
            return Err("tool_route_changed_at_effect_boundary".to_string());
        }
        let destination = current_route.1;
        if binding.ticket.scope() != destination.reply_scope() {
            return Err("tool_ticket_route_mismatch_at_effect_boundary".to_string());
        }
        let group_authorization = match destination {
            QqDestination::Group(group_id) => Some(
                crate::group_access::authorize_group_send(group_id)
                    .await
                    .map_err(|error| format!("tool_group_authorization_revoked:{error}"))?,
            ),
            QqDestination::Private(_) => None,
        };
        let configured_owner = crate::config::get().identity().owner_person_id();
        let is_main_admin = configured_owner.is_some_and(|owner| owner == actor.into_uuid())
            || (configured_owner.is_none()
                && self
                    .bot
                    .get_main_admin()
                    .ok()
                    .is_some_and(|main_admin| main_admin == actor_user_id));
        let group_paused = match destination {
            QqDestination::Group(group_id) => crate::model::utils::is_group_paused(group_id).await,
            QqDestination::Private(_) => false,
        };
        if !is_current(binding.ticket).await {
            return Err("tool_turn_stale_at_effect_boundary".to_string());
        }
        let context = ToolExecutionContext {
            subject_id: actor_user_id,
            actor_user_id,
            speaker_person_id: crate::yunxi::person_id_for_qq(actor_user_id).await,
            encoding: None,
            is_admin: is_main_admin,
            is_main_admin,
            context: "yunxi_core_tool",
            destination: destination.message_destination(),
            source_message_id: binding.source_message_id,
            scheduled: false,
            group_paused,
            runtime_bot: Some(Arc::clone(&self.bot)),
            sticker_teaching: None,
            requires_reminder_create: false,
            requires_agent_run_create: false,
            requires_group_message_send: false,
            requires_group_followup: false,
            requires_external_tool: false,
            tool_request: false,
            allow_reply_actions: false,
        };
        if !binding
            .registry
            .available_for_context(&binding.action.tool_name, &context)
        {
            return Err("tool_unavailable_in_revalidated_context".to_string());
        }
        drop(group_authorization);
        drop(route_guard);
        Ok(context)
    }

    async fn current_self_id(&self) -> Result<i64, QqAdapterFailure> {
        if let Some(self_id) = *self.self_id.lock().await {
            return Ok(self_id);
        }

        let response =
            self.bot.get_login_info().await.map_err(|error| {
                QqAdapterFailure::new("login lookup", format_api_return(&error))
            })?;
        let self_id = response
            .data
            .get("user_id")
            .and_then(value_as_i64)
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                QqAdapterFailure::new(
                    "login lookup",
                    "Kovi returned no positive user_id in get_login_info",
                )
            })?;
        *self.self_id.lock().await = Some(self_id);
        Ok(self_id)
    }

    async fn resolve_person_destination(
        &self,
        person_id: yunxi_core::PersonId,
    ) -> Result<(DeliveryRoute, QqDestination), DeliveryResolutionError> {
        let self_id = self
            .current_self_id()
            .await
            .map_err(DeliveryResolutionError::failed)?;
        let route = self
            .identity_store
            .resolve_qq_direct_for_person_delivery(person_id, self_id)
            .await
            .map_err(|error| {
                DeliveryResolutionError::failed(QqAdapterFailure::new(
                    "person delivery route lookup",
                    error.to_string(),
                ))
            })?;
        let Some((conversation_id, user_id)) = route else {
            return Err(DeliveryResolutionError::Unavailable { person_id });
        };
        Ok((
            DeliveryRoute::new(conversation_id, ConversationKind::Direct),
            QqDestination::Private(user_id),
        ))
    }

    async fn resolve_conversation_destination(
        &self,
        conversation_id: ConversationId,
    ) -> Result<QqDestination, ActionPortError> {
        // 发送链路第一级：查会话路由（数据库）。撞上连接池饥饿时在这里就失败，
        // 而不是拖到 30 秒后连阶段名都没有。
        let destination = with_send_stage_budget(
            SEND_STAGE_RESOLVE,
            SEND_STAGE_RESOLVE_BUDGET,
            conversation_id,
            self.resolve_conversation_destination_without_authorization(conversation_id),
        )
        .await
        .ok_or_else(|| send_stage_timeout_error(SEND_STAGE_RESOLVE))??;
        if let QqDestination::Group(group_id) = destination {
            let authorized = with_send_stage_budget(
                SEND_STAGE_AUTHORIZE,
                SEND_STAGE_AUTHORIZE_BUDGET,
                conversation_id,
                crate::group_access::is_authorized_group(group_id),
            )
            .await
            .ok_or_else(|| send_stage_timeout_error(SEND_STAGE_AUTHORIZE))?
            .map_err(|error| {
                ActionPortError::new(format!("group_authorization_unavailable:{error}"), true)
            })?;
            if !delivery_authorization_allows(destination, Some(authorized)) {
                return Err(ActionPortError::new("group_not_authorized", false));
            }
        }
        Ok(destination)
    }

    async fn resolve_conversation_destination_without_authorization(
        &self,
        conversation_id: ConversationId,
    ) -> Result<QqDestination, ActionPortError> {
        let mappings = self
            .identity_store
            .qq_external_conversations_for_id(conversation_id)
            .await
            .map_err(|error| {
                ActionPortError::new(format!("delivery_lookup_failed:{error}"), true)
            })?;
        let [(external_id, kind)] = mappings.as_slice() else {
            return Err(ActionPortError::new(
                if mappings.is_empty() {
                    "delivery_route_unavailable"
                } else {
                    "delivery_route_ambiguous"
                },
                true,
            ));
        };
        let self_id = if *kind == ConversationKind::Direct {
            Some(
                self.current_self_id()
                    .await
                    .map_err(|error| ActionPortError::new(error.to_string(), true))?,
            )
        } else {
            None
        };
        parse_qq_destination(external_id, *kind, self_id)
            .ok_or_else(|| ActionPortError::new("delivery_route_invalid", false))
    }

    /// 发送链路的入口：`send_to_destination` + 一次"确定没发出去"的重试。
    ///
    /// 只重试 [`send_failure_is_definitely_not_sent`] 认下的失败：那些阶段都在真正调
    /// QQ 之前，重试不会重复发消息；而重试的收益很直接——回复已经生成好了，重试一次
    /// 就发得出去，不重试用户什么都收不到。预提交动作在失败路径上**不会**被释放
    /// （释放只发生在解析失败那一支），所以第二次尝试拿到的还是同一个 token。
    async fn send_to_destination_with_retry(
        &self,
        context: QqSendContext<'_>,
    ) -> Result<PortAnswer<ExpressionOutcome>, ActionPortError> {
        retry_definitely_not_sent(|| self.send_to_destination(context)).await
    }

    async fn send_to_destination(
        &self,
        context: QqSendContext<'_>,
    ) -> Result<PortAnswer<ExpressionOutcome>, ActionPortError> {
        let QqSendContext {
            revalidation_target,
            expected_destination,
            content,
            reply_to: core_reply_to,
            expected_conversation_id,
            idempotency_key,
            outgoing,
            must_handle,
        } = context;
        // 源消息刚被撤回就别发：Host 链路在生成前后各拦一次
        // （`has_recalled_messages` + `begin_reply` 里的撤回判据），而 Core 这一轮
        // 由 yunxi-core 驱动，投递端口是唯一能拦住的地方——发出去就收不回来了
        // （QQ 只允许撤自己 2 分钟内的消息）。这里放在最前面：连语音合成都不必做。
        //
        // 判据是入站时登记的"这一轮在答哪几条"（`remember_core_turn_sources`）；
        // 没有登记（主动消息、刚重启）时一律放行，宁可发出去也不要吞掉正常回复。
        if crate::model::core_turn_blocked_by_recall(expected_destination.reply_scope()).await {
            kovi::log::info!(
                "Yunxi Core input recalled: conversation_id={expected_conversation_id} action=discard"
            );
            return Ok(PortAnswer::Deferred {
                reason: "input_recalled_before_delivery".to_string(),
            });
        }
        // Core 标记了语音/唱歌就交给本机合成一条 QQ 语音；配置、合成或落盘任何
        // 一步不成立都退回文字——表达方式不该把这条回复弄丢。
        //
        // **必须在 `begin_outgoing_commit` 之前**：那一步会武装 30 秒的 precommit
        // 租约，而合成是网络调用（qq_sing 默认超时 45 秒、可配到 180 秒；退回 TTS
        // 也有 20 秒）。放在租约内的话，一次"慢但成功"的合成会让 commit 拿到
        // `Stale`，整条已经渲染好的回复被丢弃且不重试——用户什么都收不到。
        // 音频只取决于 content 与配置，不依赖路由与授权，所以提前不影响下面那条
        // "路由与授权必须是 commit 前最后两个 await" 的不变量。
        let speech_message = {
            let config = crate::config::get();
            speech_message_for(content, config.qq_voice(), config.qq_sing()).await
        };
        if (crate::yunxi::host_mediums::is_sing(content)
            || crate::yunxi::host_mediums::is_voice(content))
            && speech_message.is_none()
        {
            kovi::log::warn!(
                "语音消息不可用，本轮已回退成文字: conversation_id={expected_conversation_id} singing={}",
                crate::yunxi::host_mediums::is_sing(content)
            );
        }
        // 表情包同样在 commit 之前解析：它只取决于 content 与素材库，不依赖路由与
        // 授权，提前不破坏上面那条不变量；读一张本地图也不是慢操作，不会拖垮 30 秒
        // 的 precommit 租约。放在这里还让"什么都没得发"的轮次在提交前就被挡住。
        let sticker_message =
            sticker_segment_for(content, speech_message.is_some(), expected_conversation_id);
        // 她只想发一张表情、那张却取不到时，**不能整轮沉默**：群里看到的会是
        // "她掉线了"（线上 2026-09-15 02:16:10 就是这么被丢掉的）。宿主替她说一句
        // 最短的实话，投递照常走完；她本来有正文的话，正文一个字都不动。
        let mut text_override = None;
        if speech_message.is_none() && content.as_text().trim().is_empty() {
            match missing_sticker_fallback(content, sticker_message.is_some()) {
                Some(fallback) => {
                    kovi::log::warn!(
                        "只发表情的这一轮表情取不到，改用兜底文字投递: conversation_id={expected_conversation_id} label={:?}",
                        crate::yunxi::host_mediums::sticker_label(content)
                    );
                    text_override = Some(fallback);
                }
                None if sticker_message.is_none() => {
                    kovi::log::warn!(
                        "这一轮没有任何可发送内容，投递已放弃: conversation_id={expected_conversation_id} sticker={:?}",
                        crate::yunxi::host_mediums::sticker_label(content)
                    );
                    return Ok(PortAnswer::Deferred {
                        reason: "empty_visible_delivery".to_string(),
                    });
                }
                None => {}
            }
        }
        // 必办 / 本轮产出已经准入。Host 上的后续回合仍握着 `active_incoming`，
        // 语义改写会换代；普通提交会把这条已生成的回复标成 Superseded，然后记
        // `outgoing_superseded_before_revalidation`（2026-10-23 群 784469488）。
        // 保护提交在换代时改挂当前票据，前面的回复继续发出去。主动消息不走这条。
        // 不能在提交里拆预留：拆掉之后后续回合的语义判定会过期，跟进本身被丢掉。
        let precommit = match with_send_stage_budget(
            SEND_STAGE_COMMIT,
            SEND_STAGE_COMMIT_BUDGET,
            expected_conversation_id,
            async {
                if must_handle {
                    begin_protected_outgoing_commit(outgoing).await
                } else {
                    begin_outgoing_commit(outgoing).await
                }
            },
        )
        .await
        .ok_or_else(|| send_stage_timeout_error(SEND_STAGE_COMMIT))?
        {
            Ok(precommit) => precommit,
            Err(OutgoingCommitRejection::Stale) => {
                crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                return Ok(PortAnswer::Deferred {
                    reason: "outgoing_superseded_before_revalidation".to_string(),
                });
            }
            Err(OutgoingCommitRejection::DuplicateIdempotency) => {
                crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                return Ok(PortAnswer::Outcome(
                    ExpressionOutcome::DeliveryIndeterminate {
                        reason: "outgoing_duplicate_idempotency_key".to_string(),
                        conversation_id: Some(expected_conversation_id),
                    },
                ));
            }
        };
        // Resolve the optional quote before the final destination check. Quote
        // degradation is stylistic; route and authorization are security
        // boundaries and therefore must be the last awaited lookups before
        // the serialized commit.
        let external_reply_to = if let Some(reply_to) = core_reply_to {
            match self
                .identity_store
                .qq_message_id_for_core(reply_to, expected_conversation_id)
                .await
            {
                Ok(Some(external_id)) => match i32::try_from(external_id) {
                    Ok(external_id) => Some(i64::from(external_id)),
                    Err(_) => {
                        kovi::log::warn!(
                            "Yunxi reply target was outside the OneBot message-id range; sending without a reply segment"
                        );
                        None
                    }
                },
                Ok(None) => {
                    kovi::log::warn!(
                        "Yunxi reply target had no QQ mapping in the expected conversation; sending without a reply segment"
                    );
                    None
                }
                Err(error) => {
                    kovi::log::warn!(
                        "Yunxi reply mapping lookup failed before route revalidation; sending without a reply segment: {error}"
                    );
                    None
                }
            }
        } else {
            None
        };
        // **"找谁"的读数**（§9.88 第三条）。放在这里而不是发送成功之后：
        // 读的就是**已经解析好的回复段**——与真发出去的是同一个值；
        // 而路由与授权仍然是提交前最后两个 await，顺序不受影响。
        let reply_target = classify_reply_target(
            external_reply_to,
            &crate::model::core_turn_source_ids_for_scope(expected_destination.reply_scope()).await,
        );
        bump_reply_target(reply_target);
        kovi::log::info!(
            "Yunxi 找谁：conversation_id={expected_conversation_id} 回复对象={}；{}",
            reply_target.label(),
            reply_target_tally().describe()
        );
        // 路由与授权是最后两个 await，各自前面再续一次租。
        if !precommit.renew().await {
            return Ok(PortAnswer::Deferred {
                reason: "outgoing_superseded_before_route_revalidation".to_string(),
            });
        }
        let route_guard = crate::yunxi::pin_delivery_routes().await;
        let revalidated = match revalidation_target {
            DeliveryRevalidationTarget::Conversation(conversation_id) => self
                .resolve_conversation_destination_without_authorization(conversation_id)
                .await
                .map(|destination| (conversation_id, destination)),
            DeliveryRevalidationTarget::Person(person_id) => self
                .resolve_person_destination(person_id)
                .await
                .map_err(|error| ActionPortError::new(error.to_string(), true))
                .map(|(route, destination)| (route.conversation_id, destination)),
        };
        let (conversation_id, destination) = match revalidated {
            Ok(current)
                if delivery_route_is_unchanged(
                    expected_conversation_id,
                    expected_destination,
                    Some(current),
                ) =>
            {
                current
            }
            Ok(_) => {
                drop(route_guard);
                mark_outgoing_failed(outgoing).await;
                crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                return Ok(PortAnswer::Deferred {
                    reason: "delivery_route_changed_before_commit".to_string(),
                });
            }
            Err(error) => {
                drop(route_guard);
                mark_outgoing_failed(outgoing).await;
                crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                return Err(error);
            }
        };
        let authorization = match destination {
            QqDestination::Group(group_id) => {
                match crate::group_access::authorize_group_send(group_id).await {
                    Ok(authorization) => Some(authorization),
                    Err(error) => {
                        drop(route_guard);
                        mark_outgoing_failed(outgoing).await;
                        crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                        return Err(ActionPortError::new(
                            format!("group_not_authorized_before_commit:{error}"),
                            false,
                        ));
                    }
                }
            }
            QqDestination::Private(_) => None,
        };
        // 兜底文字只在"本来没有正文"时出现，所以这里不会覆盖她写的话。
        let text = text_override
            .as_deref()
            .unwrap_or_else(|| content.as_text());
        let message = outbound_message(text, external_reply_to, speech_message, sticker_message);
        let fingerprint_content =
            serde_json::to_string(content).unwrap_or_else(|_| content.as_text().to_owned());
        let fingerprint = contextual_outgoing_fingerprint(
            destination.reply_scope(),
            &fingerprint_content,
            external_reply_to,
            &[],
            Some(idempotency_key),
        );
        let durable_attempt = match DeliveryAttempt::new(
            revalidation_target.ledger_action_kind(),
            revalidation_target.ledger_target(),
            conversation_id,
            destination.ledger_kind(),
            destination.external_id(),
            content,
            core_reply_to,
            external_reply_to,
        ) {
            Ok(attempt) => attempt,
            Err(error) => {
                drop(authorization);
                drop(route_guard);
                mark_outgoing_failed(outgoing).await;
                crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                return Err(ActionPortError::new(
                    format!("durable_delivery_envelope_invalid:{error}"),
                    false,
                ));
            }
        };
        let Some(mind_delivery_permit) =
            crate::yunxi::pin_mind_outgoing_fence_for_delivery(idempotency_key, must_handle).await
        else {
            drop(authorization);
            drop(route_guard);
            drop(precommit);
            crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
            kovi::log::warn!(
                "Yunxi Core delivery deferred: conversation_id={expected_conversation_id} reason=mind_snapshot_changed_before_commit must_handle={must_handle}"
            );
            crate::metrics::record_named("mind_fence_snapshot_defer", 1);
            return Ok(PortAnswer::Deferred {
                reason: "mind_snapshot_changed_before_commit".to_string(),
            });
        };
        let delivery_ticket = outgoing.ticket();
        let commit_result = precommit.commit(fingerprint, Some(idempotency_key)).await;
        let committed = match commit_result {
            Ok(committed) => committed,
            Err(OutgoingCommitRejection::Stale) => {
                drop(authorization);
                drop(route_guard);
                crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                return Ok(PortAnswer::Deferred {
                    reason: "outgoing_superseded_before_commit".to_string(),
                });
            }
            Err(OutgoingCommitRejection::DuplicateIdempotency) => {
                drop(authorization);
                drop(route_guard);
                crate::yunxi::discard_mind_outgoing_fence(idempotency_key);
                return Ok(PortAnswer::Outcome(
                    ExpressionOutcome::DeliveryIndeterminate {
                        reason: "outgoing_duplicate_idempotency_key".to_string(),
                        conversation_id: Some(conversation_id),
                    },
                ));
            }
        };
        // Mind proposals are tied to the same outgoing action key. Releasing
        // them only after the serialized commit prevents a superseded reply
        // from writing state inferred by a turn that never won the race.
        crate::yunxi::commit_mind_candidates(idempotency_key);
        let durable_commit = self
            .delivery_ledger
            .commit_attempt(idempotency_key, &durable_attempt)
            .await;
        drop(authorization);
        drop(route_guard);
        let durable_committed = match durable_commit {
            Ok(DeliveryCommitOutcome::Acquired(committed_delivery)) => committed_delivery,
            Ok(DeliveryCommitOutcome::AlreadyRecorded {
                status,
                external_message_id,
            }) => {
                let outcome =
                    recorded_delivery_outcome(status, external_message_id, conversation_id)?;
                if matches!(
                    outcome,
                    PortAnswer::Outcome(ExpressionOutcome::Delivered { .. })
                ) {
                    committed.mark_sent().await;
                } else {
                    drop(committed);
                }
                return Ok(outcome);
            }
            Ok(DeliveryCommitOutcome::EnvelopeConflict) => {
                committed.mark_failed().await;
                return Err(ActionPortError::new(
                    "durable_delivery_key_envelope_conflict",
                    false,
                ));
            }
            Err(error) => {
                committed.mark_failed().await;
                return Err(durable_commit_error(error));
            }
        };
        // 跨过不可逆边界的那一级：这里超时**不能**当作"没发出去"（请求可能已经
        // 到达平台），所以单独归为 DeliveryIndeterminate，交给上层按"结果未知"
        // 处理——这正是它与前面几级的区别。
        let Some(send_result) = with_send_stage_budget(
            "transport_send",
            SEND_STAGE_TRANSPORT_BUDGET,
            expected_conversation_id,
            MessageTransport::new(&self.bot).send(destination.message_destination(), message),
        )
        .await
        else {
            if let Err(ledger_error) = durable_committed.mark_unknown().await {
                kovi::log::warn!("transport timeout could not be marked Unknown: {ledger_error}");
            }
            drop(committed);
            return Ok(PortAnswer::Outcome(
                ExpressionOutcome::DeliveryIndeterminate {
                    reason: "qq_transport_timeout".to_string(),
                    conversation_id: Some(expected_conversation_id),
                },
            ));
        };
        drop(mind_delivery_permit);
        let message_id = match send_result {
            Ok(message_id) => {
                if let Err(error) = durable_committed.mark_sent(i64::from(message_id)).await {
                    // The network side effect is already irreversible. The
                    // guard records Unknown when possible, while Committed is
                    // itself a durable replay barrier if PostgreSQL is down.
                    kovi::log::warn!(
                        "QQ delivery succeeded but durable Sent persistence failed: {error}"
                    );
                }
                committed.mark_sent().await;
                message_id
            }
            Err(error) => {
                let indeterminate = error.is_indeterminate();
                if !indeterminate && error.is_group_send_denied() {
                    // 本地退避期间的跳过:发送方已记账,终态失败(不可重试)。
                    return Err(ActionPortError::new(
                        format!("qq_send_denied_backoff:{error}"),
                        false,
                    ));
                }
                if !indeterminate && qq_rejection_looks_muted(&error) {
                    // QQ 侧禁言/风控:记录退避并标记不可重试,避免在禁言
                    // 期间无限重试同一批回复。
                    if let MessageDestination::Group(group_id) = destination.message_destination() {
                        crate::model::send_guard::record_rejection(group_id).await;
                    }
                    return Err(ActionPortError::new(
                        format!("qq_send_denied:{error}"),
                        false,
                    ));
                }
                if indeterminate {
                    if let Err(ledger_error) = durable_committed.mark_unknown().await {
                        kovi::log::warn!(
                            "indeterminate QQ delivery could not be marked Unknown: {ledger_error}"
                        );
                    }
                    drop(committed);
                    return Ok(PortAnswer::Outcome(
                        ExpressionOutcome::DeliveryIndeterminate {
                            reason: "qq_send_indeterminate".to_owned(),
                            conversation_id: Some(conversation_id),
                        },
                    ));
                } else {
                    if let Err(ledger_error) =
                        durable_committed.mark_failed("qq_transport_rejected").await
                    {
                        kovi::log::warn!(
                            "rejected QQ delivery could not be marked Failed: {ledger_error}"
                        );
                    }
                    committed.mark_failed().await;
                }
                return Err(ActionPortError::new(
                    format!("qq_send_failed:{error}"),
                    true,
                ));
            }
        };
        record_standalone_bot_message(destination.reply_scope(), delivery_ticket, message_id, text)
            .await;
        let core_message_id = MessageId::new();
        if let Err(error) = self
            .identity_store
            .record_qq_message_mapping(
                core_message_id,
                conversation_id,
                i64::from(message_id),
                "outbound",
            )
            .await
        {
            // The platform send is already irreversible. Reporting the whole
            // action as failed would make reliable schedulers retry and send a
            // duplicate message, so retain successful delivery and surface the
            // degraded reply-mapping state through diagnostics instead.
            kovi::log::warn!(
                "Yunxi outbound message mapping could not be persisted after QQ delivery: {error}"
            );
        }
        Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
            external_reference: Some(format!("qq-message:{message_id}")),
            message_id: Some(core_message_id),
            conversation_id: Some(conversation_id),
        }))
    }

    async fn prepared_outgoing(
        &self,
        scope: ReplyScope,
        content: &MessageContent,
        idempotency_key: &str,
        allow_proactive_fallback: bool,
    ) -> Option<OutgoingToken> {
        let fingerprint = outgoing_fingerprint(content.as_text());
        // Core batches are prepared before the runtime adds platform-specific
        // envelope fields, so bind lookup to the durable action key. Retain
        // the legacy content-only lookup for old/proactive callers.
        let action_fingerprint = action_outgoing_fingerprint(content.as_text(), idempotency_key);
        let prepared = find_prepared_outgoing(scope, action_fingerprint).await;
        let prepared = match prepared {
            Some(prepared) => Some(prepared),
            None => find_prepared_outgoing(scope, fingerprint).await,
        };
        let (outgoing, source) = match prepared {
            // ReachOut is always proactive. Even an exact content collision
            // must not let it consume a reactive user's prepared reply.
            // 只有**主动消息**可以在这条回退里被消费：回复不能（原意），提醒/任务投递/系统
            // 告知更不能——它们必须执行（台账 §20.3 F2）。
            Some((_, source))
                if allow_proactive_fallback && source != OutgoingSource::Proactive =>
            {
                return None;
            }
            Some(prepared) => prepared,
            None if allow_proactive_fallback => (
                prepare_proactive_outgoing_if_idle_with_semantic_preview(
                    scope,
                    fingerprint,
                    Some(content.as_text()),
                )
                .await?,
                OutgoingSource::Proactive,
            ),
            None => return None,
        };
        if source == OutgoingSource::Proactive {
            let grace_ms = crate::config::get().proactive().prepared_grace_ms();
            if grace_ms > 0 {
                kovi::tokio::time::sleep(std::time::Duration::from_millis(grace_ms)).await;
            }
        }
        Some(outgoing)
    }

    /// Execute a Core tool action only when the action carries enough
    /// canonical context to reconstruct one concrete QQ turn. Core actions
    /// intentionally do not carry raw QQ ids, so an anonymous/global tool
    /// request is rejected instead of being guessed into a host operation.
    async fn execute_tool(
        &self,
        action: &ActAction,
    ) -> Result<PortAnswer<ActOutcome>, ActionPortError> {
        // 这里认领的是**宿主自己在计划时投机领的**那张票。Core 不会通知"这条动作没跑到"
        // （台账 §17），所以没被认领的票由 registry 的租期自己回收——见
        // `HOST_TOOL_TURN_LEASE`。别在这里补"释放"逻辑：那等于把泄漏风险搬回给调用方。
        let Some(claim) = self
            .tool_turns
            .claim_with_context(
                action.idempotency_key(),
                action.scope,
                &action.tool_name,
                &action.input,
            )
            .await
        else {
            return Ok(PortAnswer::Deferred {
                reason: "tool_turn_capability_missing".to_string(),
            });
        };
        let ticket = claim.ticket;
        // 工具执行 + 票释放**整段**兜底（见 `CORE_TOOL_ACTION_TIMEOUT`）：端口不返回
        // 就等于整个认知循环停摆，所以超时也必须回一个结果。
        bounded_tool_action(CORE_TOOL_ACTION_TIMEOUT, &action.tool_name, async {
            let result = async {
                let source_message_id = claim.source_message_id;
                let allowance = claim.allowance;
                let Some(registry) = tool_registry() else {
                    return Ok(PortAnswer::Deferred {
                        reason: "tool_registry_unavailable".to_string(),
                    });
                };
                let actor = action
                    .actor()
                    .ok_or_else(|| ActionPortError::new("tool_actor_required", false))?;
                let actor_user_id = self.resolve_tool_actor_user_id(actor).await?;

                let (expected_conversation_id, expected_destination) = match action.scope {
                    ActionScope::Conversation(conversation_id) => {
                        if self
                            .identity_store
                            .get(conversation_id, actor)
                            .await
                            .map_err(|error| {
                                ActionPortError::new(
                                    format!("tool_scope_membership_failed:{error}"),
                                    true,
                                )
                            })?
                            .is_none()
                        {
                            return Err(ActionPortError::new(
                                "tool_scope_membership_required",
                                false,
                            ));
                        }
                        let destination = self
                            .resolve_conversation_destination_without_authorization(conversation_id)
                            .await?;
                        (conversation_id, destination)
                    }
                    ActionScope::Person(person_id) => {
                        if person_id != actor {
                            return Err(ActionPortError::new(
                                "tool_person_scope_actor_mismatch",
                                false,
                            ));
                        }
                        let (route, destination) = self
                            .resolve_person_destination(person_id)
                            .await
                            .map_err(|error| ActionPortError::new(error.to_string(), true))?;
                        (route.conversation_id, destination)
                    }
                    ActionScope::Global => {
                        return Ok(PortAnswer::Deferred {
                            reason: "global_tool_scope_requires_host_context".to_string(),
                        });
                    }
                };
                if ticket.scope() != expected_destination.reply_scope() {
                    return Ok(PortAnswer::Deferred {
                        reason: "tool_turn_capability_scope_mismatch".to_string(),
                    });
                }

                let arguments =
                    serde_json::from_str::<serde_json::Value>(&action.input).map_err(|error| {
                        ActionPortError::new(format!("tool_input_invalid:{error}"), false)
                    })?;
                let Some(arguments) = arguments.as_object().cloned() else {
                    return Err(ActionPortError::new(
                        "tool_input_must_be_json_object",
                        false,
                    ));
                };
                // Route deletion and authorization revocation take the corresponding
                // write locks. Pin both snapshots through the Host commit point, but
                // never across ToolRegistry execution or external I/O.
                let route_guard = crate::yunxi::pin_delivery_routes().await;
                let current_actor_user_id = match self.resolve_tool_actor_user_id(actor).await {
                    Ok(user_id) if user_id == actor_user_id => user_id,
                    Ok(_) => {
                        drop(route_guard);
                        return Ok(PortAnswer::Deferred {
                            reason: "tool_actor_route_changed_before_commit".to_string(),
                        });
                    }
                    Err(error) => {
                        drop(route_guard);
                        return Err(error);
                    }
                };
                if let ActionScope::Conversation(conversation_id) = action.scope {
                    match self.identity_store.get(conversation_id, actor).await {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            drop(route_guard);
                            return Err(ActionPortError::new(
                                "tool_scope_membership_revoked_before_commit",
                                false,
                            ));
                        }
                        Err(error) => {
                            drop(route_guard);
                            return Err(ActionPortError::new(
                                format!("tool_scope_membership_revalidation_failed:{error}"),
                                true,
                            ));
                        }
                    }
                }
                let current_route = match action.scope {
                    ActionScope::Conversation(conversation_id) => self
                        .resolve_conversation_destination_without_authorization(conversation_id)
                        .await
                        .map(|destination| (conversation_id, destination)),
                    ActionScope::Person(person_id) => self
                        .resolve_person_destination(person_id)
                        .await
                        .map_err(|error| ActionPortError::new(error.to_string(), true))
                        .map(|(route, destination)| (route.conversation_id, destination)),
                    ActionScope::Global => {
                        unreachable!("global tool scopes return before revalidation")
                    }
                };
                let (_, destination) = match current_route {
                    Ok(current)
                        if delivery_route_is_unchanged(
                            expected_conversation_id,
                            expected_destination,
                            Some(current),
                        ) =>
                    {
                        current
                    }
                    Ok(_) => {
                        drop(route_guard);
                        return Ok(PortAnswer::Deferred {
                            reason: "tool_route_changed_before_commit".to_string(),
                        });
                    }
                    Err(error) => {
                        drop(route_guard);
                        return Err(error);
                    }
                };
                if ticket.scope() != destination.reply_scope() {
                    drop(route_guard);
                    return Ok(PortAnswer::Deferred {
                        reason: "tool_turn_capability_route_mismatch".to_string(),
                    });
                }
                let group_authorization = match destination {
                    QqDestination::Group(group_id) => {
                        match crate::group_access::authorize_group_send(group_id).await {
                            Ok(authorization) => Some(authorization),
                            Err(error) => {
                                drop(route_guard);
                                return Err(ActionPortError::new(
                                    format!("tool_group_authorization_revoked:{error}"),
                                    false,
                                ));
                            }
                        }
                    }
                    QqDestination::Private(_) => None,
                };
                let configured_owner = crate::config::get().identity().owner_person_id();
                let is_main_admin = configured_owner
                    .is_some_and(|owner| owner == actor.into_uuid())
                    || (configured_owner.is_none()
                        && self
                            .bot
                            .get_main_admin()
                            .ok()
                            .is_some_and(|main_admin| main_admin == current_actor_user_id));
                // The Core action has no raw group-admin proof. Restrict admin tools
                // to the Host's main administrator, re-evaluated at commit time.
                let is_admin = is_main_admin;
                let group_paused = match destination {
                    QqDestination::Group(group_id) => {
                        crate::model::utils::is_group_paused(group_id).await
                    }
                    QqDestination::Private(_) => false,
                };
                let Some(mind_delivery_permit) =
                    crate::yunxi::pin_mind_outgoing_fence(action.idempotency_key()).await
                else {
                    drop(group_authorization);
                    drop(route_guard);
                    return Ok(PortAnswer::Deferred {
                        reason: "mind_snapshot_changed_before_tool_effect".to_string(),
                    });
                };
                if !mark_active(ticket).await {
                    drop(group_authorization);
                    drop(route_guard);
                    return Ok(PortAnswer::Deferred {
                        reason: "tool_turn_capability_stale_before_commit".to_string(),
                    });
                }
                if !is_current(ticket).await {
                    drop(group_authorization);
                    drop(route_guard);
                    return Ok(PortAnswer::Deferred {
                        reason: "tool_turn_capability_stale_at_effect_boundary".to_string(),
                    });
                }
                let context = ToolExecutionContext {
                    subject_id: current_actor_user_id,
                    actor_user_id: current_actor_user_id,
                    speaker_person_id: crate::yunxi::person_id_for_qq(current_actor_user_id).await,
                    encoding: None,
                    is_admin,
                    is_main_admin,
                    context: "yunxi_core_tool",
                    destination: destination.message_destination(),
                    source_message_id,
                    scheduled: false,
                    group_paused,
                    runtime_bot: Some(Arc::clone(&self.bot)),
                    sticker_teaching: None,
                    requires_reminder_create: false,
                    requires_agent_run_create: false,
                    requires_group_message_send: false,
                    requires_group_followup: false,
                    requires_external_tool: false,
                    tool_request: false,
                    allow_reply_actions: false,
                };
                // 执行边的最后一道硬拦：档位与可用性都按**此刻**的事实重算。清单收窄只是
                // "不告诉她有这些工具"，被注入或幻觉出来的工具名必须在这里被拦掉；顺带也把
                // 注册之后才变化的状态（群被暂停、管理员身份被撤、素材库没了）重新算一遍。
                if !registry.available_for_allowance(&action.tool_name, &context, allowance) {
                    drop(mind_delivery_permit);
                    drop(group_authorization);
                    drop(route_guard);
                    return Ok(PortAnswer::Deferred {
                        reason: "tool_allowance_rejected_at_effect_boundary".to_string(),
                    });
                }
                drop(group_authorization);
                drop(route_guard);
                crate::yunxi::commit_mind_candidates(action.idempotency_key());
                let revalidator: Arc<dyn ToolEffectRevalidator> =
                    Arc::new(CoreToolEffectRevalidator {
                        adapter: self.clone(),
                        registry: Arc::clone(&registry),
                        action: action.clone(),
                        ticket,
                        source_message_id,
                        expected_actor_user_id: actor_user_id,
                        expected_conversation_id,
                        expected_destination,
                    });
                let execution_started = std::time::Instant::now();
                let result = registry
                    .execute_with_revalidation(
                        &action.tool_name,
                        arguments,
                        context,
                        ticket,
                        revalidator,
                        allowance,
                    )
                    .await;
                drop(mind_delivery_permit);
                // 端口这一侧是"工具结果有没有真的回到 Core"的唯一凭据：Core 内部没有日志，
                // 而失败之后该有的那一轮跟进一旦丢了，用户看到的就是她莫名不说话
                // （2026-09-16：一通没拨出去的电话之后全程沉默，日志里查不到痕迹）。
                // 成功失败都留一行，代价是每个 Core 工具动作一行——工具动作本来就是有
                // 副作用、值得事后复盘的那一类。
                kovi::log::info!(
                    "Yunxi Core tool action finished: tool={} succeeded={} elapsed_ms={}",
                    action.tool_name,
                    result.succeeded,
                    execution_started.elapsed().as_millis(),
                );
                if result.succeeded {
                    return Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                        operation: action.tool_name.clone(),
                        output: bounded_core_tool_text(
                            &result.content,
                            MAX_TOOL_RESULT_CHARS,
                            MAX_TOOL_RESULT_BYTES,
                        ),
                    }));
                }
                Ok(PortAnswer::Outcome(ActOutcome::ToolFailed {
                    operation: action.tool_name.clone(),
                    error_category: "tool_execution_failed".to_string(),
                    detail: bounded_core_tool_text(
                        &result.content,
                        MAX_TOOL_ERROR_DETAIL_CHARS,
                        MAX_TOOL_ERROR_DETAIL_BYTES,
                    ),
                }))
            }
            .await;
            // Capability claims carry the active incoming ticket. Every path
            // after a successful claim, including validation and authorization
            // failures above, must release that ticket before returning.
            // 票自带租期（§17），所以释放这一步也有上限：宁可让它过期，也不拖住回合。
            if kovi::tokio::time::timeout(TOOL_TICKET_RELEASE_TIMEOUT, finish(ticket))
                .await
                .is_err()
            {
                eprintln!(
                    "[WARN] QQ 工具票释放超时（{} 秒）：交给租期自行回收，不拖住回合",
                    TOOL_TICKET_RELEASE_TIMEOUT.as_secs()
                );
            }
            result
        })
        .await
    }
}

/// 给一次工具动作套上宿主侧的硬上限（见 [`CORE_TOOL_ACTION_TIMEOUT`]）。
///
/// 抽成函数是为了**能测**：超时那一刻的映射（→ `ToolFailed{host_action_timeout}`）
/// 是这条兜底唯一的可观察契约——它决定"卡住"对 Core 而言长什么样。
async fn bounded_tool_action<F>(
    limit: std::time::Duration,
    tool_name: &str,
    action: F,
) -> Result<PortAnswer<ActOutcome>, ActionPortError>
where
    F: std::future::Future<Output = Result<PortAnswer<ActOutcome>, ActionPortError>>,
{
    match kovi::tokio::time::timeout(limit, action).await {
        Ok(result) => result,
        Err(_) => {
            eprintln!(
                "[ERROR] QQ 工具动作超过 {} 秒未返回（工具 {tool_name}）：按失败收尾，不让认知循环停摆",
                limit.as_secs(),
            );
            Ok(PortAnswer::Outcome(ActOutcome::ToolFailed {
                operation: tool_name.to_owned(),
                error_category: "host_action_timeout".to_string(),
                detail: format!("宿主在 {} 秒内没有完成这个工具动作", limit.as_secs()),
            }))
        }
    }
}

fn durable_commit_error(error: DeliveryCommitError) -> ActionPortError {
    match error {
        DeliveryCommitError::OwnerMissing { .. } => {
            ActionPortError::new(format!("durable_delivery_owner_missing:{error}"), false)
        }
        DeliveryCommitError::Ledger(_) => {
            ActionPortError::new(format!("durable_delivery_ledger_unavailable:{error}"), true)
        }
    }
}

impl DeliveryResolver for QqActionAdapter {
    fn resolve<'a>(&'a self, person_id: yunxi_core::PersonId) -> DeliveryResolverFuture<'a> {
        Box::pin(async move {
            self.resolve_person_destination(person_id)
                .await
                .map(|(route, _)| route)
        })
    }
}

impl ChannelAdapter for QqActionAdapter {
    fn platform_id(&self) -> PlatformId {
        PlatformId::new("qq").expect("qq is a valid Core platform id")
    }

    fn capabilities(&self) -> EnvironmentCapabilities {
        let mut capabilities = EnvironmentCapabilities::new([
            ActionDescriptor::new(ActionCapability::Speak),
            ActionDescriptor::new(ActionCapability::Speak),
            ActionDescriptor::new(ActionCapability::Act),
        ]);
        // Core refuses a tool the host has not declared, so the declarations
        // have to travel with the capability. Without them every tool call
        // would be rejected — including her own.
        let Some(registry) = crate::model::tool_registry() else {
            return capabilities;
        };
        // 每个工具顺带贴上它属于哪一片：`yunxi_core` 的校准账本要靠它把
        // "这一片都不好用"和"这一个端点挂了"分开（见 `declared_domains`）。
        let domains = registry.declared_domains();
        capabilities
            .actions
            .extend(
                registry
                    .declared_effects()
                    .into_iter()
                    .map(|(name, effect, foreign)| {
                        let descriptor = ActionDescriptor::tool(name.clone(), effect, foreign);
                        match domains.get(&name) {
                            Some(domain) => descriptor.with_domain(domain.clone()),
                            None => descriptor,
                        }
                    }),
            );
        capabilities
    }

    fn execution_timer(&self) -> ExecutionTimer {
        // The QQ host runs on Kovi's Tokio runtime, so it really does provide
        // the timer Core's action-execution budget needs. Declaring it here
        // keeps this seam honest for any caller that installs the adapter into
        // a `CoreHost`.
        ExecutionTimer::Declared
    }
}

impl ActionPort for QqActionAdapter {
    fn execute_expression<'a>(
        &'a self,
        speak: &'a yunxi_core::SpeakAction,
    ) -> yunxi_core::ExpressionPortFuture<'a> {
        Box::pin(async move {
            match speak.target {
                // 回复：落点已经是会话本身。
                SpeakTarget::Conversation(conversation_id) => {
                    let destination =
                        match self.resolve_conversation_destination(conversation_id).await {
                            Ok(destination) => destination,
                            Err(error) => {
                                release_prepared_action(&speak.content, speak.idempotency_key())
                                    .await;
                                return Err(error);
                            }
                        };
                    let reply_to = speak.reply_to;
                    let Some(outgoing) = self
                        .prepared_outgoing(
                            destination.reply_scope(),
                            &speak.content,
                            speak.idempotency_key(),
                            false,
                        )
                        .await
                    else {
                        return Ok(PortAnswer::Deferred {
                            reason: "outgoing_not_prepared".to_string(),
                        });
                    };
                    // **回复的"读 + 打字"停顿**（见 `model::reply_pacing`）：这是
                    // Core 那条链路唯一该等的地方——出站票已经拿到、马上就要跨过
                    // 不可逆边界，等待也放在发送预算（`SEND_STAGE_TRANSPORT_BUDGET`）
                    // **之外**，免得把配速算成发送超时。
                    //
                    // 三条不收：主动开口（`motive` 有值，它有自己的 `prepared_grace_ms`）、
                    // 语音与歌声（那是"说出来"，不是打字；合成本来就要时间）、
                    // 只发一张表情的回合（没有字可打）。
                    //
                    // 等的时候顺手把私聊原生的"对方正在输入…"点亮（群聊没有这个状态）。
                    // 它只活在等待窗口里，发完就停；发送本身只有一处调用。
                    //
                    // 气泡**之间**的间隔：Core 一次回合里逐条发气泡，每条都进这里，
                    // 手里没有"第几条"的下标。靠 `recent_bubble_sent` 认出"第一条已经
                    // 发过、这一条是后续"——后续条改走气泡间延迟（只算打字，不再读
                    // 一遍对方那条），第一条仍走"读 + 打字"。私聊才区分；群聊两条都
                    // 走第一条那一档，群聊行为不变。
                    let reply_scope = destination.reply_scope();
                    let typing = if pace_this_reply(speak) {
                        let pacing = crate::config::get().reply_pacing().clone();
                        let is_subsequent = matches!(destination, QqDestination::Private(_))
                            && crate::model::reply_pacing::recent_bubble_sent(reply_scope).await;
                        let typing = match destination {
                            QqDestination::Private(user_id) => {
                                crate::model::reply_pacing::TypingIndicator::start(
                                    &self.bot, user_id, &pacing,
                                )
                            }
                            QqDestination::Group(_) => None,
                        };
                        if is_subsequent {
                            crate::model::reply_pacing::pace_subsequent_bubble(
                                &pacing,
                                reply_scope,
                                speak.content.as_text().chars().count(),
                                "core",
                            )
                            .await;
                        } else {
                            crate::model::reply_pacing::pace_first_bubble(
                                &pacing,
                                reply_scope,
                                speak.content.as_text().chars().count(),
                                None,
                                "core",
                            )
                            .await;
                        }
                        typing
                    } else {
                        None
                    };
                    let sent = self
                        .send_to_destination_with_retry(QqSendContext {
                            revalidation_target: DeliveryRevalidationTarget::Conversation(
                                conversation_id,
                            ),
                            expected_destination: destination,
                            content: &speak.content,
                            reply_to,
                            expected_conversation_id: conversation_id,
                            idempotency_key: speak.idempotency_key(),
                            outgoing,
                            must_handle: speak.is_turn_output,
                        })
                        .await;
                    // 发成功之后记一笔：下一条进这里时就能被认成"后续条"。
                    if sent.is_ok() && matches!(destination, QqDestination::Private(_)) {
                        crate::model::reply_pacing::note_bubble_sent(reply_scope).await;
                    }
                    if let Some(typing) = typing {
                        typing.stop();
                    }
                    sent
                }
                // 主动接触一个人：先把人解析成一个当前可投递的会话。
                SpeakTarget::Person(person_id) => {
                    // 媒介是**本宿主的电话**：走外呼通道，**不**落回消息。
                    //
                    // 这里按宿主自己的媒介名分派，**不**按 Core 的 `rings_peer`：那个属性是
                    // Core 用来判"要不要要求一个人作为目标"的，不是宿主的投递路由。哪天宿主
                    // 再加一个"会响但走另一条路"的媒介（视频通话），按 `rings_peer` 分派会让
                    // 它错误地走进拨号通道。
                    //
                    if crate::yunxi::host_mediums::is_call(&speak.medium) {
                        return self.place_reach_out_call(speak).await;
                    }
                    // **宿主在自己的通道边界上决定用不用电话。** Core 决定"说给谁、
                    // 说什么"，通道归宿主：所以这一步在投递层，而不是让判定去认一个它
                    // 不认识的媒介名（`qq.call` 是宿主的词汇，Core 只按属性判）。
                    //
                    // 退回消息是安全的那一侧：她的措辞不再按电话开场写（措辞在 Core，
                    // 它不知道宿主会用哪条通道），所以"当正文发出去很怪"那件事不存在了。
                    // Shadow-mode World Model：一次高价值主动接触**发出去之前**，
                    // 让世界模型模拟一遍"现在发 / 缓一缓"（v4 附录 §8）。纯值 +
                    // 模拟结局，永远不影响这次发送本身。它原本挂在无桥那条
                    // `send_reach_out` 上，那条路随主动接触并入回合而消失，于是搬到这里。
                    self.simulate_reach_out_delivery();
                    if self.should_place_reach_out_call(speak).await
                        && let Some(call) = call_action_for(speak)
                    {
                        return self.place_reach_out_call(&call).await;
                    }
                    let (route, destination) =
                        match self.resolve_person_destination(person_id).await {
                            Ok(resolved) => resolved,
                            Err(error) => {
                                release_prepared_action(&speak.content, speak.idempotency_key())
                                    .await;
                                return Err(ActionPortError::new(error.to_string(), true));
                            }
                        };
                    let Some(outgoing) = self
                        .prepared_outgoing(
                            destination.reply_scope(),
                            &speak.content,
                            speak.idempotency_key(),
                            true,
                        )
                        .await
                    else {
                        return Ok(PortAnswer::Deferred {
                            reason: "outgoing_not_prepared".to_string(),
                        });
                    };
                    self.send_to_destination_with_retry(QqSendContext {
                        revalidation_target: DeliveryRevalidationTarget::Person(person_id),
                        expected_destination: destination,
                        content: &speak.content,
                        reply_to: None,
                        expected_conversation_id: route.conversation_id,
                        idempotency_key: speak.idempotency_key(),
                        outgoing,
                        must_handle: speak.is_turn_output,
                    })
                    .await
                }
            }
        })
    }

    fn execute_act<'a>(
        &'a self,
        action: &'a yunxi_core::ActAction,
    ) -> yunxi_core::ActPortFuture<'a> {
        Box::pin(async move { self.execute_tool(action).await })
    }
}

async fn release_prepared_action(content: &MessageContent, key: &str) {
    let action_fingerprint = action_outgoing_fingerprint(content.as_text(), key);
    if let Some((token, _)) = find_prepared_outgoing_by_fingerprint(action_fingerprint).await {
        mark_outgoing_failed(token).await;
    }
    crate::yunxi::discard_mind_outgoing_fence(key);
}

/// Core 把这一轮标记成语音时，尝试合成一条可直接发送的 QQ 语音消息。
///
/// 返回 `None` 表示这一轮没有可发的语音（没标记、配置关闭、合成或落盘失败），
/// 调用方应当按文字发送——语音只是表达方式，不该把回复弄丢。
async fn voice_message_for(
    content: &MessageContent,
    voice_config: &crate::config::QqVoiceConfig,
) -> Option<Message> {
    if !crate::yunxi::host_mediums::is_voice(content) {
        return None;
    }
    crate::voice_reply::build_voice_message(voice_config, content.as_text()).await
}

/// 需要"说出来"的内容：唱歌优先（带旋律），唱不出来就退成念歌词；都失败返回
/// `None`，调用方按文字发送。唱歌服务不可用时不会把一条该唱的消息变成哑巴。
async fn speech_message_for(
    content: &MessageContent,
    voice_config: &crate::config::QqVoiceConfig,
    sing_config: &crate::config::QqSingConfig,
) -> Option<Message> {
    if let Some(template) = crate::yunxi::host_mediums::sing_template(content) {
        if let Some(sung) = crate::sing_reply::build_sing_message(
            voice_config,
            sing_config,
            template,
            content.as_text(),
        )
        .await
        {
            return Some(sung);
        }
        kovi::log::warn!("唱歌失败，本轮改用语音念出来: template={template}");
        return crate::voice_reply::build_voice_message(voice_config, content.as_text()).await;
    }
    voice_message_for(content, voice_config).await
}

/// 这一条说话动作要不要吃"读 + 打字"的停顿。
///
/// 三类不收，各有各的理由：
///
/// - **主动开口**（`motive` 有值）：那不是回复别人，而且它自己在
///   `prepared_outgoing` 里已经有 `prepared_grace_ms` 那段等待；
/// - **语音 / 歌声**：那是"说出来"不是"打字"，合成本来就要时间；
/// - **只发一张表情**：没有字可打。
///
/// 判据只有这一处：加新的内容形态时在这里决定，而不是让每个调用点各判一次。
fn pace_this_reply(speak: &yunxi_core::SpeakAction) -> bool {
    if speak.motive.is_some() {
        return false;
    }
    let content = &speak.content;
    if crate::yunxi::host_mediums::is_voice(content) || crate::yunxi::host_mediums::is_sing(content)
    {
        return false;
    }
    crate::yunxi::host_mediums::sticker_label(content).is_none()
}

/// 组装要发给 QQ 的那条消息：语音优先，合成成功时整条消息只有 `record` 段
/// （语音消息承载不了引用）；否则退回文字，引用照旧挂在第一条上，表情包贴在
/// 文字后面（QQ 允许文字与图片同处一条消息）。
fn outbound_message(
    text: &str,
    reply_to: Option<i64>,
    voice: Option<Message>,
    sticker: Option<Segment>,
) -> Message {
    if let Some(voice) = voice {
        return voice;
    }
    let mut message = Message::new();
    if let Some(reply_to) = reply_to {
        message.push(Segment::new("reply", json!({ "id": reply_to })));
    }
    if !text.is_empty() {
        message.push_text(text);
    }
    if let Some(sticker) = sticker {
        message.push(sticker);
    }
    message
}

/// 只发一张表情、那张又取不到时，宿主补的一句文字。
///
/// 返回 `None` 表示"照旧按空内容处理"（她本来有正文，或者压根没要求发表情）。
/// 有正文时不动正文：表情发不出去不该把已经写好的话也换掉。
fn missing_sticker_fallback(content: &MessageContent, sticker_resolved: bool) -> Option<String> {
    if sticker_resolved || !content.as_text().trim().is_empty() {
        return None;
    }
    let label = crate::yunxi::host_mediums::sticker_label(content)?;
    Some(crate::sticker_library::unavailable_sticker_reply(label))
}

/// 解析这一轮要附带的表情包素材段。
///
/// 语音/歌声整条替换消息（`record` 段），承载不了图片，所以发声轮次不再附带表情；
/// 素材库关掉、标签不在库里、文件读不出来、内容不像图片时都返回 `None`，投递退回
/// 纯文字——一张图发不出去不该把整条回复带走。
fn sticker_segment_for(
    content: &MessageContent,
    voiced: bool,
    conversation_id: ConversationId,
) -> Option<Segment> {
    let label = crate::yunxi::host_mediums::sticker_label(content)?;
    if voiced {
        kovi::log::warn!(
            "语音/歌声与表情包同时标记，本轮只发声: conversation_id={conversation_id} label={label}"
        );
        return None;
    }
    match crate::sticker_library::build_sticker_segment(label) {
        Some(segment) => Some(segment),
        None => {
            kovi::log::warn!(
                "表情包素材不可用，本轮只发文字: conversation_id={conversation_id} label={label}"
            );
            None
        }
    }
}

fn recorded_delivery_outcome(
    status: DeliveryStatus,
    external_message_id: Option<i64>,
    conversation_id: ConversationId,
) -> Result<PortAnswer<ExpressionOutcome>, ActionPortError> {
    match status {
        DeliveryStatus::Sent => Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
            external_reference: external_message_id
                .map(|message_id| format!("qq-message:{message_id}")),
            message_id: None,
            conversation_id: Some(conversation_id),
        })),
        DeliveryStatus::Prepared | DeliveryStatus::Committed | DeliveryStatus::Unknown => Ok(
            PortAnswer::Outcome(ExpressionOutcome::DeliveryIndeterminate {
                reason: format!("durable_delivery_already_{status}"),
                conversation_id: Some(conversation_id),
            }),
        ),
        DeliveryStatus::Failed => Err(ActionPortError::new(
            "durable_delivery_failed_row_was_not_reacquired",
            false,
        )),
    }
}

fn bounded_core_tool_text(value: &str, max_chars: usize, max_bytes: usize) -> String {
    let mut bounded = String::with_capacity(value.len().min(max_bytes));
    for character in value.chars().take(max_chars) {
        if bounded.len().saturating_add(character.len_utf8()) > max_bytes {
            break;
        }
        bounded.push(character);
    }
    bounded
}

fn delivery_route_is_unchanged(
    expected_conversation_id: ConversationId,
    expected_destination: QqDestination,
    current: Option<(ConversationId, QqDestination)>,
) -> bool {
    current == Some((expected_conversation_id, expected_destination))
}

fn delivery_authorization_allows(
    destination: QqDestination,
    group_authorized: Option<bool>,
) -> bool {
    match destination {
        QqDestination::Group(_) => group_authorized == Some(true),
        QqDestination::Private(_) => true,
    }
}

fn parse_qq_destination(
    external_id: &str,
    kind: ConversationKind,
    current_self_id: Option<i64>,
) -> Option<QqDestination> {
    match kind {
        ConversationKind::Group => external_id
            .strip_prefix("group:")
            .and_then(parse_positive_i64)
            .map(QqDestination::Group),
        ConversationKind::Direct => {
            let mut parts = external_id.split(':');
            if parts.next() != Some("direct") {
                return None;
            }
            let self_id = parts.next()?;
            let peer_user_id = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            let self_id = parse_positive_i64(self_id)?;
            let peer_user_id = parse_positive_i64(peer_user_id)?;
            if current_self_id != Some(self_id) {
                return None;
            }
            Some(QqDestination::Private(peer_user_id))
        }
        ConversationKind::System => None,
    }
}

fn parse_positive_i64(value: &str) -> Option<i64> {
    value.parse::<i64>().ok().filter(|value| *value > 0)
}

fn value_as_i64(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| value.as_str().and_then(|value| value.parse::<i64>().ok()))
}

fn format_api_return(value: &kovi::ApiReturn) -> String {
    format!(
        "status={} retcode={} data={} echo={}",
        value.status, value.retcode, value.data, value.echo
    )
}

#[cfg(test)]
mod tests {
    use super::{
        ActionPortError, ReplyTarget, SEND_PIPELINE_RETRIES, SEND_STAGE_AUTHORIZE,
        SEND_STAGE_AUTHORIZE_BUDGET, SEND_STAGE_COMMIT, SEND_STAGE_COMMIT_BUDGET,
        SEND_STAGE_RESOLVE, SEND_STAGE_RESOLVE_BUDGET, SEND_STAGE_TRANSPORT_BUDGET,
        bounded_tool_action, call_action_for, call_medium_wanted, classify_reply_target,
        missing_sticker_fallback, pace_this_reply, retry_definitely_not_sent,
        send_failure_is_definitely_not_sent, send_stage_timeout_error,
    };
    use yunxi_core::{ActOutcome, SpeakAction};

    /// **"找谁"那三个格子分得开**（第 3 步 §9.88 第三条的第一条读数）。
    ///
    /// 这一格此前完全没有读数：§9.88 查明"找谁"已经是模型决定的，但**没有生产者**
    /// 去记它选了谁——于是"她选得对不对"在数据上无从谈起。
    ///
    /// 变异（三条都要跑）：
    /// ① `Current` 与 `Earlier` 两个分支对调 ⇒ 第 2/3 条断言红；
    /// ② `None` 那一支改成 `Current`（把"没指名"算成"回的当下"）⇒ 第 1 条断言红；
    /// ③ 用 `sources.is_empty()` 代替"包含判断" ⇒ 第 3 条断言红。
    #[test]
    fn the_reply_target_reading_separates_the_three_cases() {
        // 没有回复段（或者意图里那条映射失败、被降级成不带回复段）⇒ 说给房间听。
        assert_eq!(classify_reply_target(None, &[10, 11]), ReplyTarget::Room);
        assert_eq!(classify_reply_target(None, &[]), ReplyTarget::Room);
        // 指的就是这一轮在答的那条 ⇒ 当下这条（手写公式的默认行为）。
        assert_eq!(
            classify_reply_target(Some(11), &[10, 11]),
            ReplyTarget::Current
        );
        assert_eq!(
            classify_reply_target(Some(10), &[10, 11]),
            ReplyTarget::Current
        );
        // 指的是别的一条（更早的，或她自己说的）⇒ 第三种。
        assert_eq!(
            classify_reply_target(Some(99), &[10, 11]),
            ReplyTarget::Earlier
        );
        // **"这一轮没有源消息"不是"回得对"**：没有源可比时，任何回复段都算更早的一条。
        // （主动消息就是这一支：她主动开口，没有"在答的那条"。）
        assert_eq!(classify_reply_target(Some(11), &[]), ReplyTarget::Earlier);
        // 累计分布要把三格都打出来（不然那一行读起来像只有一个数）。
        let text = super::ReplyTargetTally {
            room: 1,
            current: 2,
            earlier: 3,
        }
        .describe();
        assert!(text.contains("当下这条 2"), "{text}");
        assert!(text.contains("更早的一条 3"), "{text}");
        assert!(text.contains("没指名 1"), "{text}");
    }

    /// 该不该用电话：动机白名单 + 通道开着，**两条都要**。
    ///
    /// 这条测试从 `proactive_chat` 搬过来（2026-09-19）：判定用不用电话的那一步从
    /// "宿主组织措辞之前"搬到了投递层，判据一字未变。配错的表现是安静的——一直发消息，
    /// 运行时不报错，只是"她从来不打"。桥那一步（`can_dial`）由 `qq_call` 的替身测试
    /// 覆盖（见 `qq_call::tests::can_dial_agrees_with_a_real_dial`）。
    #[test]
    fn only_whitelisted_motives_can_choose_the_call_medium() {
        use yunxi_core::ProactiveMotive;

        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();

        // 注意两个键分属两节：`outgoing_enabled` 在 `[qq_call]`，`call_motives` 在
        // `[proactive]`。放错节会被**静默忽略**（未知键当前不报错）——第一版就踩了，
        // 于是"清空白名单"那条断言读到的是默认白名单。
        let install = |qq_call_extra: &str, proactive_extra: &str| {
            let source = format!(
                "[qq_call]\nenabled = true\nbridge_token_env = \"KOVI_TEST_UNSET\"\n\
                 bridge_token_file = \"/tmp/kovi-test-token\"\n\
                 pulse_server = \"unix:/tmp/kovi-test-pulse\"\n{qq_call_extra}\n\
                 [proactive]\n{proactive_extra}"
            );
            crate::config::install(
                crate::config::validate_candidate(&source).expect("候选配置应合法"),
            )
            .expect("应安装测试配置");
        };

        // 默认 `call_motives = ["check_in"]` 且通道开着。
        install("", "");
        assert!(
            call_medium_wanted(ProactiveMotive::CheckIn),
            "白名单内的动机可以打电话"
        );
        for other in [
            ProactiveMotive::FollowUp,
            ProactiveMotive::Share,
            ProactiveMotive::React,
            ProactiveMotive::Curiosity,
        ] {
            assert!(
                !call_medium_wanted(other),
                "{other:?} 不在白名单里，不该选电话"
            );
        }

        // 清空白名单 = 从不主动打电话。
        install("", "call_motives = []\n");
        assert!(!call_medium_wanted(ProactiveMotive::CheckIn));

        // 动机在白名单、但通道关掉：仍然不发电话（第二条判据也要生效）。
        install(
            "outgoing_enabled = false\n",
            "call_motives = [\"check_in\"]\n",
        );
        assert!(
            !call_medium_wanted(ProactiveMotive::CheckIn),
            "通道关了就不该选电话"
        );

        crate::config::install(previous).expect("应还原配置");
    }

    /// **改成电话是"重建同一个动作"**，不是"照消息的路由拨号"。
    ///
    /// 重建的意义在于：Core 自己的那两条判据（目标是个人、内容说得出来）仍然跑一遍，
    /// 宿主不必在投递层再抄一份。说不出来的内容因此**重建失败**，调用方退回消息——
    /// 而不是拨过去让对方接起来听不到任何东西。
    #[test]
    fn a_message_is_only_rebuilt_into_a_call_when_the_medium_allows_it() {
        use yunxi_core::{MessageContent, PersonId, ProactiveMotive};

        let spoken = SpeakAction::proactive(
            PersonId::new(),
            MessageContent::text("喂，是我"),
            ProactiveMotive::CheckIn,
            yunxi_core::SpeakMedium::Message,
        )
        .expect("对话合法");
        let call = call_action_for(&spoken).expect("说得出来的内容可以改走电话");
        assert!(crate::yunxi::host_mediums::is_call(&call.medium));
        assert_eq!(call.metadata, spoken.metadata, "重建的是同一个动作");
        assert_eq!(call.motive, spoken.motive);

        let sticker = SpeakAction::proactive(
            PersonId::new(),
            MessageContent::text("")
                .with_form(crate::yunxi::host_mediums::sticker_form("开心"))
                .expect("表情形态合法"),
            ProactiveMotive::CheckIn,
            yunxi_core::SpeakMedium::Message,
        )
        .expect("对话合法");
        assert!(
            call_action_for(&sticker).is_none(),
            "表情包说不出来，不该被改走电话"
        );
    }

    /// 卡住的工具动作必须变成**一次失败结果**，而不是把回合挂死。
    ///
    /// Core 内部没有超时设施（平台中立、不依赖 tokio），端口不返回就等于整个认知循环
    /// 停摆——2026-09-16 12:17 实测过一次：拨号失败那一支之后她 6.5 分钟一句话没说、
    /// 连回合收尾记录都没有，直到进程重启。这条兜底把"卡住"翻译成 Core 看得懂的东西。
    #[tokio::test]
    async fn a_stuck_tool_action_becomes_a_failed_result_instead_of_hanging_the_turn() {
        let stuck = bounded_tool_action(
            std::time::Duration::from_millis(30),
            "call.start",
            std::future::pending::<Result<PortAnswer<ActOutcome>, ActionPortError>>(),
        )
        .await
        .expect("超时也必须给 Core 一个结果");

        match stuck {
            PortAnswer::Outcome(ActOutcome::ToolFailed {
                operation,
                error_category,
                ..
            }) => {
                assert_eq!(operation, "call.start");
                assert_eq!(error_category, "host_action_timeout");
            }
            other => panic!("超时应映射成工具失败，实际 {other:?}"),
        }

        // 正常返回的原样透传（上限不能改变正常路径的行为）。
        let done = bounded_tool_action(std::time::Duration::from_secs(1), "time.now", async {
            Ok(PortAnswer::Outcome(ActOutcome::ToolCompleted {
                operation: "time.now".to_string(),
                output: "ok".to_string(),
            }))
        })
        .await
        .expect("正常返回不该被改写");
        assert!(matches!(
            done,
            PortAnswer::Outcome(ActOutcome::ToolCompleted { .. })
        ));
    }

    /// 只发一张表情、那张取不到时必须有兜底文字；她本来有正文时一个字都不动。
    ///
    /// 线上 2026-09-15 02:16:10 就是因为没有这条兜底，整轮被丢弃、群里彻底沉默。
    #[test]
    fn a_missing_sticker_only_turn_falls_back_to_text() {
        let sticker_only = MessageContent::text("")
            .with_form(crate::yunxi::host_mediums::sticker_form("猫猫歪头"))
            .expect("form");
        let fallback =
            missing_sticker_fallback(&sticker_only, false).expect("只发表情又取不到时必须有兜底");
        assert!(fallback.contains("猫猫歪头"));

        // 表情正常发得出去：不代替她说话。
        assert_eq!(missing_sticker_fallback(&sticker_only, true), None);
        // 有正文：正文照发，兜底不插嘴。
        let with_text = MessageContent::text("我在的呀。")
            .with_form(crate::yunxi::host_mediums::sticker_form("猫猫歪头"))
            .expect("form");
        assert_eq!(missing_sticker_fallback(&with_text, false), None);
        // 压根没要求发表情：走原来的"空内容"判定。
        assert_eq!(
            missing_sticker_fallback(&MessageContent::text(""), false),
            None
        );
    }

    /// 只有"确定没发出去"的失败才允许重试。
    ///
    /// 这条判据守的是两件相反的事：漏判会让已经生成好的回复被整条丢掉（线上
    /// 2026-09-15 18:13、19:27 各一次，都是预提交阶段超时）；误判会重复发消息。
    /// 所以真正调 QQ 那一级（`transport_send`）**必须**落在外面——它超时走的是
    /// `DeliveryIndeterminate`，这里顺带把"假如它变成一个错误"也钉死。
    #[test]
    fn only_pre_transport_stage_timeouts_are_definitely_not_sent() {
        for stage in [SEND_STAGE_RESOLVE, SEND_STAGE_AUTHORIZE, SEND_STAGE_COMMIT] {
            assert!(
                send_failure_is_definitely_not_sent(&send_stage_timeout_error(stage)),
                "{stage} 在真正调 QQ 之前超时，重试是安全的"
            );
        }
        // 真正调 QQ 那一级：请求可能已经到了平台，重发就是重复发消息。
        assert!(!send_failure_is_definitely_not_sent(
            &send_stage_timeout_error("transport_send")
        ));
        // 别的失败各有各的语义（授权不通过、QQ 侧拒绝、没有可发送内容……），
        // 不能因为标着 retryable 就一律重发。
        for category in [
            "group_not_authorized",
            "qq_send_failed:muted",
            "durable_commit_failed",
        ] {
            assert!(
                !send_failure_is_definitely_not_sent(&ActionPortError::new(category, true)),
                "{category} 不该被当成“确定没发出去”"
            );
        }
    }

    /// 重试循环：确定没发出去时再试一次，其余失败原样返回（不重发）。
    #[test]
    fn the_send_pipeline_retries_exactly_once_and_only_before_the_irreversible_boundary() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                use std::sync::atomic::{AtomicUsize, Ordering};

                // 第一次预提交超时、第二次成功：这正是线上丢回复的形态。
                let calls = AtomicUsize::new(0);
                let outcome: Result<&str, ActionPortError> = retry_definitely_not_sent(|| {
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if call == 0 {
                            Err(send_stage_timeout_error(SEND_STAGE_COMMIT))
                        } else {
                            Ok("sent")
                        }
                    }
                })
                .await;
                assert_eq!(outcome.expect("第二次应当成功"), "sent");
                assert_eq!(calls.load(Ordering::SeqCst), 2);

                // 一直超时：只重试 SEND_PIPELINE_RETRIES 次就放弃，不能无限重发。
                let calls = AtomicUsize::new(0);
                let outcome: Result<&str, ActionPortError> = retry_definitely_not_sent(|| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Err(send_stage_timeout_error(SEND_STAGE_COMMIT)) }
                })
                .await;
                assert!(outcome.is_err());
                assert_eq!(calls.load(Ordering::SeqCst), SEND_PIPELINE_RETRIES + 1);

                // 跨过不可逆边界之后（transport），或别的语义失败：一次都不重试。
                for category in ["transport_send", "group_not_authorized"] {
                    let calls = AtomicUsize::new(0);
                    let outcome: Result<&str, ActionPortError> = retry_definitely_not_sent(|| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if category == "transport_send" {
                                Err(send_stage_timeout_error("transport_send"))
                            } else {
                                Err(ActionPortError::new("group_not_authorized", true))
                            }
                        }
                    })
                    .await;
                    assert!(outcome.is_err(), "{category} 应当原样返回失败");
                    assert_eq!(calls.load(Ordering::SeqCst), 1, "{category} 不该被重试");
                }
            });
    }

    /// 阶段预算的行为：正常完成原样返回；超时返回 None，并且**不**把结果当成
    /// 成功——调用方据此决定"未跨边界可重试"还是"结果未知"。
    #[test]
    fn send_stage_budget_returns_none_only_on_timeout() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let conversation_id = yunxi_core::ConversationId::new();
                let fast = with_send_stage_budget(
                    "test_fast",
                    std::time::Duration::from_secs(1),
                    conversation_id,
                    async { 7_u8 },
                )
                .await;
                assert_eq!(fast, Some(7));

                let slow = with_send_stage_budget(
                    "test_slow",
                    std::time::Duration::from_millis(20),
                    conversation_id,
                    async {
                        kovi::tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        7_u8
                    },
                )
                .await;
                assert_eq!(slow, None);
            });
    }

    use super::{
        QqDestination, delivery_authorization_allows, delivery_route_is_unchanged,
        durable_commit_error, outbound_message, parse_qq_destination, recorded_delivery_outcome,
        speech_message_for, voice_message_for, with_send_stage_budget,
    };
    use crate::yunxi::delivery_ledger::{DeliveryCommitError, DeliveryStatus};
    use kovi::Message;
    use kovi::bot::message::Segment;
    use kovi::serde_json::json;
    use yunxi_core::{
        ConversationId, ConversationKind, ExpressionOutcome, MessageContent, PortAnswer,
    };

    /// 一份可用的 `[qq_voice]`：暂存目录指向本测试独占的临时目录。
    fn voice_config(
        staging_dir: &str,
        tts_url: &str,
        enabled: bool,
    ) -> crate::config::QqVoiceConfig {
        serde_json::from_value(serde_json::json!({
            "enabled": enabled,
            "tts_url": tts_url,
            "tts_timeout_secs": 5,
            "sample_rate": 16_000,
            "max_chars": 80,
            "staging_dir": staging_dir,
            "napcat_staging_dir": "/app/qq-call/voice",
            "keep_files": 8,
        }))
        .expect("qq_voice test config")
    }

    fn staging_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("kovi-voice-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 只回一句固定 PCM 的假 TTS：验证的是"合成结果怎么变成 QQ 消息"，
    /// 不是模型推理本身。
    async fn spawn_stub_tts(pcm: Vec<u8>) -> String {
        let listener = kovi::tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub tts");
        let addr = listener.local_addr().expect("stub tts address");
        kovi::tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                use kovi::tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buffer = [0_u8; 4096];
                let _ = socket.read(&mut buffer).await;
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/L16\r\nX-Sample-Rate: 16000\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    pcm.len()
                )
                .into_bytes();
                response.extend_from_slice(&pcm);
                let _ = socket.write_all(&response).await;
                let _ = socket.flush().await;
            }
        });
        format!("http://127.0.0.1:{}/v1/tts", addr.port())
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        kovi::tokio::runtime::Runtime::new()
            .expect("tokio runtime")
            .block_on(future)
    }

    /// 假 TTS 与调用方必须在同一个 runtime 里：runtime 一丢，后台 accept 任务
    /// 也会跟着消失。
    /// 假的歌声合成服务：只回一段固定字节，验证的是"唱歌结果怎么变成 QQ 消息"。
    async fn spawn_stub_sing(payload: Vec<u8>, status: u16) -> String {
        use kovi::tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = kovi::tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub sing");
        let port = listener.local_addr().expect("stub sing address").port();
        kovi::tokio::spawn(async move {
            // 同一轮里会被问两次：先取模板清单，再发合成请求。
            for _ in 0..4 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = [0_u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let (content_type, body) = if request.contains("/v1/templates") {
                    (
                        "application/json",
                        r#"{"templates":[{"id":"xiaoxingxing","name":"小星星","mood":"童谣","syllables":14}]}"#
                            .as_bytes()
                            .to_vec(),
                    )
                } else {
                    ("audio/wav", payload.clone())
                };
                let code = if status == 200 { 200 } else { status };
                let head = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.flush().await;
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 歌声服务与语音服务跑在同一个 runtime 里，两个 URL 一起交给被测代码。
    fn block_on_with_stubs<F, Fut>(
        sing_payload: Vec<u8>,
        sing_status: u16,
        pcm: Vec<u8>,
        body: F,
    ) -> Fut::Output
    where
        F: FnOnce(String, String) -> Fut,
        Fut: std::future::Future,
    {
        kovi::tokio::runtime::Runtime::new()
            .expect("tokio runtime")
            .block_on(async move {
                let sing = spawn_stub_sing(sing_payload, sing_status).await;
                let tts = spawn_stub_tts(pcm).await;
                body(sing, tts).await
            })
    }

    fn block_on_with_stub_tts<F, Fut>(pcm: Vec<u8>, body: F) -> Fut::Output
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future,
    {
        kovi::tokio::runtime::Runtime::new()
            .expect("tokio runtime")
            .block_on(async move { body(spawn_stub_tts(pcm).await).await })
    }

    #[test]
    fn voice_delivery_replaces_text_and_the_reply_segment() {
        let voice = Message::from(vec![Segment::new(
            "record",
            json!({"file": "file:///app/qq-call/voice/voice-1.wav"}),
        )]);
        // 合成成功：整条消息只有 record 段，引用被丢掉（语音承载不了引用）。
        let spoken = outbound_message("我在的呀。", Some(42), Some(voice.clone()), None);
        assert_eq!(spoken, voice);
        assert_eq!(spoken.to_human_string().matches("[record]").count(), 1);

        // 没有语音可用：文字与引用都保持原样。
        let quoted = outbound_message("我在的呀。", Some(42), None, None);
        assert!(quoted.to_human_string().contains("[reply]"));
        assert!(quoted.to_human_string().contains("我在的呀。"));
        let plain = outbound_message("我在的呀。", None, None, None);
        assert_eq!(plain.to_human_string(), "我在的呀。");
    }

    /// 表情包是**贴**在消息里的：文字照发，图跟在文字后面；只发一张表情时
    /// 引用仍然挂在前面。它与语音互斥（record 段装不下图）。
    #[test]
    fn sticker_rides_along_with_the_text_in_one_message() {
        let sticker = Segment::new("image", json!({"file": "base64://AAAA"}));

        let with_text = outbound_message("在的呀。", None, None, Some(sticker.clone()));
        assert_eq!(with_text.to_human_string(), "在的呀。[image]");
        assert_eq!(
            with_text
                .get_from_index(0)
                .map(|segment| segment.type_.as_str()),
            Some("text")
        );

        let sticker_only = outbound_message("", Some(42), None, Some(sticker.clone()));
        assert_eq!(sticker_only.to_human_string(), "[reply][image]");

        // 语音那一轮不带表情：record 段无法承载图片。
        let voice = Message::from(vec![Segment::new(
            "record",
            json!({"file": "file:///app/qq-call/voice/voice-1.wav"}),
        )]);
        let spoken = outbound_message("在的呀。", None, Some(voice.clone()), None);
        assert_eq!(spoken, voice);
    }

    #[test]
    fn voice_is_only_attempted_for_content_that_asked_for_it() {
        let dir = staging_dir("hint");
        let config = voice_config(
            &dir.display().to_string(),
            "http://127.0.0.1:1/v1/tts",
            true,
        );
        // 没标记语音的回复连合成请求都不会发（地址是死端口，发了就会超时）。
        let typed = MessageContent::text("普通文字。");
        assert!(block_on(voice_message_for(&typed, &config)).is_none());
    }

    /// 唱歌配置：模板服务指向假服务，暂存目录用测试独占目录。
    fn sing_config_for(base_url: &str) -> crate::config::QqSingConfig {
        serde_json::from_value(serde_json::json!({
            "enabled": true,
            "base_url": base_url,
            "timeout_secs": 5,
            "default_template": "zichang-qingkuai",
        }))
        .expect("qq_sing test config")
    }

    #[test]
    fn singing_goes_through_the_sing_channel() {
        let dir = staging_dir("sing");
        let staged = dir.display().to_string();
        let wav = b"RIFF....WAVEfmt ".to_vec();

        let message =
            block_on_with_stubs(wav.clone(), 200, vec![9_u8; 640], |sing_url, tts_url| {
                let staged = staged.clone();
                async move {
                    let voice = voice_config(&staged, &tts_url, true);
                    let sing = sing_config_for(&sing_url);
                    speech_message_for(
                        &MessageContent::text("一闪一闪亮晶晶")
                            .with_form(crate::yunxi::host_mediums::sing_form("xiaoxingxing"))
                            .expect("form"),
                        &voice,
                        &sing,
                    )
                    .await
                    .expect("stub sing service should produce a voice message")
                }
            });
        let segments = message.iter().collect::<Vec<_>>();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].type_, "record");
        let file = segments[0].data["file"].as_str().expect("record file");
        assert!(
            file.starts_with("file:///app/qq-call/voice/sing-") && file.ends_with(".wav"),
            "唱歌的音频也该走同一条 NapCat 路径: {file}"
        );
        let written = std::fs::read_dir(&dir)
            .expect("staging dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(
            written.iter().any(|name| name.starts_with("sing-")),
            "expect a sing-*.wav in {written:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_sing_service_falls_back_to_speech() {
        let dir = staging_dir("sing-fallback");
        let staged = dir.display().to_string();
        let pcm = vec![7_u8; 3_200];

        let message =
            block_on_with_stubs(b"sing exploded".to_vec(), 500, pcm, |sing_url, tts_url| {
                let staged = staged.clone();
                async move {
                    let voice = voice_config(&staged, &tts_url, true);
                    let sing = sing_config_for(&sing_url);
                    speech_message_for(
                        &MessageContent::text("一闪一闪亮晶晶")
                            .with_form(crate::yunxi::host_mediums::sing_form("xiaoxingxing"))
                            .expect("form"),
                        &voice,
                        &sing,
                    )
                    .await
                    .expect("唱不出来时要退成念歌词，而不是丢消息")
                }
            });
        let segments = message.iter().collect::<Vec<_>>();
        assert_eq!(segments[0].type_, "record");
        let file = segments[0].data["file"].as_str().expect("record file");
        assert!(
            file.contains("voice-"),
            "失败时应当退回语音合成的文件: {file}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_or_failing_tts_falls_back_to_text() {
        let dir = staging_dir("fallback");
        let staged = dir.display().to_string();
        let spoken = MessageContent::text("我在的呀。")
            .with_form(crate::yunxi::host_mediums::voice_form())
            .expect("form");

        // 配置关闭：不发请求，调用方按文字发送。
        let disabled = voice_config(&staged, "http://127.0.0.1:1/v1/tts", false);
        assert!(block_on(voice_message_for(&spoken, &disabled)).is_none());

        // 语音服务不可达：同样回退，而且不留下半成品消息。
        let unreachable = voice_config(&staged, "http://127.0.0.1:1/v1/tts", true);
        assert!(block_on(voice_message_for(&spoken, &unreachable)).is_none());
    }

    #[test]
    fn synthesized_voice_becomes_a_record_segment_on_the_napcat_path() {
        let dir = staging_dir("synth");
        let staged = dir.display().to_string();
        let pcm = vec![7_u8; 3_200];

        let message = block_on_with_stub_tts(pcm.clone(), |url| {
            let staged = staged.clone();
            async move {
                let config = voice_config(&staged, &url, true);
                voice_message_for(
                    &MessageContent::text("我在的呀。")
                        .with_form(crate::yunxi::host_mediums::voice_form())
                        .expect("form"),
                    &config,
                )
                .await
                .expect("stub TTS should produce a voice message")
            }
        });
        let human = message.to_human_string();
        assert!(human.contains("[record]"), "unexpected message: {human}");
        let segments = message.iter().collect::<Vec<_>>();
        assert_eq!(segments.len(), 1, "语音消息不该带引用或文字段");
        assert_eq!(segments[0].type_, "record");
        let file = segments[0].data["file"]
            .as_str()
            .expect("record segment carries a file");
        // NapCat 侧路径来自 napcat_staging_dir，而不是机器人本机路径。
        assert!(
            file.starts_with("file:///app/qq-call/voice/voice-") && file.ends_with(".wav"),
            "unexpected record file: {file}"
        );
        assert!(
            !file.contains(&staged),
            "napcat path must not leak the host path"
        );

        // 音频真的落盘了，而且是可读的 WAV（RIFF 头 + 我们给的 PCM）。
        let written = std::fs::read_dir(&dir)
            .expect("staging dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        assert_eq!(written.len(), 1, "one turn writes one voice file");
        let bytes = std::fs::read(&written[0]).expect("staged wav");
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert!(bytes.ends_with(&pcm), "pcm payload should be preserved");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_group_and_direct_routes_are_strictly_parsed() {
        assert_eq!(
            parse_qq_destination("group:123", ConversationKind::Group, None),
            Some(QqDestination::Group(123))
        );
        assert_eq!(
            parse_qq_destination("direct:456:123", ConversationKind::Direct, Some(456)),
            Some(QqDestination::Private(123))
        );
        assert_eq!(
            parse_qq_destination("direct:456:123", ConversationKind::Direct, Some(789)),
            None
        );
    }

    #[test]
    fn malformed_or_cross_kind_routes_fail_closed() {
        for (external_id, kind, self_id) in [
            ("group:0", ConversationKind::Group, None),
            ("group:123:456", ConversationKind::Group, None),
            ("direct:456", ConversationKind::Direct, Some(456)),
            ("direct:456:0", ConversationKind::Direct, Some(456)),
            ("direct:456:123:789", ConversationKind::Direct, Some(456)),
            ("group:123", ConversationKind::Direct, Some(456)),
            ("direct:456:123", ConversationKind::Group, None),
        ] {
            assert_eq!(
                parse_qq_destination(external_id, kind, self_id),
                None,
                "route should be rejected: {external_id}"
            );
        }
    }

    #[test]
    fn precommit_route_revalidation_rejects_deletion_or_retargeting() {
        let conversation_id = ConversationId::new();
        let expected = QqDestination::Group(123);
        assert!(delivery_route_is_unchanged(
            conversation_id,
            expected,
            Some((conversation_id, expected))
        ));
        assert!(!delivery_route_is_unchanged(
            conversation_id,
            expected,
            None,
        ));
        assert!(!delivery_route_is_unchanged(
            conversation_id,
            expected,
            Some((conversation_id, QqDestination::Group(456)))
        ));
        assert!(!delivery_route_is_unchanged(
            conversation_id,
            expected,
            Some((ConversationId::new(), expected))
        ));
    }

    #[test]
    fn precommit_authorization_rejects_a_revoked_group() {
        let group = QqDestination::Group(123);
        assert!(delivery_authorization_allows(group, Some(true)));
        assert!(!delivery_authorization_allows(group, Some(false)));
        assert!(!delivery_authorization_allows(group, None));
        assert!(delivery_authorization_allows(
            QqDestination::Private(456),
            None
        ));
    }

    #[test]
    fn missing_durable_owner_is_terminal_but_ledger_outage_is_retryable() {
        let missing = durable_commit_error(DeliveryCommitError::OwnerMissing {
            owner_kind: "person",
        });
        assert!(!missing.retryable);
        assert!(
            missing
                .category
                .starts_with("durable_delivery_owner_missing:")
        );

        let unavailable = durable_commit_error(DeliveryCommitError::Ledger(anyhow::anyhow!(
            "database unavailable"
        )));
        assert!(unavailable.retryable);
        assert!(
            unavailable
                .category
                .starts_with("durable_delivery_ledger_unavailable:")
        );
    }

    #[test]
    fn durable_replay_barriers_are_terminal_without_claiming_delivery() {
        let conversation_id = ConversationId::new();
        for status in [
            DeliveryStatus::Prepared,
            DeliveryStatus::Committed,
            DeliveryStatus::Unknown,
        ] {
            assert!(matches!(
                recorded_delivery_outcome(status, None, conversation_id),
                Ok(PortAnswer::Outcome(ExpressionOutcome::DeliveryIndeterminate {
                    conversation_id: Some(actual),
                    ..
                })) if actual == conversation_id
            ));
        }
        assert!(matches!(
            recorded_delivery_outcome(DeliveryStatus::Sent, Some(42), conversation_id),
            Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                external_reference: Some(reference),
                conversation_id: Some(actual),
                ..
            })) if reference == "qq-message:42" && actual == conversation_id
        ));
        assert!(recorded_delivery_outcome(DeliveryStatus::Failed, None, conversation_id).is_err());
    }

    /// **哪几类说话动作吃"读 + 打字"的停顿**（回复配速的边界，2026-09-26）。
    ///
    /// 这一格是配速的**准入判据**：判错了不会报错，只会让不该等的等（主动开口再叠
    /// 一层自己的 grace）、或让该等的漏掉（回复又变回秒回）。四类各自的理由写在
    /// `pace_this_reply` 上，这里逐条钉住。
    #[test]
    fn only_a_plain_reply_pays_the_typing_pause() {
        use yunxi_core::{MessageContent, ProactiveMotive, SpeakMedium};

        let conversation_id = ConversationId::new();
        let reply = |content: MessageContent| {
            SpeakAction::reply(conversation_id, content).expect("回复动作应可构造")
        };

        assert!(
            pace_this_reply(&reply(MessageContent::text("在的"))),
            "普通回复要配速：这正是「她一下就回复了」要修的那一类"
        );
        assert!(
            !pace_this_reply(
                &SpeakAction::proactive(
                    yunxi_core::PersonId::new(),
                    MessageContent::text("在吗"),
                    ProactiveMotive::CheckIn,
                    SpeakMedium::Message,
                )
                .expect("主动动作应可构造")
            ),
            "主动开口有自己的 prepared_grace_ms，不该再叠一层"
        );
        assert!(
            !pace_this_reply(&reply(
                MessageContent::text("嗯嗯")
                    .with_form(crate::yunxi::host_mediums::voice_form())
                    .expect("语音形态应可构造")
            )),
            "语音是「说出来」，不是打字"
        );
        assert!(
            !pace_this_reply(&reply(
                MessageContent::text("")
                    .with_form(crate::yunxi::host_mediums::sticker_form("笑"))
                    .expect("表情形态应可构造")
            )),
            "只发一张表情的回合没有字可打"
        );
    }

    /// 预提交卡住时，阶段超时必须先于外层 30 秒动作超时报出来。
    ///
    /// 外层赢了的话，仲裁器只剩 `DeliveryIndeterminate`
    /// （`action execution timed out after 30000ms`），看不出卡在
    /// `begin_outgoing_commit`。2026-10-21 群 784469488 就是这个形状：
    /// 回复已经生成，却没有 `[send]`。
    #[test]
    fn hung_commit_wait_surfaces_as_stage_timeout_before_the_outer_dispatch_budget() {
        let retries = (SEND_PIPELINE_RETRIES as u32).saturating_add(1);
        assert!(
            SEND_STAGE_COMMIT_BUDGET.saturating_mul(retries) < yunxi_core::ACTION_DISPATCH_TIMEOUT,
            "预提交预算连同一次重试必须落在外层动作超时之前"
        );
        assert!(
            SEND_STAGE_COMMIT_BUDGET > std::time::Duration::from_secs(3),
            "3 秒会把还在跑的前一条回合当成失败（2026-09-15）"
        );
        for budget in [
            SEND_STAGE_RESOLVE_BUDGET,
            SEND_STAGE_AUTHORIZE_BUDGET,
            SEND_STAGE_COMMIT_BUDGET,
            SEND_STAGE_TRANSPORT_BUDGET,
        ] {
            assert!(
                budget < yunxi_core::ACTION_DISPATCH_TIMEOUT,
                "每一级单独看也必须短于外层动作超时"
            );
        }

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let started = std::time::Instant::now();
                let stage = with_send_stage_budget(
                    SEND_STAGE_COMMIT,
                    std::time::Duration::from_millis(40),
                    yunxi_core::ConversationId::new(),
                    std::future::pending::<()>(),
                )
                .await;
                assert!(stage.is_none(), "阶段预算更短时必须由阶段超时胜出");
                assert!(started.elapsed() < std::time::Duration::from_millis(200));
                let error = send_stage_timeout_error(SEND_STAGE_COMMIT);
                assert_eq!(error.category, "send_stage_timeout:begin_outgoing_commit");
                assert!(
                    send_failure_is_definitely_not_sent(&error),
                    "提交阶段超时发生在真正调 QQ 之前，必须可重试"
                );

                // 阶段预算比外层长：外层先取消，阶段名丢失。这是 60 秒预算对 30 秒
                // 外层超时的缩小版。
                let started = std::time::Instant::now();
                let outer = kovi::tokio::time::timeout(
                    std::time::Duration::from_millis(40),
                    with_send_stage_budget(
                        SEND_STAGE_COMMIT,
                        std::time::Duration::from_millis(200),
                        yunxi_core::ConversationId::new(),
                        std::future::pending::<()>(),
                    ),
                )
                .await;
                assert!(outer.is_err(), "阶段预算更长时，外层超时会先把结果变成未知");
                assert!(started.elapsed() < std::time::Duration::from_millis(200));

                let scope = crate::model::ReplyScope::Group(9_841_728);
                let ticket = crate::model::interrupt(scope).await;
                assert!(crate::model::mark_active(ticket).await);
                let outgoing = crate::model::prepare_outgoing(
                    ticket,
                    crate::model::outgoing_fingerprint("提交被准入卡住"),
                    crate::model::OutgoingSource::Reply,
                )
                .await
                .expect("活跃回合应能准备出站");
                let follow = crate::model::ConversationCoordinator::begin_incoming(scope).await;
                assert!(
                    follow.active_reply_preserved,
                    "后续准入必须挂上 active_incoming，提交才会停住"
                );
                let started = std::time::Instant::now();
                let hung = with_send_stage_budget(
                    SEND_STAGE_COMMIT,
                    std::time::Duration::from_millis(50),
                    yunxi_core::ConversationId::new(),
                    crate::model::begin_outgoing_commit(outgoing),
                )
                .await;
                assert!(
                    hung.is_none(),
                    "卡在 active_incoming 上时必须报阶段超时，而不是一直等到外层"
                );
                assert!(started.elapsed() < std::time::Duration::from_secs(1));
                assert!(started.elapsed() < yunxi_core::ACTION_DISPATCH_TIMEOUT);
                assert!(crate::model::ConversationCoordinator::abandon_incoming(follow).await);
                crate::model::mark_outgoing_failed(outgoing).await;
                crate::model::finish(ticket).await;
            });
    }
}
