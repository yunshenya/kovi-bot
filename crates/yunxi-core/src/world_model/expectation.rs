//! Bounded workflow expectations — what she predicts will happen next.
//!
//! **它是四种"未来 / 过去"的东西之一**：Expectation 是"我预测接下来会发生什么"，
//! 而且预测的是**某个具体事件**（模式写在 [`ExpectedEventPattern`] 里）。它既不是
//! [`crate::OpenLoop`]（我手上没做完的事），也不是 [`crate::Goal`]（我希望达到
//! 什么），更不是 [`crate::Memory`]（过去发生了什么）。四者界线见 crate 文档的
//! 「四种"未来 / 过去"的东西，不要混」一节。
//!
//! 与 OpenLoop 最容易混的一处，写在这里：**"等一个结果"会同时有两者**——
//! OpenLoop 记"我在等"（了结由人决定），Expectation 记"我猜他会回话"（了结由
//! **现实**决定）。现实没来，预期作废；但那件事仍然在她手上。谁都不许拿一条
//! 出来代表另一条。

use crate::executive::ExpectationId;
use crate::{ActionId, EventType, WorldEvent, WorldEventKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_EXPECTATIONS: usize = 64;
pub const MAX_EXPECTATION_TEXT_BYTES: usize = 2 * 1_024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum ExpectedEventPattern {
    EventType(EventType),
    /// 宿主声明的某一种事件。`EventType::HostDeclared` 只说"这一类"，这个模式
    /// 说到具体是哪一种——否则"我在等构建结果"会被任意一条宿主事件兑现。
    HostEvent {
        kind: String,
    },
    MessageContains(String),
    ToolCompleted {
        operation: String,
    },
    ToolFailed {
        operation: String,
    },
    ActionSucceeded {
        idempotency_key: String,
    },
    Custom(String),
}

impl ExpectedEventPattern {
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::MessageContains(value)
            | Self::Custom(value)
            | Self::HostEvent { kind: value }
            | Self::ToolCompleted { operation: value }
            | Self::ToolFailed { operation: value }
            | Self::ActionSucceeded {
                idempotency_key: value,
            } if value.is_empty() || value.len() > MAX_EXPECTATION_TEXT_BYTES => {
                Err("expectation pattern text is out of bounds")
            }
            _ => Ok(()),
        }
    }

    /// 这条预期是关于什么的（见 [`ExpectationSubject`]）。
    #[must_use]
    pub fn subject(&self) -> ExpectationSubject {
        match self {
            Self::ToolCompleted { operation } | Self::ToolFailed { operation } => {
                ExpectationSubject::Tool {
                    operation: operation.clone(),
                }
            }
            Self::HostEvent { kind } => ExpectationSubject::HostEvent { kind: kind.clone() },
            Self::EventType(event_type) => ExpectationSubject::Event {
                event_type: *event_type,
            },
            Self::MessageContains(needle) => ExpectationSubject::Message {
                needle: needle.clone(),
            },
            Self::ActionSucceeded { idempotency_key } => ExpectationSubject::Action {
                idempotency_key: idempotency_key.clone(),
            },
            Self::Custom(label) => ExpectationSubject::Other {
                label: label.clone(),
            },
        }
    }

    #[must_use]
    pub fn matches(&self, event: &WorldEvent) -> bool {
        match self {
            Self::EventType(event_type) => event.kind().event_type() == *event_type,
            Self::HostEvent { kind } => {
                matches!(event.kind(), WorldEventKind::HostDeclared(host) if host.kind() == kind)
            }
            Self::MessageContains(needle) => match event.kind() {
                WorldEventKind::MessageReceived(message) => {
                    message.content.as_text().contains(needle)
                }
                WorldEventKind::MessageSent(message) => message
                    .content
                    .as_ref()
                    .is_some_and(|content| content.as_text().contains(needle)),
                _ => false,
            },
            Self::ToolCompleted { operation } => match event.kind() {
                WorldEventKind::ToolCompleted(result) => tool_result_covers(
                    &result.operation,
                    &result.output,
                    operation,
                    ToolOutcome::Completed,
                ),
                _ => false,
            },
            Self::ToolFailed { operation } => match event.kind() {
                WorldEventKind::ToolFailed(result) => &result.operation == operation,
                // 一批里失败的那条也在信封里（信封本身是 `ToolCompleted`，
                // 逐条 `status` 才是收场方式）。
                WorldEventKind::ToolCompleted(result) => tool_result_covers(
                    &result.operation,
                    &result.output,
                    operation,
                    ToolOutcome::Failed,
                ),
                _ => false,
            },
            Self::ActionSucceeded { idempotency_key } => match event.kind() {
                WorldEventKind::ActionSucceeded(result) => {
                    &result.idempotency_key == idempotency_key
                }
                _ => false,
            },
            Self::Custom(value) => {
                format!("{:?}", event.kind().event_type()).eq_ignore_ascii_case(value)
            }
        }
    }
}

