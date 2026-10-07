//! 回放记录（P0）：**一次决策的可训练、可评估的最小单元**。
//!
//! # 为什么要有它
//!
//! 离线评估与策略训练都需要"当时看到了什么、有哪些可选动作、选了哪个、概率多少、
//! 结果如何"。这些今天**只存在于当轮的内存里**：计划、动作结果、状态迁移都在
//! [`TurnReport`](crate::platform::driver::TurnReport) 上传给宿主，然后就散了。
//! 而**回放数据无法事后补采**——不记，这一轮的决策就永远拿不回来了。
//!
//! # 三条纪律
//!
//! 1. **不读时钟。** Core 的判定层不读系统时钟（仓库约定），所以记录里**没有时间戳**：
//!    时间由宿主落库时打。这里只描述"决策本身"。
//! 2. **`propensity` 必须来自策略，不许反推。** 今天的动作由手写瀑布唯一确定，
//!    所以真实倾向就是 [`DETERMINISTIC_PROPENSITY`]（1.0）——这不是占位符。
//!    P2 换成受约束采样之后，这个值必须由采样器给出；写成"先记下来再猜"会让
//!    IPS / 双稳健估计系统性算错，而那正是日常那一层唯一的离线评估手段。
//! 3. **`action_set` 先留着。** 确定性策略下它只有一个元素（就是选中的那个），
//!    但字段必须存在：没有候选集，倾向值就没有分母，离线评估无从谈起。
//!
//! [`TurnReport`]: crate::platform::driver::TurnReport

use crate::EventScope;
use crate::expression::ImpulseDisposition;
use crate::runtime::RuntimeObservation;
use serde::{Deserialize, Serialize};

/// 决定这一轮动作的那套策略的版本。
///
/// **改判定就要改它**：离线评估靠它把数据按策略切开——混在一起的数据既评不了新策略，
/// 也说不清一条记录出自哪套规则。
pub const REPLAY_POLICY_VERSION: &str = "heuristic-expression@2026-09";

/// 确定性策略的倾向值：这个动作被选中的概率是 1。
///
/// 见模块文档第 2 条——采样式策略上线后必须由采样器提供，不许再写死。
pub const DETERMINISTIC_PROPENSITY: f32 = 1.0;

/// 决策层面的动作标签：说 / 作为 / 主动接触 / 沉默。
///
/// 这是"说、等、沉默"这条轴的**类型化取值**，也是 P2 表达头要学的标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayAction {
    /// 这一轮产出了要发出去的正文。
    Speak,
    /// 有动作结算（工具/投递等），但没有可见正文。
    Act,
    /// 主动接触真的投出去了（落点是人）。
    Initiative,
    /// 什么都没做——**这是合法取值，不是缺失**。
    Silent,
}

impl ReplayAction {
    /// 稳定拼写。落库与训练都按它对齐，不要在别处再写一份。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Speak => "speak",
            Self::Act => "act",
            Self::Initiative => "initiative",
            Self::Silent => "silent",
        }
    }
}

