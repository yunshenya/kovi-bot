//! 模型失败回合的"零副作用"登记。
//!
//! 约定：一个回合里的门控 / 决策 / 生成调用只要因模型本身失败（超时、429、
//! provider 报错、输出无法解析），这一回合就**当作没有发生过**——不推进频率与
//! 密度计数、不写接收反馈、不打"看见但没回"标记、不动主动计时器与注意力/冷却、
//! 不写与这一回合绑定的记忆。只留日志与指标。
//!
//! 为什么要一张登记表：生成调用藏在好几层之下，只回给调用方一个 `bool replied`，
//! 而"模型失败"与"模型选择沉默"对上层来说都是 `false`。两者的语义完全相反：
//! 沉默是一次真实的决定，应该落账；失败是一次没有发生的回合，不能落账。模型网关
//! 在出口处按 [`ReplyTicket`] 登记失败，回合收尾时调用方 [`take_model_failure`]
//! 一次取走，从而在不改动深层签名的前提下区分这两种 `false`。
//!
//! 表是有界的：登记了却没人取走（回合被打断、panic）的条目按 TTL 清掉。

use super::interrupt::ReplyTicket;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// 未被取走的登记最多保留多久。远长于一次生成的正常时延。
const FAILURE_TTL: Duration = Duration::from_secs(300);
/// 防呆上限：同时在飞的回合数远低于它。
const MAX_ENTRIES: usize = 256;

/// 失败发生在回合的哪一步（只用于日志与指标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelFailureStage {
    /// 语义理解 / 插话决策这类"要不要回"的判定调用。
    Decision,
    /// 回复正文的生成调用（含原生工具轮）。
    Generation,
}

impl ModelFailureStage {
    const fn metric_key(self) -> &'static str {
        match self {
            Self::Decision => "turn_model_failure_decision",
            Self::Generation => "turn_model_failure_generation",
        }
    }
}

static FAILURES: LazyLock<Mutex<HashMap<ReplyTicket, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 记一次模型失败：日志 + 指标（总是记）；有票据时再登记到表里。
pub(crate) fn note_model_failure(ticket: Option<ReplyTicket>, stage: ModelFailureStage) {
    crate::metrics::record_named(stage.metric_key(), 1);
    kovi::log::warn!(
        "模型调用失败，本回合按零副作用处理 (stage={stage:?}, scope={:?})",
        ticket.map(ReplyTicket::scope)
    );
    let Some(ticket) = ticket else {
        return;
    };
    let Ok(mut failures) = FAILURES.lock() else {
        return;
    };
    let now = Instant::now();
    failures.retain(|_, at| now.duration_since(*at) < FAILURE_TTL);
    while failures.len() >= MAX_ENTRIES {
        let Some(key) = failures.keys().next().copied() else {
            break;
        };
        failures.remove(&key);
    }
    failures.insert(ticket, now);
}

/// 取走这张票据上的失败登记：本回合有过模型失败就返回 `true`（只返回一次）。
pub(crate) fn take_model_failure(ticket: ReplyTicket) -> bool {
    FAILURES
        .lock()
        .ok()
        .and_then(|mut failures| failures.remove(&ticket))
        .is_some_and(|at| at.elapsed() < FAILURE_TTL)
}

/// 因模型失败而"没有发生"的 Core 回合，按触发它的入站事件登记。
///
/// 群聊回合状态段（#78）的 `seen_without_reply` 是从事件历史推出来的："最后一条
/// 她发出的消息之后收到的消息"。模型失败的回合什么也没发出，于是那条消息下一轮会
/// 被标成"看过没接"——可她其实没有看过、也没有决定不接。这里记下这些事件，让
/// 回合状态段把它们当作"没被处理过"，而不是"看过选择不回"。
static FAILED_TURN_EVENTS: LazyLock<Mutex<HashMap<yunxi_core::EventId, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 登记一个因模型失败而没有发生的回合（触发事件）。
pub(crate) fn note_failed_turn_event(event_id: yunxi_core::EventId) {
    let Ok(mut events) = FAILED_TURN_EVENTS.lock() else {
        return;
    };
    let now = Instant::now();
    events.retain(|_, at| now.duration_since(*at) < FAILED_EVENT_TTL);
    while events.len() >= MAX_ENTRIES {
        let Some(key) = events.keys().next().copied() else {
            break;
        };
        events.remove(&key);
    }
    events.insert(event_id, now);
}

/// 这个入站事件触发的回合是不是因模型失败而没有发生。
pub(crate) fn turn_event_failed(event_id: yunxi_core::EventId) -> bool {
    FAILED_TURN_EVENTS
        .lock()
        .ok()
        .and_then(|events| events.get(&event_id).copied())
        .is_some_and(|at| at.elapsed() < FAILED_EVENT_TTL)
}

/// 失败事件登记保留多久：覆盖回合状态段的历史窗口即可。
const FAILED_EVENT_TTL: Duration = Duration::from_secs(3_600);

/// 一次生成回合的三种结局。`false` 不再身兼"沉默"与"失败"两职。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnOutcome {
    /// 真的发出了可见回复。
    Replied,
    /// 模型正常给出了"不回"的结果：一次真实的决定，照常落账。
    Silent,
    /// 模型失败：回合当作没有发生，任何会话状态都不能因此改变。
    ModelFailed,
}

impl TurnOutcome {
    /// 回合收尾时用：把 `replied` 与票据上的失败登记合成一个结局。
    ///
    /// 已经发出可见回复的回合永远算 `Replied`——哪怕中途某一次重试失败过，
    /// 对方确实看到了消息，账必须按"说过了"记。
    pub(crate) fn settle(ticket: ReplyTicket, replied: bool) -> Self {
        let failed = take_model_failure(ticket);
        Self::from_parts(replied, failed)
    }

    pub(crate) const fn from_parts(replied: bool, model_failed: bool) -> Self {
        match (replied, model_failed) {
            (true, _) => Self::Replied,
            (false, true) => Self::ModelFailed,
            (false, false) => Self::Silent,
        }
    }

    pub(crate) const fn replied(self) -> bool {
        matches!(self, Self::Replied)
    }

    pub(crate) const fn model_failed(self) -> bool {
        matches!(self, Self::ModelFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::interrupt::ReplyScope;

    #[test]
    fn failure_is_taken_exactly_once_per_ticket() {
        let ticket = ReplyTicket::for_test(ReplyScope::Group(91_000_001), 7);
        let other = ReplyTicket::for_test(ReplyScope::Group(91_000_001), 8);
        note_model_failure(Some(ticket), ModelFailureStage::Generation);
        assert!(!take_model_failure(other), "别的回合不能被串账");
        assert!(take_model_failure(ticket));
        assert!(!take_model_failure(ticket), "登记只能取走一次");
    }

    #[test]
    fn replied_turn_is_never_reclassified_as_failure() {
        assert_eq!(TurnOutcome::from_parts(true, true), TurnOutcome::Replied);
        assert_eq!(
            TurnOutcome::from_parts(false, true),
            TurnOutcome::ModelFailed
        );
        assert_eq!(TurnOutcome::from_parts(false, false), TurnOutcome::Silent);
    }

    #[test]
    fn settle_consumes_the_registration() {
        let ticket = ReplyTicket::for_test(ReplyScope::Private(91_000_002), 1);
        note_model_failure(Some(ticket), ModelFailureStage::Generation);
        assert!(TurnOutcome::settle(ticket, false).model_failed());
        assert_eq!(TurnOutcome::settle(ticket, false), TurnOutcome::Silent);
    }
}