/// 一轮里两个以上工具结果被打包成一条跟进事件时，那条事件用的 `operation`。
///
/// 它是 **Core 自己的信封名**（见 `runtime::serialize_tool_batch`），不是任何一个
/// 宿主工具的名字——所以不可能与真实工具名撞车。
pub const TOOL_BATCH_OPERATION: &str = "core.tool_batch";

/// 一条工具结果是**怎么收场**的。
///
/// 单条结果由事件种类自己说（`ToolCompleted` / `ToolFailed`）；一批里的每一条则由
/// 载荷里那个 `status` 说（[`serialize_tool_batch`](crate::runtime) 写的
/// `"completed"` / `"failed"`）。两边必须是同一套口径，否则同一次失败会在"单工具轮"
/// 与"多工具轮"里得到相反的记账——这正是本类型存在的理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolOutcome {
    Completed,
    Failed,
}

/// 这次工具结果**有没有覆盖到**点名的那条工具，**且收场方式与预期一致**。
///
/// 两种情况算覆盖：
///
/// 1. 结果本身就是那条工具（单条结果的事件种类就是它的收场方式）；
/// 2. 结果是一批工具的信封（[`TOOL_BATCH_OPERATION`]），而载荷里列出的那条工具
///    **就是 `expected_outcome` 这种收场**。
///
/// 第 2 种必须在这里解：载荷结构是 Core 自己定的（`serialize_tool_batch` 产出
/// `{"results":[{"operation":…,"status":…}]}`），所以这不是"猜格式"。
///
/// 少了它，多工具计划里每条派生预期都匹配不上那条聚合事件——**成功的工具会被记成
/// 落空**：走 `Violated`/`Expired`，校准账本照记一次 `Missed`，情绪上再多吃一记
/// 冤枉的预测误差。工具确实回话了，只是回在了信封里。
///
/// **只看 `operation` 不看 `status` 是反过来的错**：一批里失败的那条在载荷里写的是
/// `status:"failed"`，只看名字就会把它**兑现成一次成功命中**——校准置信度被推高，
/// 还产生一条正向的 confirmation 预测误差。同一批里的一成一败于是比单工具轮更"准"，
/// 这是纯粹的记账错误，不是口径差异。解不出 `status`（载荷形状变了、或没见过的取值）
/// **一律不算命中**：宁可记落空，也不许把不知道的事记成成功。
#[must_use]
fn tool_result_covers(
    result_operation: &str,
    output: &str,
    expected: &str,
    expected_outcome: ToolOutcome,
) -> bool {
    if result_operation == expected {
        return true;
    }
    if result_operation != TOOL_BATCH_OPERATION {
        return false;
    }
    batched_tool_outcome(output, expected) == Some(expected_outcome)
}

/// 一批工具的信封里，点名的那条工具**以什么状态**收场。
///
/// `None` = 载荷解不开、没列出这条工具、或它的 `status` 不是 Core 写的那两个取值
/// 之一。三种都只能得出"不知道"，而不知道不算命中。
#[must_use]
fn batched_tool_outcome(output: &str, expected: &str) -> Option<ToolOutcome> {
    let payload = serde_json::from_str::<serde_json::Value>(output).ok()?;
    payload
        .get("results")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("operation").and_then(serde_json::Value::as_str) == Some(expected))
        .and_then(
            |entry| match entry.get("status").and_then(serde_json::Value::as_str) {
                Some("completed") => Some(ToolOutcome::Completed),
                Some("failed") => Some(ToolOutcome::Failed),
                _ => None,
            },
        )
}