/// 一次决策的回放记录。
///
/// **没有时间戳**（Core 不读时钟）——宿主落库时补。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnReplay {
    /// 见 [`REPLAY_POLICY_VERSION`]。
    pub policy_version: String,
    /// 选中动作的概率。确定性策略恒为 [`DETERMINISTIC_PROPENSITY`]。
    pub propensity: f32,
    /// 本轮考虑过的候选动作**标识**。确定性策略下只有一个。
    pub action_set: Vec<String>,
    /// 选中的动作（[`ReplayAction::as_str`]）。
    pub chosen_action: String,
    /// 事件类型（serde 的 snake_case，与序列化同一份拼写）。
    pub event_type: String,
    /// 作用域种类：global / conversation / person / goal。
    pub scope_kind: String,
    /// 事件优先级（snake_case）。
    pub priority: String,
    /// 注意处置（snake_case）。
    pub attention: String,
    /// 注意理由（snake_case）。
    pub attention_reason: String,
    /// 注意显著度（0..=100）。
    pub salience: u8,
    /// 本轮状态迁移的**有界摘要**（`；` 连接）——不是结构化状态本身。
    pub state_delta: String,
    /// 这一轮有没有东西真的跨过投递边界。
    pub delivered: bool,
    /// 动作结算条数（工具调用、投递等）。
    pub action_results: u16,
    /// **这一轮的冲动处置**（[`ImpulseDisposition`] 的稳定拼写）。
    ///
    /// `None` = **这一轮没走到表达闸门**（注意力门先挡下、事件类型不是表达机会，
    /// 或判定之前就被拦下）。它与"没有冲动"（`no_impulse`）是两件事：后者问过了、
    /// 她压根没想接；前者**没问过**。宿主落库时把 `None` 写成 SQL `NULL`，
    /// 读的时候记着两者不可互换。
    pub expression_disposition: Option<ImpulseDisposition>,
    /// Which decision system determined chosen_action: "rules" (default heuristic),
    /// "neuro" (neural advisor override), or None (not recorded, pre-integration).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_source: Option<String>,
    /// Human-readable reason for the decision source (e.g. "advisor_unavailable",
    /// "breaker_tripped", "advisor_overrode_speak", "advisor_confirmed_silent").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,
    /// Hour of the **event** timestamp (`occurred_at`), if the caller forwarded it.
    ///
    /// Core's decision layer does not read the wall clock for this field.
    /// Training and serving both use the event's own time so the cyclic
    /// hour features do not skew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hour_of_day: Option<u8>,
    /// Features computed strictly before the speak/silent decision.
    ///
    /// `None` = this record predates the pre-decision columns (or the host
    /// never attached them). Missing is not the same as "all zeros".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_decision: Option<crate::pre_decision::PreDecisionFeatures>,
}

impl TurnReplay {
    /// 从一次走到决策的回合里取字段。
    ///
    /// 入参刻意保持"都是当轮现成的值"：不额外做推断，也不回读状态——
    /// 记录一旦开始解释自己，就会与当时的真实输入漂开。
    ///
    /// `expression_disposition` 同理**必须显式传**：它是在表达闸门那一处当场从
    /// [`crate::ExpressionAssessment::disposition`] 取出的读数，已经挂在
    /// [`RuntimeObservation::expression_disposition`] 上。在这里自己重算判据
    /// 会需要判定本身与参数表（两者都不在作用域里），换来的只会是第二份会分叉的
    /// 判据——那正是上面那句禁止的形状。
    #[must_use]
    pub fn planned(
        observation: &RuntimeObservation,
        chosen: ReplayAction,
        delivered: bool,
        action_results: usize,
        state_transitions: &[String],
        expression_disposition: Option<ImpulseDisposition>,
    ) -> Self {
        Self {
            policy_version: REPLAY_POLICY_VERSION.to_owned(),
            propensity: DETERMINISTIC_PROPENSITY,
            // 确定性策略：候选集就是选中的那一个。字段留着，等采样式策略填满它。
            action_set: vec![chosen.as_str().to_owned()],
            chosen_action: chosen.as_str().to_owned(),
            event_type: snake(&observation.event_type),
            scope_kind: scope_kind(observation.scope).to_owned(),
            priority: snake(&observation.priority),
            attention: snake(&observation.attention.disposition),
            attention_reason: snake(&observation.attention.reason),
            salience: observation.attention.salience,
            decision_source: None,
            decision_reason: None,
            hour_of_day: None,
            pre_decision: None,
            state_delta: state_transitions.join("；"),
            delivered,
            action_results: u16::try_from(action_results).unwrap_or(u16::MAX),
            expression_disposition,
        }
    }
}

/// 作用域种类的稳定拼写。
///
/// 这里用穷举 `match` 而不是 serde：`EventScope` 是带字段的枚举，序列化出来是嵌套对象，
/// 不是我们想要的"种类"。穷举还有个好处——将来加一个作用域，这里会**编译不过**，
/// 而不是安静地记成一个错的种类。
fn scope_kind(scope: EventScope) -> &'static str {
    match scope {
        EventScope::Global => "global",
        EventScope::Conversation { .. } => "conversation",
        EventScope::Person { .. } => "person",
        EventScope::Goal { .. } => "goal",
    }
}

