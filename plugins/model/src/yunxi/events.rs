//! Best-effort projection of legacy Kovi activity into Yunxi Core events.

use crate::model::MessageDestination;
use crate::model::semantic::MessageUnderstanding;
use chrono::Utc;
use kovi::tokio::sync::watch;
use kovi::tokio::time::timeout;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use yunxi_core::{
    Admission, ConversationId, EventPriority, EventScope, GoalCompletedEvent, GoalState,
    GoalUpdatedEvent, IdentityStore, InteractionCues, InteractionCuesObservedEvent,
    InterpretedMessage, MessageId, MessageInterpretedEvent, WorldEvent, WorldEventKind,
};

use super::host_perception::CallOutcome;

const RELIABLE_EVENT_TIMEOUT: Duration = Duration::from_millis(250);
const NORMAL_EVENT_TIMEOUT: Duration = Duration::from_millis(250);
const AGENT_GOAL_TIMEOUT: Duration = Duration::from_secs(1);
const AGENT_TASK_SOURCE_KIND: &str = "kovi_agent_task";
/// 规划器等待已在飞的那次 `semantic_understanding` 的上限。
///
/// 分类本身仍走 `understanding.core_owned_timeout_secs`（默认 15s），那是后台预算。
/// 回复路径不能等那么久：超时一律中性（不升格为工具轮），**不**回退词表。普通回复
/// 回合带不带整套工具不看这份结果（`tools.reply_offer_enabled`）。
pub(crate) const TOOL_GATING_WAIT: Duration = Duration::from_secs(4);
const MAX_PENDING_UNDERSTANDING: usize = 256;

static PENDING_UNDERSTANDING: LazyLock<
    Mutex<HashMap<MessageId, watch::Receiver<Option<MessageUnderstanding>>>>,
> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn pending_understanding_map()
-> std::sync::MutexGuard<'static, HashMap<MessageId, watch::Receiver<Option<MessageUnderstanding>>>>
{
    PENDING_UNDERSTANDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn register_pending_understanding(
    message_id: MessageId,
    rx: watch::Receiver<Option<MessageUnderstanding>>,
) {
    let mut pending = pending_understanding_map();
    if pending.len() >= MAX_PENDING_UNDERSTANDING {
        pending.retain(|_, receiver| receiver.borrow().is_none());
        if pending.len() >= MAX_PENDING_UNDERSTANDING {
            return;
        }
    }
    pending.insert(message_id, rx);
}

/// 等 Core 入站已经发起的那一次会话理解。没有登记、超时或尚未完成 → 中性默认。
pub(crate) async fn await_core_owned_understanding(message_id: MessageId) -> MessageUnderstanding {
    let rx = pending_understanding_map().remove(&message_id);
    let Some(mut rx) = rx else {
        return MessageUnderstanding::default();
    };
    match timeout(TOOL_GATING_WAIT, rx.wait_for(|value| value.is_some())).await {
        Ok(Ok(guard)) => (*guard).clone().unwrap_or_default(),
        Ok(Err(_)) => MessageUnderstanding::default(),
        Err(_) => MessageUnderstanding::default(),
    }
}

/// 私聊入站时记下的本机 QQ 号：宿主回复要落到 `direct:{self_id}:{peer}` 这个会话。
static HOST_SELF_ID: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

pub(crate) fn note_host_self_id(self_id: i64) {
    if self_id > 0 {
        HOST_SELF_ID.store(self_id, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 宿主私聊路径发出的回复记进 Core 私聊会话（见 `bridge::record_host_private_reply`）。
/// 任何一条路径发出去的话，Core 都必须知道"她已经说过"。
pub(crate) async fn record_host_private_reply(user_id: i64, text: String) {
    let self_id = HOST_SELF_ID.load(std::sync::atomic::Ordering::Relaxed);
    if self_id <= 0 {
        kovi::log::warn!("Yunxi host private reply record skipped: bot self_id not observed yet");
        return;
    }
    let Some(bridge) = super::CORE_BRIDGE.get() else {
        return;
    };
    match timeout(
        projection_timeout(EventPriority::Normal),
        bridge.record_host_private_reply(self_id, user_id, text),
    )
    .await
    {
        Ok(Ok(Admission::Accepted)) => {}
        Ok(Ok(Admission::DroppedAtCapacity)) => {
            kovi::log::warn!("Yunxi host private reply record dropped at runtime capacity");
        }
        Ok(Err(error)) => kovi::log::warn!("Yunxi host private reply record failed: {error}"),
        Err(_) => kovi::log::warn!("Yunxi host private reply record timed out"),
    }
}

/// Project an event associated with an existing QQ destination. Identity and
/// admission failures are observations only: legacy execution remains the
/// source of truth throughout this migration phase.
pub(crate) async fn project_destination(
    destination: MessageDestination,
    priority: EventPriority,
    kind: WorldEventKind,
) {
    let wait = projection_timeout(priority);
    let Some(bridge) = super::CORE_BRIDGE.get() else {
        kovi::log::warn!("Yunxi event projection failed: Core bridge is not installed");
        return;
    };
    match timeout(
        wait,
        bridge.project_destination(destination, priority, kind),
    )
    .await
    {
        Ok(Ok(Admission::Accepted)) => {}
        Ok(Ok(Admission::DroppedAtCapacity)) => {
            kovi::log::warn!("Yunxi event projection dropped at runtime capacity");
        }
        Ok(Err(error)) => kovi::log::warn!("Yunxi event projection failed: {error}"),
        Err(_) => kovi::log::warn!("Yunxi event projection timed out"),
    }
}

/// 通报一通电话的结束。
///
/// 通话模块在会话收尾、外呼没人接、名单外婉拒之后调用。**发不出去不影响通话收尾**：
/// 这里只记日志，绝不把错误抛回给通话路径——电话已经结束了，认知层漏记一次不该
/// 变成一个可见的故障。
///
/// 身份解析不到（用户从没和芸汐聊过，库里没这个人）时同样只记日志：事件的作用域
/// 需要 `PersonId`，编不出来就不发，而不是拿个假 id 塞进去。
pub(crate) async fn record_call_ended(
    peer_uin: i64,
    initiated_by_self: bool,
    outcome: CallOutcome,
    duration_secs: u64,
) {
    let Some(identities) = super::IDENTITY_STORE.get() else {
        kovi::log::warn!("Yunxi call-ended event skipped: identity store is not installed");
        return;
    };
    let Some(bridge) = super::CORE_BRIDGE.get() else {
        kovi::log::warn!("Yunxi call-ended event skipped: Core bridge is not installed");
        return;
    };
    let external = match super::qq::person(peer_uin) {
        Ok(external) => external,
        Err(error) => {
            kovi::log::warn!("Yunxi call-ended event skipped: invalid peer {peer_uin}: {error}");
            return;
        }
    };
    let person_id = match identities.resolve_external_identity(&external).await {
        Ok(person_id) => person_id,
        Err(error) => {
            kovi::log::warn!("Yunxi call-ended event skipped: peer identity unresolved: {error}");
            return;
        }
    };
    kovi::log::info!(
        "Yunxi call ended: peer={peer_uin} person={person_id} self_initiated={initiated_by_self} outcome={} duration_secs={duration_secs}",
        outcome.as_str(),
    );
    let event = super::host_perception::call_ended_event(
        person_id,
        initiated_by_self,
        outcome,
        duration_secs,
    );
    match timeout(
        projection_timeout(EventPriority::Normal),
        bridge.submit_event(event),
    )
    .await
    {
        Ok(Ok(Admission::Accepted)) => {}
        Ok(Ok(Admission::DroppedAtCapacity)) => {
            kovi::log::warn!("Yunxi call-ended event dropped at runtime capacity");
        }
        Ok(Err(error)) => kovi::log::warn!("Yunxi call-ended event rejected: {error}"),
        Err(_) => kovi::log::warn!("Yunxi call-ended event admission timed out"),
    }
}

/// 戳一戳的发起人或所在群是不是正处在数据删除屏障里。
///
/// 桥还没装上时当没挡住：通知处理不能因为认知层没就绪就 panic，后续提交自己会记日志。
#[must_use]
pub(crate) fn qq_poke_is_blocked(actor_id: i64, group_id: Option<i64>) -> bool {
    let Some(bridge) = super::CORE_BRIDGE.get() else {
        return false;
    };
    bridge.is_user_blocked(actor_id)
        || group_id.is_some_and(|group_id| bridge.is_group_blocked(group_id))
}

/// Project semantic evidence already produced by a legacy handler. The
/// conversion into [`InteractionCues`] happens at the semantic boundary; this
/// function only resolves the canonical Person and admits a bounded event.
/// Core 接管的一条消息：补跑一次会话理解，把结果喂给情绪、关系与画像。
///
/// 为什么需要它：`understand()` 一直只挂在 Host 的两个入站处理器上，而普通私聊
/// 文本与"指向她的群消息"都归 Core——那些回合于是既没有情绪、也没有兴趣/性格/
/// 关系等级的更新。理解层是这条链路唯一的生产者，缺了它，`project_interaction_cues`
/// 与画像学习对 Core 流量就是死代码。
///
/// 三条边界：
/// - **同一份结果，两个出口**：情绪/画像仍走 `project_interaction_cues` 与
///   `learn_user_profile_from_message`；规划器可以等同一份 JSON 来把本轮升格为
///   工具轮。回不回、回什么的正文仍不由这份快照决定；关掉它也不会收走普通回复
///   回合的工具（那由 `tools.reply_offer_enabled` 管）。
/// - **后台分类 + 规划器短等**：分类按配置预算跑；规划器最多等
///   [`TOOL_GATING_WAIT`]，超时落中性（不升格为工具轮），不回退词表。
/// - **只对 Core 接管的回合跑**：Host 那两条路已经跑过一次，重复调用会让
///   `interaction_count` 涨两次。
#[allow(clippy::too_many_arguments)]
pub(crate) fn observe_core_owned_message(
    user_id: i64,
    message_id: Option<MessageId>,
    conversation_id: Option<ConversationId>,
    text: String,
    context: &'static str,
    nickname: String,
    is_private: bool,
    visible_reply_allowed: bool,
) {
    if !should_observe_core_owned(
        visible_reply_allowed,
        &text,
        crate::config::get().understanding().core_owned_enabled(),
    ) {
        return;
    }
    // 预算来自配置（默认 15 秒）：模型延迟在不同部署上差一个数量级，写死会让
    // "延迟大的那台"稳定丢掉一部分读数。
    let budget = std::time::Duration::from_secs(
        crate::config::get()
            .understanding()
            .core_owned_timeout_secs()
            .max(1),
    );
    let (tx, rx) = watch::channel(None);
    if let Some(id) = message_id {
        register_pending_understanding(id, rx);
    }
    kovi::tokio::spawn(async move {
        let request = crate::model::UnderstandingRequest::text(&text, context);
        let (timed_out, understanding) = match timeout(budget, crate::model::understand(request))
            .await
        {
            Ok(understanding) => (false, understanding),
            Err(_) => {
                kovi::log::warn!(
                    "Yunxi core-owned understanding timed out (user: {user_id}, context: {context})"
                );
                crate::model::turn_failure::note_model_failure(
                    None,
                    crate::model::turn_failure::ModelFailureStage::Decision,
                );
                (true, MessageUnderstanding::unavailable())
            }
        };
        // 规划器可能在等这一格：分类失败也要解开等待，让闸门落中性，而不是挂到超时。
        let _ = tx.send(Some(understanding.clone()));
        // 超时与"跑了但失败"（429 / 报错 / 输出无法解析）同等对待：这次理解当作没发生，
        // 情绪、关系、画像（含 interaction_count）与将来安排一律不写。
        if !understanding_may_mutate_state(timed_out, &understanding) {
            return;
        }
        project_interaction_cues(user_id, understanding.interaction_cues());
        // 同一次理解的第二个出口：**这句话在做什么**。它与 cues 走同一条晚到通道，
        // 但只在真的认出什么时才发（见 `project_interpretation`）。
        project_interpretation(
            user_id,
            message_id,
            conversation_id,
            understanding.interpretation(),
        );
        crate::model::learn_user_profile_from_message(
            user_id,
            &text,
            &nickname,
            is_private,
            &understanding,
        )
        .await;
        if is_private
            && understanding.future_event
            && let Some(conversation_id) = conversation_id
            && let Some(person_id) = super::person_id_for_qq(user_id).await
        {
            let label = understanding.future_event_label.as_str();
            super::world_model::note_future_event(
                conversation_id,
                person_id,
                (!label.is_empty()).then_some(label),
            );
        }
    });
}

/// 要不要为这条消息补跑一次会话理解。
///
/// 三个条件缺一不可：开关开着、正文不是空的、这一条是 **Core 的可见回合**
/// （`visible_reply_allowed`）。
///
/// 最后一条是"恰好一次"的关键：观察型消息（未点名的群聊背景流量）由 Host 处理，
/// 而那两条入站处理器自己会跑一次同样的理解——在这里再跑一次，同一个人的
/// `interaction_count` 就会涨两次、关系等级跟着多涨一级。
/// 这次理解的结果能不能拿来推进会话状态（见 `turn_failure` 的零副作用约定）。
pub(crate) fn understanding_may_mutate_state(
    timed_out: bool,
    understanding: &MessageUnderstanding,
) -> bool {
    !timed_out && !understanding.model_unavailable
}

pub(crate) fn should_observe_core_owned(
    visible_reply_allowed: bool,
    text: &str,
    enabled: bool,
) -> bool {
    visible_reply_allowed && enabled && !text.trim().is_empty()
}

pub(crate) fn project_interaction_cues(user_id: i64, cues: InteractionCues) {
    if !has_interaction_evidence(cues) {
        return;
    }
    // 维度可以比心情基线走得快。注入闸用的是这份把握，不从正文里猜。
    crate::mood_system::note_affect_evidence(
        cues.sentiment_valence,
        cues.sentiment_arousal,
        cues.sentiment_confidence,
    );
    kovi::tokio::spawn(async move {
        match timeout(
            NORMAL_EVENT_TIMEOUT,
            project_interaction_cues_inner(user_id, cues),
        )
        .await
        {
            Ok(Ok(Admission::Accepted)) => {}
            Ok(Ok(Admission::DroppedAtCapacity)) => {
                kovi::log::warn!("Yunxi interaction-cue projection dropped at runtime capacity");
            }
            Ok(Err(error)) => {
                kovi::log::warn!("Yunxi interaction-cue projection failed: {error}");
            }
            Err(_) => kovi::log::warn!("Yunxi interaction-cue projection timed out"),
        }
    });
}

/// 把会话理解的**解释结果**投影进 Core。
///
/// 与 [`project_interaction_cues`] 成对：同一次分类调用的两个出口，一个交情绪证据、
/// 一个交言语行为。**只发真的认出什么的结果**——`unknown` 什么都不发：往 Core 塞一条
/// "我不知道这是什么"只是噪音，而 Core 那一侧本来就会按标记退回推导。
///
/// `message_id` / `conversation_id` 是**原消息**的因果身份：理解是后台跑的，结果到账
/// 时那条消息早处理完了，没有这两个字段 Core 就不知道这条解释说的是哪条消息、该进哪个
/// 会话的上下文。
pub(crate) fn project_interpretation(
    user_id: i64,
    message_id: Option<MessageId>,
    conversation_id: Option<ConversationId>,
    interpretation: InterpretedMessage,
) {
    if interpretation.speech_act.is_unknown() {
        return;
    }
    kovi::tokio::spawn(async move {
        match timeout(
            NORMAL_EVENT_TIMEOUT,
            project_interpretation_inner(user_id, message_id, conversation_id, interpretation),
        )
        .await
        {
            Ok(Ok(Admission::Accepted)) => {}
            Ok(Ok(Admission::DroppedAtCapacity)) => {
                kovi::log::warn!("Yunxi interpretation projection dropped at runtime capacity");
            }
            Ok(Err(error)) => {
                kovi::log::warn!("Yunxi interpretation projection failed: {error}");
            }
            Err(_) => kovi::log::warn!("Yunxi interpretation projection timed out"),
        }
    });
}

async fn project_interpretation_inner(
    user_id: i64,
    message_id: Option<MessageId>,
    conversation_id: Option<ConversationId>,
    interpretation: InterpretedMessage,
) -> Result<Admission, String> {
    let identities = super::IDENTITY_STORE
        .get()
        .ok_or_else(|| "identity store is not installed".to_string())?;
    let bridge = super::CORE_BRIDGE
        .get()
        .ok_or_else(|| "Core bridge is not installed".to_string())?;
    let external = super::qq::person(user_id).map_err(|error| error.to_string())?;
    let person_id = identities
        .resolve_external_identity(&external)
        .await
        .map_err(|error| error.to_string())?;
    // **因果 ID 与会话归属跟着事件走**：不给的话，Core 只能把这条解释放进全局
    // 工作状态，模型认出来的"纠正/承诺"在下一轮也读不到——见
    // `MessageInterpretedEvent` 的文档。
    let observed =
        MessageInterpretedEvent::new(person_id, message_id, conversation_id, interpretation);
    let scope = observed.scope();
    bridge
        .submit_event(WorldEvent::new(
            Utc::now(),
            scope,
            EventPriority::Normal,
            WorldEventKind::MessageInterpreted(observed),
        ))
        .await
        .map_err(|error| error.to_string())
}

fn has_interaction_evidence(cues: InteractionCues) -> bool {
    cues != InteractionCues::default()
}

async fn project_interaction_cues_inner(
    user_id: i64,
    cues: InteractionCues,
) -> Result<Admission, String> {
    let identities = super::IDENTITY_STORE
        .get()
        .ok_or_else(|| "identity store is not installed".to_string())?;
    let bridge = super::CORE_BRIDGE
        .get()
        .ok_or_else(|| "Core bridge is not installed".to_string())?;
    let external = super::qq::person(user_id).map_err(|error| error.to_string())?;
    let person_id = identities
        .resolve_external_identity(&external)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(mind) = super::mind_runtime() {
        let wait = Duration::from_millis(mind.config().event_update_timeout_ms());
        match timeout(wait, mind.observe_interaction_cues(person_id, cues)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                kovi::log::warn!("Yunxi Mind interaction-cue update failed soft: {error}");
            }
            Err(_) => {
                kovi::log::warn!("Yunxi Mind interaction-cue update timed out and failed soft");
            }
        }
    }
    record_gratitude_evidence(person_id, cues).await;
    let observed =
        InteractionCuesObservedEvent::new(person_id, cues).map_err(|error| error.to_string())?;
    bridge
        .submit_event(WorldEvent::new(
            Utc::now(),
            EventScope::Person { person_id },
            EventPriority::Normal,
            WorldEventKind::InteractionCuesObserved(observed),
        ))
        .await
        .map_err(|error| error.to_string())
}

/// 语义层的 `gratitude`（明确的谢意、歉意、关心）折算成相处证据强度的系数。
///
/// 它给的是一条**中等偏强**的善意：`gratitude_strength = 0.75`（语义层的固定
/// 取值）乘这个系数约等于 0.5 的相处证据，于是约 31 次明确道谢把好感推过 0.5。
/// 比逐条判定的"顺带的好语气"更强是应该的——它判的是"她在道谢"，不是"这句话
/// 语气不错"。
const GRATITUDE_EVIDENCE_SCALE: f32 = 0.65;

/// 道谢走**证据通道**，而不是回合收尾的整行回写。
///
/// 关系行只有一根 `updated_at` 时钟，五个维度各有写者：整行回写写回的是**回合开始
/// 时的快照**，它在回合进行中到账的证据上盖过去（2026-09-14 张力事故）。好感与信任
/// 因此和张力一样，只能由这条 delta 通道改：它把漂移与本列的变化放进同一条 SQL，
/// 既不丢别列的衰减，也不会被别处的回写抹掉。
async fn record_gratitude_evidence(person_id: yunxi_core::PersonId, cues: InteractionCues) {
    let gratitude = cues.gratitude_strength;
    if !gratitude.is_finite() || gratitude <= 0.0 {
        return;
    }
    let Some(relations) = super::relation_store() else {
        return;
    };
    // 负号 = 友好：Core 的相处证据约定"正 = 不友好"。
    let strength = -(gratitude * GRATITUDE_EVIDENCE_SCALE).clamp(0.0, 1.0);
    match relations
        .nudge(person_id, yunxi_core::relation_evidence_nudge(strength))
        .await
    {
        Ok(Some(state)) => println!(
            "[RELATION] 道谢已记账 person={person_id} strength={strength:+.2} tension={:.3} affinity={:.3} trust={:.3}",
            state.tension, state.affinity, state.trust
        ),
        Ok(None) => println!(
            "[RELATION] 道谢跳过：该 person 还没有关系行 person={person_id} strength={strength:+.2}"
        ),
        Err(error) => kovi::log::warn!("Yunxi gratitude evidence failed soft: {error}"),
    }
}

pub(crate) fn project_agent_task(
    task_id: i64,
    actor_user_id: i64,
    question: &str,
    target: GoalState,
) {
    let question = question.to_owned();
    kovi::tokio::spawn(async move {
        match timeout(
            AGENT_GOAL_TIMEOUT,
            project_agent_task_inner(task_id, actor_user_id, &question, target),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => kovi::log::warn!("Yunxi agent-task goal projection failed: {error}"),
            Err(_) => kovi::log::warn!("Yunxi agent-task goal projection timed out"),
        }
    });
}

async fn project_agent_task_inner(
    task_id: i64,
    actor_user_id: i64,
    question: &str,
    target: GoalState,
) -> Result<(), String> {
    if task_id <= 0 {
        return Err("agent task id is invalid".to_string());
    }
    let identities = super::IDENTITY_STORE
        .get()
        .ok_or_else(|| "identity store is not installed".to_string())?;
    let goals = super::GOAL_STORE
        .get()
        .ok_or_else(|| "goal store is not installed".to_string())?;
    let bridge = super::CORE_BRIDGE
        .get()
        .ok_or_else(|| "Core bridge is not installed".to_string())?;
    let external = super::qq::person(actor_user_id).map_err(|error| error.to_string())?;
    let person_id = identities
        .resolve_external_identity(&external)
        .await
        .map_err(|error| error.to_string())?;
    let source_key = task_id.to_string();
    let mut goal = goals
        .get_or_create_external_person_goal(
            AGENT_TASK_SOURCE_KIND,
            &source_key,
            person_id,
            question,
        )
        .await
        .map_err(|error| error.to_string())?;
    if target != GoalState::Active {
        goal = goals
            .transition_external_goal(AGENT_TASK_SOURCE_KIND, &source_key, target)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "agent-task goal link disappeared".to_string())?;
    }
    let kind = if goal.state() == GoalState::Completed {
        WorldEventKind::GoalCompleted(GoalCompletedEvent { goal_id: goal.id() })
    } else {
        WorldEventKind::GoalUpdated(GoalUpdatedEvent { goal_id: goal.id() })
    };
    bridge
        .submit_event(WorldEvent::new(
            Utc::now(),
            EventScope::Goal { goal_id: goal.id() },
            EventPriority::High,
            kind,
        ))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

const fn projection_timeout(priority: EventPriority) -> Duration {
    if priority.requires_backpressure() {
        RELIABLE_EVENT_TIMEOUT
    } else {
        NORMAL_EVENT_TIMEOUT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunxi_core::{ReminderDueEvent, ToolCompletedEvent};

    #[test]
    fn core_owned_understanding_runs_exactly_once_per_visible_turn() {
        // 三个条件：是 Core 的可见回合、开关开着、正文里有东西。
        assert!(should_observe_core_owned(true, "在吗", true));
        // 观察型消息（未点名的群聊背景流量）由 Host 处理，Host 的两条入站处理器
        // 自己会跑一次理解——这里必须排掉，否则 interaction_count 涨两次。
        assert!(!should_observe_core_owned(false, "在吗", true));
        // 开关关掉即回到原状。
        assert!(!should_observe_core_owned(true, "在吗", false));
        // 空正文不值得为它花一次分类调用（图片、贴纸这类消息正文就是空的）。
        assert!(!should_observe_core_owned(true, "", true));
        assert!(!should_observe_core_owned(true, "   \n\t ", true));
    }

    #[test]
    fn missing_understanding_fails_soft_to_neutral_tool_gating() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let understanding = await_core_owned_understanding(MessageId::new()).await;
            assert!(
                !understanding.needs_tool_protocol(),
                "no in-flight classifier must not open tools from keywords"
            );
            assert!(!understanding.reminder_request);
            assert!(!understanding.standing_requirement);
        });
    }

    #[test]
    fn projected_payloads_remain_bounded_and_valid() {
        let reminder = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::High,
            WorldEventKind::ReminderDue(ReminderDueEvent {
                reference: "reminder:42".to_string(),
            }),
        );
        let tool = WorldEvent::new(
            Utc::now(),
            EventScope::Global,
            EventPriority::Normal,
            WorldEventKind::ToolCompleted(ToolCompletedEvent {
                operation: "weather.current".to_string(),
                output: String::new(),
                requires_follow_up: false,
            }),
        );

        assert!(reminder.validate(8).is_ok());
        assert!(tool.validate(8).is_ok());
    }

    #[test]
    fn confident_neutral_sentiment_is_still_meaningful_evidence() {
        assert!(!has_interaction_evidence(InteractionCues::default()));
        assert!(has_interaction_evidence(InteractionCues {
            sentiment_confidence: 0.9,
            ..InteractionCues::default()
        }));
    }

    #[test]
    fn failed_or_timed_out_understanding_never_mutates_state() {
        let ok = crate::model::semantic::MessageUnderstanding::default();
        let failed = crate::model::semantic::MessageUnderstanding::unavailable();
        assert!(super::understanding_may_mutate_state(false, &ok));
        assert!(!super::understanding_may_mutate_state(true, &ok));
        assert!(!super::understanding_may_mutate_state(false, &failed));
    }
}