/// 一条预期"是关于什么的"的**可判定形态**。
///
/// [`crate::PredictionError`] 上那个 `outcome_label` 是给人看的一句话；
/// 宿主需要的是能拿去**路由**的东西。最要紧的一条路由是："这个工具没有按预期
/// 收场"——世界模型的校准记录正等着它（见 [`crate::ToolExpectationEvidence`]）。
/// 没有这个字段，宿主只能去匹配中文字符串，那是第二个真相。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum ExpectationSubject {
    /// 在等某个工具的结果。
    Tool { operation: String },
    /// 在等宿主声明的某一种事件。
    HostEvent { kind: String },
    /// 在等某一类 Core 事件。
    Event { event_type: EventType },
    /// 在等消息里出现某句话。
    Message { needle: String },
    /// 在等某个动作成功。
    Action { idempotency_key: String },
    /// 其它（宿主自定义的 `Custom` 模式）。
    Other { label: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectationStatus {
    Pending,
    Satisfied,
    Violated,
    Expired,
    Cancelled,
}

impl ExpectationStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }
}

/// One expectation that reached a terminal status, with the expectation itself.
///
/// [`ExpectationObservation`] reports identifiers only, which is enough to
/// count outcomes but not to act on them: a consumer that wants to tell a task
/// "the thing you expected did not happen" needs the pattern. The tracker drops
/// terminal expectations in the same pass, so this is the last moment the
/// expectation can be read.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedExpectation {
    pub expectation: Expectation,
    pub status: ExpectationStatus,
    /// Which subject the expectation belonged to.
    ///
    /// A task-owned expectation is routed back to its task; one owned by a
    /// conversation outlives the task and has to find its owner another way.
    pub scope: crate::executive::ExecutiveScope,
}

/// Result of observing one event against the bounded pending set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpectationObservation {
    pub satisfied: Vec<ExpectationId>,
    pub expired: Vec<ExpectationId>,
    /// 被显式判定为"没发生"的预期。
    ///
    /// `Expectation::observe` 自己只会产生 Pending/Satisfied/Expired，这两个终态来自
    /// `violate()`/`cancel()`。把它们一并报出来，是因为 `observe_expectations` 观察完
    /// 会 `retain(Pending)`：如果它们落进空分支，既不会被上报、也不会当场清理（要等
    /// 下一条别的预期变动才顺带删掉）——将来谁真的接上这两个状态，就会变成"静默消失"。
    pub violated: Vec<ExpectationId>,
    pub cancelled: Vec<ExpectationId>,
}

impl ExpectationObservation {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.satisfied.is_empty()
            && self.expired.is_empty()
            && self.violated.is_empty()
            && self.cancelled.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expectation {
    pub id: ExpectationId,
    pub source_action_id: ActionId,
    pub expected_event: ExpectedEventPattern,
    pub confidence: f32,
    pub expires_at: Option<DateTime<Utc>>,
    pub status: ExpectationStatus,
    /// The task (trace root) this expectation belongs to, when Core registered
    /// it on a turn's behalf.
    ///
    /// An expectation describes what a turn expected to happen next, so when it
    /// resolves the result has to reach *that* task's working memory. Without
    /// this the runtime could only report that some expectation somewhere
    /// ended, which no follow-up round can act on.
    ///
    /// Never serialized: a trace root identifies an event in *this* process's
    /// queue, and a host persists expectations. Restoring a stale root after a
    /// restart would route a resolution into a task that no longer exists,
    /// creating working memory nothing can ever release. A restored
    /// expectation therefore has no task, which is the honest answer — its task
    /// did not survive the process either.
    #[serde(skip)]
    pub trace_root: Option<crate::EventId>,
}

pub type ExpectationSnapshot = Expectation;

impl Expectation {
    #[must_use]
    pub fn new(
        source_action_id: ActionId,
        expected_event: ExpectedEventPattern,
        confidence: f32,
        expires_at: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            id: ExpectationId::new(),
            source_action_id,
            expected_event,
            confidence: if confidence.is_finite() {
                confidence.clamp(0.0, 1.0)
            } else {
                0.0
            },
            expires_at,
            status: ExpectationStatus::Pending,
            trace_root: None,
        }
    }