/// 借用各枚举自己的 serde 拼写（`snake_case`），避免在别处再抄一份名字表。
fn snake<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{ReplayAction, TurnReplay};
    use crate::runtime::RuntimeObservation;
    use crate::{
        AttentionDisposition, AttentionReason, AttentionResult, ConversationId, EventId,
        EventPriority, EventScope, EventType, ImpulseDisposition, RuntimeStageTrace, StateUpdate,
    };

    fn observation() -> RuntimeObservation {
        RuntimeObservation {
            event_id: EventId::new(),
            trace_id: EventId::new(),
            root_event_id: EventId::new(),
            event_type: EventType::MessageReceived,
            scope: EventScope::Conversation {
                conversation_id: ConversationId::new(),
            },
            priority: EventPriority::Normal,
            attention: AttentionResult {
                disposition: AttentionDisposition::Attend,
                reason: AttentionReason::AddressedToAgent,
                salience: 70,
            },
            state: StateUpdate {
                global_version: 0,
                conversation_id: None,
                conversation_version: None,
                evicted_conversation: None,
            },
            stages: RuntimeStageTrace::default(),
            // 夹具按"这一轮还没走到表达闸门"建：**没有读数**是绝大多数回合的真相
            // （注意力门先挡下），把它默认成"没有冲动"会把两件事混成一件。
            expression_disposition: None,
            neuro_decision: None,
        }
    }

    /// **四条决策标签各有其拼写，且记录里的事件/作用域/注意都用稳定拼写。**
    ///
    /// 这条同时钉住"确定性策略的倾向值是 1.0"——它现在是真值，P2 换成采样后
    /// 必须由采样器给出；把这条断言留着，是为了让那次改动**必须**面对它。
    #[test]
    fn replay_records_the_decision_with_stable_labels() {
        let observation = observation();
        let transitions = vec!["affect.valence += 0.1".to_owned()];
        let replay = TurnReplay::planned(
            &observation,
            ReplayAction::Speak,
            true,
            2,
            &transitions,
            Some(ImpulseDisposition::Spoken),
        );

        assert_eq!(replay.chosen_action, "speak");
        assert_eq!(replay.action_set, vec!["speak".to_owned()]);
        assert_eq!(replay.event_type, "message_received");
        assert_eq!(replay.scope_kind, "conversation");
        assert_eq!(replay.attention, "attend");
        assert_eq!(replay.attention_reason, "addressed_to_agent");
        assert_eq!(replay.salience, 70);
        assert_eq!(replay.state_delta, "affect.valence += 0.1");
        assert!(replay.delivered);
        assert_eq!(replay.action_results, 2);
        assert_eq!(replay.propensity, super::DETERMINISTIC_PROPENSITY);
        assert_eq!(replay.policy_version, super::REPLAY_POLICY_VERSION);
        // **显式入参真的落进字段**：它是运维侧"她为什么没说话"的那一列。
        assert_eq!(
            replay.expression_disposition,
            Some(ImpulseDisposition::Spoken)
        );
        assert_eq!(ImpulseDisposition::Spoken.as_str(), "impulse_spoken");

        // 四种决策标签的拼写是契约的一部分。
        assert_eq!(ReplayAction::Speak.as_str(), "speak");
        assert_eq!(ReplayAction::Act.as_str(), "act");
        assert_eq!(ReplayAction::Initiative.as_str(), "initiative");
        assert_eq!(ReplayAction::Silent.as_str(), "silent");
    }

    /// 沉默与"什么都没结算"也要落成记录——**缺席本身是训练数据**
    /// （表达头要学的正是"这一轮该不该说"）。
    #[test]
    fn a_silent_turn_is_recorded_not_dropped() {
        let replay = TurnReplay::planned(&observation(), ReplayAction::Silent, false, 0, &[], None);
        assert_eq!(replay.chosen_action, "silent");
        assert!(!replay.delivered);
        assert_eq!(replay.action_results, 0);
        assert!(replay.state_delta.is_empty());
        // **"没走到闸门"与"没有冲动"必须是两个值。** 传 `None` 就该落 `None`；
        // 把它悄悄补成 `NoImpulse`，读的人会把"没问过"读成"问过了、她没想接"。
        assert_eq!(replay.expression_disposition, None);
    }

    /// 四个作用域种类各有拼写（穷举 `match`，加一个作用域会编译不过）。
    #[test]
    fn every_scope_kind_has_a_label() {
        assert_eq!(
            super::scope_kind(EventScope::Global),
            "global",
            "全局作用域也要有名字"
        );
        assert_eq!(
            super::scope_kind(EventScope::Person {
                person_id: crate::PersonId::new()
            }),
            "person"
        );
        assert_eq!(
            super::scope_kind(EventScope::Goal {
                goal_id: crate::GoalId::new()
            }),
            "goal"
        );
    }
}
