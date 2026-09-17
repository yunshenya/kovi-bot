//! 运行时**不变量**：那些决定"什么算数"的纯判定，与状态机无关。
//!
//! # 为什么它们在这里，而不在 `runtime/mod.rs` 里
//!
//! `runtime` 是整个 core 里层与层相遇的地方——它承载编排（准入、水合、派发、记账、
//! 擦除），而编排天然带着 `&mut self`、`.await` 与一堆服务句柄。那些纯判定混在
//! 里面时看不出区别，于是一个问题变成了两个：**这条规则是什么**，和**它在这一轮
//! 的哪一步被调用**。
//!
//! 抽出来的判据只有一条：**没有 `self`、没有 `await`、没有 I/O，给定同样的输入
//! 永远给同样的结论**。这样的东西能脱离整台运行时被单测，改起来也不怕碰到状态。
//!
//! 这里**只放纯函数**。往里加带状态的东西就等于把 `runtime/mod.rs` 的复杂度搬了个
//! 家——那样拆分只是把耦合藏进 `use` 语句，一点没减少。
//!
//! （2026-09-18 六项优化的第 4 项。`runtime/mod.rs` 按测试边界**细拆是另一件事**，
//! 明确不做：那要等缝上的测试先画出边界。）

use crate::planner::PlannerOutputValidationError;
use crate::{DecisionPlan, EventScope, PlannerError, WorldEvent};

/// 这一轮有没有可投递的落点。
///
/// 入站消息的落点就是它自己所在的会话，所以只要有会话作用域就投得出去；
/// 真正的"这个人现在可达吗"是**派发时**由 `DeliveryResolver` 回答的（见
/// `arbiter`），这里只回答结构问题。
pub(super) fn target_of_event(event: &WorldEvent) -> Option<()> {
    event.scope().conversation_id().map(|_| ())
}

pub(super) fn due_open_loop_id(event: &WorldEvent) -> Option<crate::OpenLoopId> {
    match event.kind() {
        crate::WorldEventKind::ProspectiveMemoryDue(due) => Some(due.open_loop_id),
        _ => None,
    }
}

/// Derive the exact action key used by both capability-aware planners and the
/// runtime's final `ProposedAction`.
#[must_use]
pub fn planned_action_idempotency_key(event: &WorldEvent, intent_index: usize) -> String {
    if let Some(open_loop_id) = due_open_loop_id(event) {
        // 到期线索的键**故意不含 `event.id()`**：同一条线索的键在它的整个生命周期
        // 里是稳定的，这样"宿主因为容量丢弃后重试、或租约过期后被 `recover_stale_triggered`
        // 重新打开"都不会把同一条提醒再送一遍——那会变成给对方发重复消息，而本仓把
        // "重复可见消息"当成硬不变量。
        //
        // 代价写在明处：如果一条线索真的需要**第二次**到期（同一个 `(open_loop_id,
        // intent_index)` 再送一次），它会撞上上一次那条终态而被判 `Duplicate`。当前
        // 到期链路上没有任何路径会产生"第二条合法到期"——终态失败之后一律不再重排
        // （见 `defer_due_open_loop_without_schedule`），成功则结案或租约关闭。
        return format!("open-loop:{open_loop_id}:delivery:{intent_index}");
    }
    // Bind only the ROOT message event to the stable message identity. A
    // re-minted / re-submitted root message mints a fresh EventId, so keying
    // on EventId would admit the same logical message twice and send a
    // duplicate reply. Derived events (tool follow-ups etc.) inherit the root's
    // source message id, so keying them on it too would collide with the root's
    // own intents; they keep their own event id, and their dedup is already
    // guarded by the root's stable key.
    if event.trace().depth() == 0
        && let Some(message_id) = event.source_message_id()
    {
        return format!("message:{message_id}:intent:{intent_index}");
    }
    crate::event_action_idempotency_key(event.id(), intent_index)
}