    /// Binds this expectation to the task that formed it.
    #[must_use]
    pub const fn for_trace(mut self, trace_root: crate::EventId) -> Self {
        self.trace_root = Some(trace_root);
        self
    }

    /// The task that formed this expectation, when Core registered it.
    #[must_use]
    pub const fn trace_root(&self) -> Option<crate::EventId> {
        self.trace_root
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err("expectation confidence must be within 0..=1");
        }
        self.expected_event.validate()
    }

    #[must_use]
    pub fn observe(&mut self, event: &WorldEvent, now: DateTime<Utc>) -> ExpectationStatus {
        if self.status != ExpectationStatus::Pending {
            return self.status;
        }
        if self.expires_at.is_some_and(|expires| expires <= now) {
            self.status = ExpectationStatus::Expired;
        } else if self.expected_event.matches(event) {
            self.status = ExpectationStatus::Satisfied;
        }
        self.status
    }

    pub fn expire_if_due(&mut self, now: DateTime<Utc>) -> bool {
        if self.status == ExpectationStatus::Pending
            && self.expires_at.is_some_and(|expires| expires <= now)
        {
            self.status = ExpectationStatus::Expired;
            true
        } else {
            false
        }
    }

    pub fn cancel(&mut self) -> bool {
        if self.status != ExpectationStatus::Pending {
            return false;
        }
        self.status = ExpectationStatus::Cancelled;
        true
    }

    pub fn violate(&mut self) -> bool {
        if self.status != ExpectationStatus::Pending {
            return false;
        }
        self.status = ExpectationStatus::Violated;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **一批工具的回话，要算在每一条被点名的工具头上。**
    ///
    /// 一轮里两个以上最终结果会被 runtime 打包成**一条**跟进事件，它的
    /// `operation` 是 [`TOOL_BATCH_OPERATION`]，真正的工具名在载荷里。而每条工具
    /// 的派生预期是按**真实工具名**登记的（见 `runtime::register_plan_expectations`）。
    /// 只比字符串的话，多工具计划里每一条预期都匹配不上那条聚合事件——**成功的
    /// 工具被记成落空**：走 `Violated`/`Expired`，校准记一次冤枉的 `Missed`，
    /// 情绪上再多吃一记预测误差。
    ///
    /// **按收场方式分开兑现**：一批里成的那条兑现 `ToolCompleted`，败的那条兑现
    /// `ToolFailed`。此前这条用例把 `status:"failed"` 的 `calculator` 也断言成
    /// `ToolCompleted` 命中——那是把错行为钉成了预期，正是"实现错了、测试却是绿的"
    /// 那个样本。
    #[test]
    fn a_tool_batch_envelope_covers_every_tool_inside_it() {
        let batch = |output: &str| {
            WorldEvent::new(
                Utc::now(),
                crate::EventScope::Conversation {
                    conversation_id: crate::ConversationId::new(),
                },
                crate::EventPriority::Normal,
                crate::WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                    operation: TOOL_BATCH_OPERATION.to_owned(),
                    output: output.to_owned(),
                    requires_follow_up: true,
                }),
            )
        };
        let envelope = batch(
            r#"{"results":[{"operation":"web.search","status":"completed"},{"operation":"calculator","status":"failed"}]}"#,
        );

        assert!(
            ExpectedEventPattern::ToolCompleted {
                operation: "web.search".to_owned(),
            }
            .matches(&envelope),
            "这批里成功的那条必须兑现成功预期"
        );
        assert!(
            !ExpectedEventPattern::ToolCompleted {
                operation: "calculator".to_owned(),
            }
            .matches(&envelope),
            "这批里失败的那条不许兑现成功预期——否则校准置信度被推高、还多一条正向误差"
        );
        assert!(
            ExpectedEventPattern::ToolFailed {
                operation: "calculator".to_owned(),
            }
            .matches(&envelope),
            "失败的那条要兑现失败预期，不能因为装在信封里就永远匹配不上"
        );
        assert!(
            !ExpectedEventPattern::ToolFailed {
                operation: "web.search".to_owned(),
            }
            .matches(&envelope),
            "成功的那条不该兑现失败预期"
        );
        assert!(
            !ExpectedEventPattern::ToolCompleted {
                operation: "weather.current".to_owned(),
            }
            .matches(&envelope),
            "没在这批里的工具不许被顺手兑现"
        );

        // 载荷不是 Core 那个形状时**不猜**：只按信封名匹配，不放行任何具体工具。
        let malformed = batch("not json at all");
        assert!(
            !ExpectedEventPattern::ToolCompleted {
                operation: "web.search".to_owned(),
            }
            .matches(&malformed),
            "解不出载荷就不该兑现任何工具预期"
        );
        assert!(
            !ExpectedEventPattern::ToolFailed {
                operation: "web.search".to_owned(),
            }
            .matches(&malformed),
            "解不出载荷也不该把落空兑现成失败"
        );

        // 逐条 `status` 是 Core 自己写的两个取值。别的取值（换了一版宿主、格式变了）
        // **一律不算命中**：宁可记落空，也不许把不知道的事记成成功。
        let unknown_status = batch(r#"{"results":[{"operation":"web.search","status":"ok"}]}"#);
        assert!(
            !ExpectedEventPattern::ToolCompleted {
                operation: "web.search".to_owned(),
            }
            .matches(&unknown_status),
            "认不出的 status 不能当成成功"
        );
    }

    /// 单条结果仍然按工具名精确匹配（聚合只在两条以上时发生）。
    #[test]
    fn a_single_tool_result_still_matches_by_name() {
        let event = WorldEvent::new(
            Utc::now(),
            crate::EventScope::Conversation {
                conversation_id: crate::ConversationId::new(),
            },
            crate::EventPriority::Normal,
            crate::WorldEventKind::ToolCompleted(crate::ToolCompletedEvent {
                operation: "calculator".to_owned(),
                output: "4".to_owned(),
                requires_follow_up: true,
            }),
        );
        assert!(
            ExpectedEventPattern::ToolCompleted {
                operation: "calculator".to_owned(),
            }
            .matches(&event)
        );
        assert!(
            !ExpectedEventPattern::ToolCompleted {
                operation: "web.search".to_owned(),
            }
            .matches(&event)
        );
    }

    #[test]
    fn a_trace_root_never_survives_serialization() {
        // The root names an event in this process's queue, and hosts persist
        // expectations. A restored stale root would route a resolution into a
        // task that no longer exists — working memory nothing can release.
        let expectation = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::EventType(crate::EventType::IdleTick),
            0.8,
            None,
        )
        .for_trace(crate::EventId::new());
        assert!(expectation.trace_root().is_some());
        let encoded = serde_json::to_value(&expectation).expect("serializes");
        assert!(
            encoded.get("trace_root").is_none(),
            "trace root leaked into the persisted form: {encoded}"
        );
        let restored: Expectation = serde_json::from_value(encoded).expect("deserializes");
        assert_eq!(restored.trace_root(), None);
        // Everything the host durably needs is still there.
        assert_eq!(restored.id, expectation.id);
        assert_eq!(restored.expected_event, expectation.expected_event);
    }

    /// "我在等构建结果"不能被**别的**宿主种类兑现。
    ///
    /// 光比 `EventType::HostDeclared` 会把"构建失败"与"传感器触发"当成同一种，
    /// 于是她等的东西被一条无关事件结掉——这正是把具体种类名带进模式的原因。
    #[test]
    fn a_host_event_expectation_matches_only_its_own_kind() {
        let host_event = |kind: &str| {
            WorldEvent::new(
                Utc::now(),
                crate::EventScope::Conversation {
                    conversation_id: crate::ConversationId::new(),
                },
                crate::EventPriority::Normal,
                WorldEventKind::HostDeclared(
                    crate::HostDeclaredEvent::new(
                        kind,
                        crate::AttentionDisposition::Attend,
                        "宿主摘要",
                    )
                    .expect("valid host event"),
                ),
            )
        };
        let pattern = ExpectedEventPattern::HostEvent {
            kind: "build.failed".to_owned(),
        };
        assert!(pattern.matches(&host_event("build.failed")));
        assert!(
            !pattern.matches(&host_event("sensor.tripped")),
            "别的宿主种类不能兑现它"
        );
        // 粗粒度的 `EventType::HostDeclared` 仍然按"这一类"匹配。
        assert!(
            ExpectedEventPattern::EventType(crate::EventType::HostDeclared)
                .matches(&host_event("sensor.tripped"))
        );
    }
}