pub(super) fn apply_action_idempotency_key(
    action: &mut crate::ProposedAction,
    idempotency_key: String,
) -> Result<(), crate::ActionValidationError> {
    let metadata = match action {
        crate::ProposedAction::Speak(action) => &mut action.metadata,
        crate::ProposedAction::Act(action) => &mut action.metadata,
        crate::ProposedAction::Noop => return Ok(()),
    };
    metadata.idempotency_key = idempotency_key;
    metadata.validate()
}

pub(super) fn apply_planned_action_idempotency(
    action: &mut crate::ProposedAction,
    event: &WorldEvent,
    intent_index: usize,
) -> Result<(), crate::ActionValidationError> {
    apply_action_idempotency_key(action, planned_action_idempotency_key(event, intent_index))
}

pub(super) fn validate_intent_targets(
    event: &WorldEvent,
    plan: &DecisionPlan,
) -> Result<(), PlannerError> {
    for intent in &plan.intents {
        let allowed = match (event.scope(), intent) {
            (_, crate::CognitiveIntent::Noop) => true,
            // 表达的落点现在是数据：目标自己带 `ActionScope`，判据因此只有一条，
            // 不会因为新增一个目标种类而漏掉一处。
            (scope, crate::CognitiveIntent::Speak { target, .. }) => {
                scope_matches_action_scope(scope, target.scope())
            }
            (scope, crate::CognitiveIntent::Act { scope: target, .. }) => {
                scope_matches_action_scope(scope, *target)
            }
        };
        if !allowed {
            let reason = match intent {
                crate::CognitiveIntent::Speak { target, .. } => format!(
                    "speak targets {:?} from {:?}",
                    target.scope(),
                    event.scope()
                ),
                crate::CognitiveIntent::Act { tool_name, .. } => format!(
                    "use_tool `{tool_name}` targets {:?} from {:?}",
                    intent.action_scope(),
                    event.scope()
                ),
                _ => format!(
                    "intent targets {:?} from {:?}",
                    intent.action_scope(),
                    event.scope()
                ),
            };
            return Err(PlannerError::InvalidOutput(
                PlannerOutputValidationError::IntentOutsideEventScope { reason },
            ));
        }
    }
    Ok(())
}

pub(super) fn scope_matches_action_scope(
    event_scope: EventScope,
    action_scope: crate::ActionScope,
) -> bool {
    match (event_scope, action_scope) {
        (EventScope::Global, crate::ActionScope::Global) => true,
        (
            EventScope::Conversation { conversation_id },
            crate::ActionScope::Conversation(target),
        ) => conversation_id == target,
        (EventScope::Person { person_id }, crate::ActionScope::Person(target)) => {
            person_id == target
        }
        (EventScope::Goal { .. }, crate::ActionScope::Global) => false,
        _ => false,
    }
}

/// 这个动作有没有**真的把东西送到人面前**。
///
/// 只有 `SendMessage` 与 `ReachOut` 算。工具调用不是投递：它产出的是资料，真正
/// 送达的是它之后那一轮可见回复。把工具成功当成投递成功，会让一条到期的未完结
/// 线索（提醒、约定）在**什么都没发出去**的时候就被结掉，而随后的 follow-up 回合
/// 一旦失败就再也没有重试的由头（2026-09-15 评审）。
pub(super) fn action_delivers_to_target(action: &crate::ProposedAction) -> bool {
    // 「送到人面前」就是 §1.2 的表达：她把自己的话给出去。问分类点，而不是
    // 再抄一遍变体清单，否则将来新增一个表达变体会在这里被漏掉。
    matches!(
        action.classify(),
        crate::action::ActionClass::Expression { .. }
    )
}

/// 把 `event.id()` 折进幂等键的那个变体。**只有测试用它**：生产路径走
/// [`planned_action_idempotency_key`]，而到期线索的键刻意不含 `event.id()`。
#[cfg(test)]
pub(crate) fn apply_event_action_idempotency(
    action: &mut crate::ProposedAction,
    event_id: crate::EventId,
    intent_index: usize,
) -> Result<(), crate::ActionValidationError> {
    apply_action_idempotency_key(
        action,
        crate::event_action_idempotency_key(event_id, intent_index),
    )
}
