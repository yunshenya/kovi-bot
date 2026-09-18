//! 预测 → 现实 → 预期误差。
//!
//! 芸汐不只是记住"过去发生了什么"，她还持有"我原本以为接下来会发生什么"。
//! 那些预期由 [`crate::ExecutiveController`] 登记和结算；本模块负责结算之后
//! 那一半：**现实与预期差了多少、这个差往哪个方向、它接下来还会影响她多久。**
//!
//! 为什么必须单独一层：
//!
//! - 预期结算本身只产出"如期发生 / 到点没来 / 被否定 / 她自己撤回"这几种
//!   事实（见 `ExpectationStatus` 的四个终态），事实本身不改任何状态；
//! - 而"等的人没来"必须留下痕迹——它要抬高情绪、让那个人的下次出现更扎眼、
//!   让这件事更值得被记住。这些痕迹的性质是**误差**，不是事实。
//!
//! ## 它是"事后"的一半，不是 Expectation 本身
//!
//! [`crate::executive::Expectation`] 是**事前**写下的那句赌注（"我猜他会回话"）；
//! 本模块处理的是它**事后**的对账（"现实与它差了多少"）。两者是同一件事的
//! 前后两半，不是两种东西——而它们都不是 [`crate::OpenLoop`]（她手上没做完的
//! 事）或 [`crate::Goal`]（我希望达到什么）。四者界线见 crate 文档的
//! 「四种"未来 / 过去"的东西，不要混」一节。
//!
//! ## 本模块的 `PredictionError` 是**认知层唯一**的那一个
//!
//! 这个 crate 里有两本"预测 — 现实"的账，给它们各自一个名字与 owner：
//!
//! - **本模块的 [`PredictionError`]**：她**自己登记的预期**与现实之间的差。
//!   比较的两侧是一条 [`crate::Expectation`] 与一条到来的事件（见
//!   [`PredictionError::from_resolved`]）。它服务的是情绪、注意、关系、记忆与
//!   校准，是认知层**唯一**的预测误差 owner——要影响她的状态，只能从它出发。
//! - **[`crate::WorldModelPredictionError`]**：世界模型给它自己的预测打的校准
//!   记录（"我猜工具会成功，结果失败了"），比较的两侧是 `OutcomeKind`。它只拥有
//!   世界模型 domain 内部的语义：不产生情绪、不改关系、不进她的表达判定。
//!
//! 两者**不共享可变状态**，也不是同一个概念的两种写法：一本关于"她的期待"，
//! 一本关于"世界的规律"。世界那本要进来只能经**显式转换**
//! （[`crate::ToolExpectationEvidence`] 是现成的一例，方向是 Core → 世界模型），
//! 不许有第二个模块声称自己是全局预测误差 owner。
//!
//! 边界：本模块是纯计算 + 一个有界账本，不碰任何 store、不认识宿主、不调度。
//! 落库与调度由 `runtime` 负责（它只按这里给出的结论行事）；把一条误差变成状态
//! 变更则由 [`crate::CognitiveState`] 负责（域内解释 → `StateChange`）。

use crate::executive::{ExecutiveScope, ExpectationStatus, ResolvedExpectation};
use crate::identity::EventId;
use crate::perception::event::{EventType, WorldEvent};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::Duration;

/// 一次预期误差的四种结局。
///
/// `Satisfied` 也在其中：**被证实**同样是一次误差（很小、且方向为正），
/// 因为"她本来没那么确定"。只有把它算进来，"预期校准"才有意义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectationOutcome {
    /// 她预期的事情发生了。
    Confirmed,
    /// 到点了，那件事没有发生。
    Overdue,
    /// 她预期的事情被否定了（工具明确失败、动作被拒）。
    Contradicted,
    /// 她自己撤回了这个预期——那不是现实给的意外。
    Withdrawn,
}

impl ExpectationOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Overdue => "overdue",
            Self::Contradicted => "contradicted",
            Self::Withdrawn => "withdrawn",
        }
    }

    /// 这个结局是不是"现实打了她一下"。三种非确认结局里，只有撤回不算。
    #[must_use]
    pub const fn is_a_miss(self) -> bool {
        matches!(self, Self::Overdue | Self::Contradicted)
    }

    #[must_use]
    pub const fn from_status(status: ExpectationStatus) -> Option<Self> {
        match status {
            ExpectationStatus::Pending => None,
            ExpectationStatus::Satisfied => Some(Self::Confirmed),
            ExpectationStatus::Expired => Some(Self::Overdue),
            ExpectationStatus::Violated => Some(Self::Contradicted),
            ExpectationStatus::Cancelled => Some(Self::Withdrawn),
        }
    }
}

/// 预期误差的可调参数。
///
/// 这些数字决定"她多容易被现实改变"，是产品判断，所以集中在这里、各自有名字。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpectationTuning {
    /// 被证实时，即使她本来很有把握，也留一点点"确认"的分量。
    ///
    /// 取值是**误差的下限**：`magnitude = confirmation_floor * (1 - confidence)`。
    /// 纯 `1 - confidence` 会让"她确信的事成真"变成零误差，而现实里确认一件
    /// 她确信的事仍然是一次（很弱的）反馈。
    pub confirmation_floor: f32,
    /// 被证实时，这次经历往好的方向偏多少。
    pub confirmation_direction: f32,
    /// 预期落空（`Overdue`）方向的分量：负值 = 比预期差。
    pub overdue_direction: f32,
    /// 预期被否定（`Contradicted`）方向的分量。
    pub contradicted_direction: f32,
    /// 逾期多久算"彻底迟到了"。超过它的迟到不再继续放大误差。
    ///
    /// 这一项是"消失三天"与"迟到十分钟"的区别所在：没有它，两者产生
    /// 一模一样的误差。
    pub overdue_full_scale: Duration,
    /// 逾期时长最多把误差放大多少（`0.5` = 最多放大到 1.5 倍）。
    pub overdue_gain: f32,
    /// 误差留下的内部压力按这个半衰期衰减。
    pub pressure_half_life: Duration,
    /// 同一作用域最多记住几条尚未衰减掉的误差。
    pub max_entries_per_scope: usize,
    /// 账本最多保留多少个作用域。多出来的按最旧淘汰。
    pub max_scopes: usize,
}

impl Default for ExpectationTuning {
    /// 默认值的口径：**一次落空是一次真实的情绪事件，但不是一次判决。**
    ///
    /// - 情绪那一侧的量级（一次落空与一次明显的语气变化应当一样重）不在这里：
    ///   它是 `planner::PredictionMissTuning`，管的是"落到她此刻的情绪上多少"，
    ///   而本表管的是"这一次差了多少"。两张表数值上互不派生。
    /// - 压力半衰期三天：昨天的事今天还在，但三天后基本只剩余味；
    /// - `overdue_full_scale` 一天：迟一整天算"彻底没来"，再迟不额外加码。
    fn default() -> Self {
        Self {
            confirmation_floor: 0.25,
            confirmation_direction: 0.2,
            overdue_direction: -1.0,
            contradicted_direction: -1.0,
            overdue_full_scale: Duration::from_secs(24 * 60 * 60),
            overdue_gain: 0.5,
            pressure_half_life: Duration::from_secs(3 * 24 * 60 * 60),
            max_entries_per_scope: 8,
            max_scopes: 256,
        }
    }
}

impl ExpectationTuning {
    pub fn validate(self) -> Result<(), ExpectationTuningError> {
        for (field, value) in [
            ("confirmation_floor", self.confirmation_floor),
            ("confirmation_direction", self.confirmation_direction),
            ("overdue_direction", self.overdue_direction),
            ("contradicted_direction", self.contradicted_direction),
            ("overdue_gain", self.overdue_gain),
        ] {
            if !value.is_finite() {
                return Err(ExpectationTuningError::NonFinite { field });
            }
        }
        if !(0.0..=1.0).contains(&self.confirmation_floor) {
            return Err(ExpectationTuningError::OutOfRange {
                field: "confirmation_floor",
            });
        }
        if !(0.0..=1.0).contains(&self.overdue_gain) {
            return Err(ExpectationTuningError::OutOfRange {
                field: "overdue_gain",
            });
        }
        for (field, value) in [
            ("confirmation_direction", self.confirmation_direction),
            ("overdue_direction", self.overdue_direction),
            ("contradicted_direction", self.contradicted_direction),
        ] {
            if !(-1.0..=1.0).contains(&value) {
                return Err(ExpectationTuningError::OutOfRange { field });
            }
        }
        if self.overdue_full_scale.is_zero() {
            return Err(ExpectationTuningError::ZeroDuration {
                field: "overdue_full_scale",
            });
        }
        if self.pressure_half_life.is_zero() {
            return Err(ExpectationTuningError::ZeroDuration {
                field: "pressure_half_life",
            });
        }
        if self.max_entries_per_scope == 0 {
            return Err(ExpectationTuningError::ZeroCapacity {
                field: "max_entries_per_scope",
            });
        }
        if self.max_scopes == 0 {
            return Err(ExpectationTuningError::ZeroCapacity {
                field: "max_scopes",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ExpectationTuningError {
    #[error("expectation tuning `{field}` must be finite")]
    NonFinite { field: &'static str },
    #[error("expectation tuning `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
    #[error("expectation tuning `{field}` must be greater than zero")]
    ZeroDuration { field: &'static str },
    #[error("expectation tuning `{field}` must be greater than zero")]
    ZeroCapacity { field: &'static str },
}

/// 现实那一侧到底给来了什么。
///
/// 只记"差了多少"而不记"现实是什么"，事后谁也回答不了"她到底在等什么、等到了什么"——
/// 而那正是诊断面上最要紧的一格。三种情形互斥且穷尽：
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObservedReality {
    /// 现实里来了这条事件，它兑现了那条预期。
    Event {
        event_id: EventId,
        event_type: EventType,
    },
    /// 到点了，什么都没有来。这是"没发生"唯一诚实的说法。
    Nothing,
    /// 没有一条具体事件对上它：任务收尾时被判定的违背、或宿主显式判定的违背。
    ///
    /// 与 [`Self::Nothing`] 分开，因为"到点了没来"与"有东西否定了它、但否定它的
    /// 不是一条被我们看见的事件"是两件事；混成一种会让诊断面丢掉后者。
    Unattributed,
}

/// 这条误差与哪一次预测、哪一个动作相关。
///
/// 三个 id 在登记预期时就全都有了，只是过去在折算成误差时被丢掉；于是账本里一条
/// 误差是一段孤立的文字，既回不到"是哪一次预期错了"，也回不到"是哪一个动作错付了"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PredictionCorrelation {
    /// 被结算的那条预期。
    pub expectation_id: crate::ExpectationId,
    /// 当初登记它时归属的那个动作。
    pub action_id: crate::ActionId,
    /// 形成它的那一趟任务；重启后为 `None`（理由见 `Expectation::trace_root`）。
    pub trace_root: Option<EventId>,
}

/// 这一记误差属于哪个域。
///
/// 域不是"给误差分类好看"，它是**解释路由**：不同域的误差只许改各自范围内的东西——
/// 工具那一路只改这个工具与它所在领域的置信度，社交那一路才轮到情绪与关系。
/// 没有这一层，"一个工具超时"与"等的人没来"会长得一模一样。
///
/// 它是 [`crate::ExpectationSubject`] 的**投影**，不另存一份判断：subject 已经是
/// "这条预期关于什么"的唯一真相，再存一个独立的分类就会有第二种真相。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictionDomain {
    /// 某个工具的结果。
    Tool,
    /// 宿主声明的某一种事件（"等构建结果"）。
    Host,
    /// 她自己动作的去向（发出去了 / 被拒了 / 失败了）。
    Action,
    /// 某个人的行为：他回不回话、他说了什么。
    Social,
    /// Core 自己的事件类（心跳、维护、目标、提醒）。
    Internal,
    /// 其它（宿主自定义的模式）。
    Other,
}

impl PredictionDomain {
    /// 域的名字。它同时是校准账本里那一档**领域作用域**的键
    /// （`CalibrationScope::domain`），所以取值必须是稳定的标识符而不是给人看的句子。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Host => "host",
            Self::Action => "action",
            Self::Social => "social",
            Self::Internal => "internal",
            Self::Other => "other",
        }
    }

    /// 这个域的误差该不该动她的情绪。
    ///
    /// 只有社交那一支动：工具超时是工具的事，不是"她今天不顺"。过去所有误差都往
    /// 情绪上落，于是"叫的工具没回话"会把她的心情改掉——那正是要清掉的那种污染。
    #[must_use]
    pub const fn moves_affect(self) -> bool {
        matches!(self, Self::Social)
    }

    /// 这个域的误差该不该动她与某个人的关系。
    #[must_use]
    pub const fn moves_relation(self) -> bool {
        matches!(self, Self::Social)
    }

    /// 这个域的误差该不该进校准账本。
    ///
    /// 四个"有对应能力"的域才进：工具、宿主、动作、社交。`Internal` 不进——
    /// "我以为会有一次心跳"落空不说明她哪里不准；`Other` 也不进——宿主自定义的
    /// 模式没有可收窄的能力，记下去只会把自我评估稀释成一批无法归类的读数。
    #[must_use]
    pub const fn calibrates(self) -> bool {
        matches!(self, Self::Tool | Self::Host | Self::Action | Self::Social)
    }
}

impl From<&crate::ExpectationSubject> for PredictionDomain {
    fn from(subject: &crate::ExpectationSubject) -> Self {
        match subject {
            crate::ExpectationSubject::Tool { .. } => Self::Tool,
            crate::ExpectationSubject::HostEvent { .. } => Self::Host,
            crate::ExpectationSubject::Action { .. } => Self::Action,
            crate::ExpectationSubject::Message { .. } => Self::Social,
            crate::ExpectationSubject::Event { event_type } => Self::from_event_type(*event_type),
            crate::ExpectationSubject::Other { .. } => Self::Other,
        }
    }
}

impl PredictionDomain {
    /// 按事件类型分域。
    ///
    /// `EventType` 是一个粗粒度的期望模式（"我在等一条消息"），它可能真的是社交；
    /// 所以这里必须逐个看，不能一律当成 Core 内部事件。
    const fn from_event_type(event_type: EventType) -> Self {
        match event_type {
            EventType::MessageReceived | EventType::MessageSent => Self::Social,
            EventType::MessageCollisionDetected
            | EventType::InteractionCuesObserved
            | EventType::MessageInterpreted => Self::Social,
            EventType::ToolCompleted | EventType::ToolFailed => Self::Tool,
            EventType::ActionSucceeded | EventType::ActionFailed | EventType::ActionRejected => {
                Self::Action
            }
            EventType::HostDeclared => Self::Host,
            _ => Self::Internal,
        }
    }
}

/// 现实与预期之间的那一段差（也就是用户口中的"预测误差"）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictionError {
    /// 这一记误差属于哪个域（解释路由，见 [`PredictionDomain`]）。
    pub domain: PredictionDomain,
    /// 结局。
    pub outcome: ExpectationOutcome,
    /// 她原来对这个预期有多确定（登记时写下的 `confidence`）。
    pub confidence: f32,
    /// 这次差有多大，`0..=1`。确定性越高、迟到越久，越大。
    pub magnitude: f32,
    /// 方向：负 = 比预期差，正 = 比预期好，`-1..=1`。
    pub direction: f32,
    /// 它属于谁（会话 / 人 / 目标 / 全局）。
    pub scope: ExecutiveScope,
    /// 现实那一侧给了什么。
    pub observed: ObservedReality,
    /// 与哪一次预测、哪一个动作相关。
    pub correlation: PredictionCorrelation,
    /// 她是被什么打中的：一串稳定的、可落盘的结局标签（给人看的）。
    pub outcome_label: String,
    /// 同一条误差的**可路由**形态。
    ///
    /// `outcome_label` 是一句话，宿主拿它去路由只能靠匹配字符串；这个字段是
    /// 给机器看的。最要紧的一条路由见 [`ToolExpectationEvidence`]。
    pub subject: crate::ExpectationSubject,
    /// 到账时间。
    pub observed_at: DateTime<Utc>,
}

/// 一条"工具没有按预期收场"的证据，专门给世界模型吃。
///
/// # 为什么需要它
///
/// runtime 与世界模型在**预测同一件事**：每次工具调用，runtime 自动登记一条
/// `ToolCompleted { operation }` 预期（confidence 1.0、60 秒窗口），同时宿主的
/// 世界模型也 `record_prediction(...)` 猜同一个工具的结果。两边各记各的账，
/// 任何一边错了另一边都不知道——这就是用户图里
/// `World Model → Prediction → Prediction Error` 那一段断掉的地方。
///
/// 这个类型是那条通道的 Core 侧端点：runtime 已经在
/// [`crate::PlannerInput::prediction_errors`] 里给出了误差，宿主只要挑出
/// [`crate::ExpectationSubject::Tool`] 的那些、折成这个形状，就能喂给世界模型的校准。
/// **两套状态都留着**（一个关于世界规律、一个关于她的期待），只是不再互不相识。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolExpectationEvidence {
    /// 哪个工具。
    pub operation: String,
    /// 它没有按预期收场的方式。
    pub outcome: ExpectationOutcome,
    /// 这一次差了多少（`0..=1`）——世界模型要的校准强度就是它。
    pub magnitude: f32,
    pub observed_at: DateTime<Utc>,
}

/// 从一条预期误差里取出世界模型要的那一份；不是工具类的返回 `None`。
#[must_use]
pub fn tool_expectation_evidence(error: &PredictionError) -> Option<ToolExpectationEvidence> {
    let crate::ExpectationSubject::Tool { operation } = &error.subject else {
        return None;
    };
    Some(ToolExpectationEvidence {
        operation: operation.clone(),
        outcome: error.outcome,
        magnitude: error.magnitude,
        observed_at: error.observed_at,
    })
}
impl PredictionError {
    /// 从一条已结算的预期折出误差。`Pending` 与 `Cancelled` 折不出东西。
    ///
    /// `observed` 是**现实那一侧的事件**（结算时路过的那一条）。它只在那条预期
    /// 真的被一条事件兑现时才有值——`observe_expectations_resolved` 拿得到它，
    /// 而"到点了"与"任务收尾时判定"这两条路没有事件可给，于是如实记
    /// [`ObservedReality::Nothing`] / [`ObservedReality::Unattributed`]，
    /// 而不是编一个不存在的见证。
    ///
    /// `now` 在逾期那一支里还有第二个用途：它决定"迟到了多久"。一个早就
    /// 过期、直到三天后才有事件路过才被发现的预期，比一个刚刚过期的预期
    /// 更重——这正是"用户说今晚回来却消失三天"与"他晚了一小时"的区别。
    #[must_use]
    pub fn from_resolved(
        resolved: &ResolvedExpectation,
        observed: Option<&WorldEvent>,
        now: DateTime<Utc>,
        tuning: ExpectationTuning,
    ) -> Option<Self> {
        let outcome = ExpectationOutcome::from_status(resolved.status)?;
        let confidence = resolved.expectation.confidence.clamp(0.0, 1.0);
        let direction = match outcome {
            ExpectationOutcome::Withdrawn => return None,
            // 越确定的事情落空，误差越大；迟到越久，再放大一点。
            ExpectationOutcome::Overdue => tuning.overdue_direction,
            ExpectationOutcome::Contradicted => tuning.contradicted_direction,
            ExpectationOutcome::Confirmed => tuning.confirmation_direction,
        };
        let magnitude = match outcome {
            ExpectationOutcome::Withdrawn => return None,
            ExpectationOutcome::Confirmed => {
                (tuning.confirmation_floor * (1.0 - confidence)).clamp(0.0, 1.0)
            }
            ExpectationOutcome::Contradicted => confidence.clamp(0.0, 1.0),
            ExpectationOutcome::Overdue => {
                let lateness = resolved
                    .expectation
                    .expires_at
                    .map(|deadline| now.signed_duration_since(deadline))
                    .and_then(|overdue| overdue.to_std().ok())
                    .unwrap_or_default();
                let lateness_ratio = if tuning.overdue_full_scale.is_zero() {
                    0.0
                } else {
                    (lateness.as_secs_f32() / tuning.overdue_full_scale.as_secs_f32())
                        .clamp(0.0, 1.0)
                };
                let gain = 1.0 + tuning.overdue_gain * lateness_ratio;
                (confidence * gain).clamp(0.0, 1.0)
            }
        };
        // 零误差不是一次"打中"：被证实且她本来就没把握时，什么都不该被改变。
        if magnitude <= 0.0 {
            return None;
        }
        let subject = resolved.expectation.expected_event.subject();
        Some(Self {
            domain: PredictionDomain::from(&subject),
            outcome,
            confidence,
            magnitude,
            direction,
            scope: resolved.scope.clone(),
            observed: reality(outcome, observed),
            correlation: PredictionCorrelation {
                expectation_id: resolved.expectation.id,
                action_id: resolved.expectation.source_action_id,
                trace_root: resolved.expectation.trace_root(),
            },
            outcome_label: describe(&resolved.expectation.expected_event),
            subject,
            observed_at: now,
        })
    }

    /// 现在它还剩多少分量（逾期误差会随时间淡下去）。
    #[must_use]
    pub fn retention(&self, now: DateTime<Utc>, tuning: ExpectationTuning) -> f32 {
        let elapsed = now
            .signed_duration_since(self.observed_at)
            .to_std()
            .unwrap_or_default();
        crate::executive::plan::exponential_retention(
            elapsed,
            tuning.pressure_half_life.as_secs_f64(),
        ) as f32
    }

    /// 现在这一刻的残余压力：`magnitude * retention`。
    #[must_use]
    pub fn pressure(&self, now: DateTime<Utc>, tuning: ExpectationTuning) -> f32 {
        (self.magnitude * self.retention(now, tuning)).clamp(0.0, 1.0)
    }
}

/// 现实那一侧到底给来了什么。
///
/// 结算的三条路里只有一条手里有事件："事件路过"那一条。另外两条（到点了、
/// 任务收尾判定）都没有见证者，所以它们各得其所地记 `Nothing` 与 `Unattributed`。
fn reality(outcome: ExpectationOutcome, observed: Option<&WorldEvent>) -> ObservedReality {
    if let Some(event) = observed {
        return ObservedReality::Event {
            event_id: event.id(),
            event_type: event.kind().event_type(),
        };
    }
    match outcome {
        // 到点了什么也没来——这是"没发生"唯一诚实的说法。
        ExpectationOutcome::Overdue => ObservedReality::Nothing,
        // 有东西否定了它，但否定它的不是一条被我们看见的事件。
        ExpectationOutcome::Contradicted => ObservedReality::Unattributed,
        // 结构上只可能来自"事件路过"那一支（匹配到事件才会被判定为如期发生），
        // 所以走到这里是"预期被标成已兑现、却没留下兑现它的那条事件"。
        ExpectationOutcome::Confirmed | ExpectationOutcome::Withdrawn => {
            ObservedReality::Unattributed
        }
    }
}

fn describe(pattern: &crate::executive::ExpectedEventPattern) -> String {
    match pattern {
        crate::executive::ExpectedEventPattern::EventType(event_type) => {
            format!("{event_type:?}")
        }
        crate::executive::ExpectedEventPattern::HostEvent { kind } => kind.clone(),
        crate::executive::ExpectedEventPattern::MessageContains(needle) => {
            format!("消息里出现 {needle}")
        }
        crate::executive::ExpectedEventPattern::ToolCompleted { operation } => {
            format!("{operation} 成功")
        }
        crate::executive::ExpectedEventPattern::ToolFailed { operation } => {
            format!("{operation} 失败")
        }
        crate::executive::ExpectedEventPattern::ActionSucceeded { idempotency_key } => {
            format!("动作 {idempotency_key} 成功")
        }
        crate::executive::ExpectedEventPattern::Custom(value) => value.clone(),
    }
}

/// 尚未消退的预测误差账本。
///
/// 它存在的理由只有一个：**误差必须在预期被删掉之后继续存在**。预期一旦结算
/// 就从控制器里移除（那是配额管理，见 `ExecutiveController::observe_expectations_resolved`），
/// 而"她还在为那件事分神"要比预期本身活得久。
#[derive(Debug, Clone)]
pub struct ExpectationLedger {
    tuning: ExpectationTuning,
    entries: HashMap<ExecutiveScope, VecDeque<PredictionError>>,
    order: VecDeque<ExecutiveScope>,
}

impl Default for ExpectationLedger {
    fn default() -> Self {
        Self::new(ExpectationTuning::default())
    }
}

impl ExpectationLedger {
    #[must_use]
    pub fn new(tuning: ExpectationTuning) -> Self {
        Self {
            tuning,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    #[must_use]
    pub const fn tuning(&self) -> ExpectationTuning {
        self.tuning
    }

    /// 记下一次误差。同一作用域的旧条目超过上限时丢最旧的。
    pub fn record(&mut self, error: PredictionError) {
        let scope = error.scope.clone();
        if !self.entries.contains_key(&scope) {
            self.order.push_back(scope.clone());
            while self.order.len() > self.tuning.max_scopes {
                if let Some(expired) = self.order.pop_front() {
                    self.entries.remove(&expired);
                }
            }
        }
        let bucket = self.entries.entry(scope).or_default();
        while bucket.len() >= self.tuning.max_entries_per_scope {
            bucket.pop_front();
        }
        bucket.push_back(error);
    }

    /// 这个作用域此刻还剩多少未消化的意外，`0..=1`。
    ///
    /// 取的是"最重的那一条"，不是总和：两件都没发生不等于一件发生了两倍，
    /// 而取总和的账本会随着条目数单调增长，与"有界"自相矛盾。
    ///
    /// `Global` 作用域的误差对所有作用域都算数——"她今天一直不太顺"这种事
    /// 不该因为换了个人说话就消失。
    #[must_use]
    pub fn pressure_for(&self, scope: &ExecutiveScope, now: DateTime<Utc>) -> f32 {
        let mut pressure = self.pressure_of(scope, now);
        if !matches!(scope, ExecutiveScope::Global) {
            pressure = pressure.max(self.pressure_of(&ExecutiveScope::Global, now));
        }
        pressure
    }

    fn pressure_of(&self, scope: &ExecutiveScope, now: DateTime<Utc>) -> f32 {
        self.entries
            .get(scope)
            .map(|bucket| {
                bucket
                    .iter()
                    .map(|error| error.pressure(now, self.tuning))
                    .fold(0.0_f32, f32::max)
            })
            .unwrap_or(0.0)
    }

    /// 此刻还没消退的误差，最重的在前，最多 `limit` 条。
    #[must_use]
    pub fn salient(&self, now: DateTime<Utc>, limit: usize) -> Vec<PredictionError> {
        let mut errors = self
            .entries
            .values()
            .flat_map(|bucket| bucket.iter())
            .filter(|error| error.retention(now, self.tuning) > 0.0)
            .cloned()
            .collect::<Vec<_>>();
        // 先按预期 id 排一遍，再按压力**稳定**排序：并列时保留的就是 id 序。
        // 少了这一条，同分的几条谁进 `truncate(limit)` 由 `HashMap` 迭代序决定，
        // 而那个序每个实例都不同。（2026-09-18 第 5 项）
        errors.sort_by(|left, right| {
            left.correlation
                .expectation_id
                .cmp(&right.correlation.expectation_id)
        });
        errors.sort_by(|left, right| {
            right
                .pressure(now, self.tuning)
                .total_cmp(&left.pressure(now, self.tuning))
        });
        errors.truncate(limit);
        errors
    }

    /// 这个作用域此刻还没消退的误差，最重的在前，最多 `limit` 条。
    ///
    /// `Global` 作用域的误差对其他作用域同样可见——和 [`Self::pressure_for`]
    /// 同一条口径。
    #[must_use]
    pub fn salient_for(
        &self,
        scope: &ExecutiveScope,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Vec<PredictionError> {
        let mut errors = self
            .entries
            .iter()
            .filter(|(owner, _)| *owner == scope || matches!(owner, ExecutiveScope::Global))
            .flat_map(|(_, bucket)| bucket.iter())
            .filter(|error| error.retention(now, self.tuning) > 0.0)
            .cloned()
            .collect::<Vec<_>>();
        // 先按预期 id 排一遍，再按压力**稳定**排序：并列时保留的就是 id 序。
        // 少了这一条，同分的几条谁进 `truncate(limit)` 由 `HashMap` 迭代序决定，
        // 而那个序每个实例都不同。（2026-09-18 第 5 项）
        errors.sort_by(|left, right| {
            left.correlation
                .expectation_id
                .cmp(&right.correlation.expectation_id)
        });
        errors.sort_by(|left, right| {
            right
                .pressure(now, self.tuning)
                .total_cmp(&left.pressure(now, self.tuning))
        });
        errors.truncate(limit);
        errors
    }

    /// 丢掉一个作用域（数据擦除用）。
    pub fn forget_scope(&mut self, scope: &ExecutiveScope) -> bool {
        self.order.retain(|known| known != scope);
        self.entries.remove(scope).is_some()
    }

    /// 丢掉一批作用域，返回真的丢掉几个。
    ///
    /// 擦除要的是"请求里点到的范围**全部**消失"，所以这里收一批而不是让调用方
    /// 自己在循环里逐个调 [`Self::forget_scope`]：漏掉一个作用域不会报错，只会
    /// 让那个人的误差继续留在账本里影响她的下一轮判断——那是静默的隐私缺口。
    /// 收一批至少把"要清哪些"集中在一处，能被一条断言钉住。
    pub fn forget_scopes(&mut self, scopes: &[ExecutiveScope]) -> usize {
        scopes
            .iter()
            .filter(|scope| self.forget_scope(scope))
            .count()
    }

    /// 丢掉所有人的误差（全局数据擦除用）。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    #[must_use]
    pub fn tracked_scopes(&self) -> usize {
        self.entries.len()
    }
}

use thiserror::Error;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ActionId;
    use crate::executive::{Expectation, ExpectedEventPattern};

    fn resolved(
        status: ExpectationStatus,
        confidence: f32,
        expires_at: Option<DateTime<Utc>>,
    ) -> ResolvedExpectation {
        let mut expectation = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::EventType(crate::EventType::MessageReceived),
            confidence,
            expires_at,
        );
        expectation.status = status;
        ResolvedExpectation {
            expectation,
            status,
            scope: ExecutiveScope::Conversation {
                conversation_id: crate::ConversationId::new(),
            },
        }
    }

    /// 折一条误差：测试里绝大多数情形没有"兑现它的那条事件"可给，所以默认 `None`。
    /// 要钉住"现实到底是什么"的用例直接调 `PredictionError::from_resolved`。
    fn fold(
        resolved: &ResolvedExpectation,
        now: DateTime<Utc>,
        tuning: ExpectationTuning,
    ) -> Option<PredictionError> {
        PredictionError::from_resolved(resolved, None, now, tuning)
    }

    /// 一条入站消息事件——"现实"那一侧最常出现的见证者。
    fn a_message_event() -> WorldEvent {
        WorldEvent::message_received(
            crate::EventPriority::High,
            crate::perception::event::MessageReceivedEvent {
                message_id: crate::MessageId::new(),
                conversation_id: crate::ConversationId::new(),
                sender: crate::PersonId::new(),
                content: crate::perception::event::MessageContent::text("我回来了"),
                reply_to: None,
                timestamp: Utc::now(),
                conversation_kind: crate::identity::ConversationKind::Direct,
                addressed_to_agent: false,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        )
    }

    fn resolved_with(
        pattern: ExpectedEventPattern,
        status: ExpectationStatus,
    ) -> ResolvedExpectation {
        let mut expectation = Expectation::new(ActionId::new(), pattern, 0.6, None);
        expectation.status = status;
        ResolvedExpectation {
            expectation,
            status,
            scope: ExecutiveScope::Global,
        }
    }

    /// **域是 subject 的投影，不是第二份判断。**
    ///
    /// 这一条同时钉住"解释路由"的输入：`Tool` 与 `Social` 必须分开，否则
    /// "工具超时"与"等的人没来"会走进同一条解释，情绪也就被工具改了。
    #[test]
    fn the_domain_is_a_projection_of_the_subject() {
        let cases = [
            (
                ExpectedEventPattern::ToolCompleted {
                    operation: "web.search".to_owned(),
                },
                PredictionDomain::Tool,
            ),
            (
                ExpectedEventPattern::ToolFailed {
                    operation: "web.search".to_owned(),
                },
                PredictionDomain::Tool,
            ),
            (
                ExpectedEventPattern::EventType(crate::EventType::ToolCompleted),
                PredictionDomain::Tool,
            ),
            (
                ExpectedEventPattern::MessageContains("我回来了".to_owned()),
                PredictionDomain::Social,
            ),
            (
                ExpectedEventPattern::EventType(crate::EventType::MessageReceived),
                PredictionDomain::Social,
            ),
            (
                ExpectedEventPattern::EventType(crate::EventType::ActionRejected),
                PredictionDomain::Action,
            ),
            (
                ExpectedEventPattern::ActionSucceeded {
                    idempotency_key: "k".to_owned(),
                },
                PredictionDomain::Action,
            ),
            (
                ExpectedEventPattern::HostEvent {
                    kind: "build.done".to_owned(),
                },
                PredictionDomain::Host,
            ),
            (
                ExpectedEventPattern::EventType(crate::EventType::IdleTick),
                PredictionDomain::Internal,
            ),
            (
                ExpectedEventPattern::Custom("别的".to_owned()),
                PredictionDomain::Other,
            ),
        ];
        for (pattern, expected_domain) in cases {
            let error = fold(
                &resolved_with(pattern.clone(), ExpectationStatus::Expired),
                Utc::now(),
                ExpectationTuning::default(),
            )
            .expect("逾期是一条误差");
            assert_eq!(
                error.domain, expected_domain,
                "{pattern:?} 应该落在 {expected_domain:?}"
            );
            // 域就是 subject 的投影：两者必须永远一致。
            assert_eq!(error.domain, PredictionDomain::from(&error.subject));
        }
        // 只有社交那一支能动她的情绪与关系，别的域一个都不许。
        assert!(PredictionDomain::Social.moves_affect());
        assert!(PredictionDomain::Social.moves_relation());
        for domain in [
            PredictionDomain::Tool,
            PredictionDomain::Host,
            PredictionDomain::Action,
            PredictionDomain::Internal,
            PredictionDomain::Other,
        ] {
            assert!(!domain.moves_affect(), "{domain:?} 不该动情绪");
            assert!(!domain.moves_relation(), "{domain:?} 不该动关系");
        }
        assert!(!PredictionDomain::Other.calibrates());
        assert!(!PredictionDomain::Internal.calibrates());
        for domain in [
            PredictionDomain::Tool,
            PredictionDomain::Host,
            PredictionDomain::Action,
            PredictionDomain::Social,
        ] {
            assert!(domain.calibrates(), "{domain:?} 该进校准账本");
        }
    }

    /// 现实那一侧给了什么，必须如实记下来：有见证者就记那一条事件，
    /// 到点了没来就记"没来"，拿不出见证者的否定不许假装成"没来"。
    #[test]
    fn reality_says_what_actually_arrived() {
        let now = Utc::now();
        let tuning = ExpectationTuning::default();

        // 被一条真事件兑现：记下是哪一条。
        let event = a_message_event();
        let confirmed = PredictionError::from_resolved(
            &resolved_with(
                ExpectedEventPattern::MessageContains("我回来了".to_owned()),
                ExpectationStatus::Satisfied,
            ),
            Some(&event),
            now,
            tuning,
        )
        .expect("被证实也是一次（很弱的）误差");
        assert_eq!(confirmed.outcome, ExpectationOutcome::Confirmed);
        assert_eq!(
            confirmed.observed,
            ObservedReality::Event {
                event_id: event.id(),
                event_type: EventType::MessageReceived,
            }
        );

        // 到点了：没有见证者，如实说"什么都没有来"。
        let overdue = fold(
            &resolved(ExpectationStatus::Expired, 0.9, Some(now)),
            now,
            tuning,
        )
        .expect("逾期是一条误差");
        assert_eq!(overdue.observed, ObservedReality::Nothing);

        // 被否定但拿不出是哪条事件否定的（任务收尾判定走这条）。
        let violated = fold(
            &resolved(ExpectationStatus::Violated, 0.9, None),
            now,
            tuning,
        )
        .expect("被否定是一条误差");
        assert_eq!(violated.observed, ObservedReality::Unattributed);
    }

    /// 一条误差要能回到"是哪一次预期、哪一个动作、哪一趟任务"。
    #[test]
    fn a_prediction_error_carries_its_correlation() {
        let now = Utc::now();
        let action_id = ActionId::new();
        let trace_root = crate::EventId::new();
        let mut expectation = Expectation::new(
            action_id,
            ExpectedEventPattern::EventType(crate::EventType::MessageReceived),
            0.75,
            Some(now - chrono::Duration::minutes(1)),
        )
        .for_trace(trace_root);
        expectation.status = ExpectationStatus::Expired;
        let expectation_id = expectation.id;
        let resolved = ResolvedExpectation {
            expectation,
            status: ExpectationStatus::Expired,
            scope: ExecutiveScope::Global,
        };

        let error = fold(&resolved, now, ExpectationTuning::default()).expect("逾期是一条误差");

        assert_eq!(
            error.correlation,
            PredictionCorrelation {
                expectation_id,
                action_id,
                trace_root: Some(trace_root),
            }
        );
        // 台账上那句给人看的话与给机器看的 subject 是两样东西，各自都在。
        assert_eq!(error.outcome_label, "MessageReceived");
        assert!(matches!(
            error.subject,
            crate::ExpectationSubject::Event { .. }
        ));
    }

    /// 一个她确信的预期落空，误差必须接近她的确信程度。
    #[test]
    fn a_confident_prediction_that_never_happens_hurts() {
        let now = Utc::now();
        let error = fold(
            &resolved(ExpectationStatus::Expired, 0.9, Some(now)),
            now,
            ExpectationTuning::default(),
        )
        .expect("逾期是一条误差");
        assert_eq!(error.outcome, ExpectationOutcome::Overdue);
        assert!(error.magnitude >= 0.9, "magnitude={}", error.magnitude);
        assert!(error.direction < 0.0);
        assert_eq!(error.domain, PredictionDomain::Social);
        assert_eq!(error.observed, ObservedReality::Nothing);
    }

    /// **同一个落空，她当时越确定，更新越明显。**
    ///
    /// 这是要求里"高置信度预测失败应该比低置信度预测失败产生更明显的更新"的
    /// 落点，而且它**在三个下游都成立**——误差只算一次，往下的每一处都用它：
    /// 校准按幅度扣、情绪按幅度动、关系张力按幅度走。所以这条用例同时断言
    /// "把握进可靠度、差多少进幅度"，以及两处下游读数的次序。
    #[test]
    fn a_confident_miss_updates_more_than_a_hedged_one() {
        let now = Utc::now();
        let tuning = ExpectationTuning::default();
        let confident = fold(
            &resolved(ExpectationStatus::Expired, 0.9, Some(now)),
            now,
            tuning,
        )
        .expect("逾期是一条误差");
        let hedged = fold(
            &resolved(ExpectationStatus::Expired, 0.2, Some(now)),
            now,
            tuning,
        )
        .expect("逾期是一条误差");

        assert_eq!(confident.confidence, 0.9);
        assert_eq!(hedged.confidence, 0.2);
        assert!(
            confident.magnitude > hedged.magnitude,
            "越确定的落空误差越大：{} vs {}",
            confident.magnitude,
            hedged.magnitude
        );

        // 下游一：校准账本按幅度扣，扣得更多。
        // 两条独立账本：同一个作用域连着记两次，第二次的起点已经被第一次压低，
        // 那样比出来的差距不是"把握"造成的。
        let scope = crate::CalibrationScope::domain("social");
        let mut heavy_ledger = crate::CalibrationLedger::new(crate::CalibrationTuning::default());
        let mut light_ledger = crate::CalibrationLedger::new(crate::CalibrationTuning::default());
        let heavy = heavy_ledger
            .observe(
                scope.clone(),
                crate::CalibrationOutcome::Missed {
                    magnitude: confident.magnitude,
                },
                now,
            )
            .expect("heavy");
        let light = light_ledger
            .observe(
                scope,
                crate::CalibrationOutcome::Missed {
                    magnitude: hedged.magnitude,
                },
                now,
            )
            .expect("light");
        assert!(
            heavy.stored_confidence() < light.stored_confidence(),
            "确定的落空扣得更多：{} vs {}",
            heavy.stored_confidence(),
            light.stored_confidence()
        );
        assert_eq!(
            heavy.last_revision().and_then(|step| step.error()),
            Some(confident.magnitude),
            "痕迹里带着那次误差"
        );

        // 下游二：情绪按幅度动，确定的落空推得更远。
        let affect = crate::executive::plan::AffectState::default();
        let relation = crate::executive::plan::RelationState::new(crate::PersonId::new());
        let transition = crate::executive::plan::AffectTransition::default();
        let moved_by_confident = transition.evolve(
            affect,
            &[crate::executive::plan::AffectInfluence::PredictionMiss {
                error: &confident,
                relationship: Some(relation),
            }],
        );
        let moved_by_hedged = transition.evolve(
            affect,
            &[crate::executive::plan::AffectInfluence::PredictionMiss {
                error: &hedged,
                relationship: Some(relation),
            }],
        );
        assert!(
            (moved_by_confident.valence - affect.valence).abs()
                > (moved_by_hedged.valence - affect.valence).abs(),
            "确定的落空该把情绪推得更远：{} vs {}",
            moved_by_confident.valence,
            moved_by_hedged.valence
        );
    }

    /// **"消失三天"必须比"迟到一小时"更重。**
    #[test]
    fn lateness_makes_a_miss_heavier() {
        let now = Utc::now();
        let tuning = ExpectationTuning::default();
        let an_hour_late = fold(
            &resolved(
                ExpectationStatus::Expired,
                0.8,
                Some(now - chrono::Duration::hours(1)),
            ),
            now,
            tuning,
        )
        .expect("逾期");
        let three_days_late = fold(
            &resolved(
                ExpectationStatus::Expired,
                0.8,
                Some(now - chrono::Duration::days(3)),
            ),
            now,
            tuning,
        )
        .expect("逾期");
        assert!(
            three_days_late.magnitude > an_hour_late.magnitude,
            "三天 {} 应当重于一小时 {}",
            three_days_late.magnitude,
            an_hour_late.magnitude
        );
        assert!(three_days_late.magnitude <= 1.0, "误差必须有界");
    }

    /// 被证实是一次**很小**的误差，且方向为正——否则"预期校准"无从谈起。
    #[test]
    fn being_right_is_a_small_positive_error() {
        let now = Utc::now();
        let error = fold(
            &resolved(ExpectationStatus::Satisfied, 0.9, None),
            now,
            ExpectationTuning::default(),
        )
        .expect("被证实也是一条误差");
        assert_eq!(error.outcome, ExpectationOutcome::Confirmed);
        assert!(error.magnitude < 0.1, "确信的事成真不该是大误差");
        assert!(error.direction > 0.0);
    }

    /// 她自己撤回的预期不是现实给的意外：不进账本。
    #[test]
    fn a_withdrawn_expectation_is_not_a_prediction_error() {
        let now = Utc::now();
        assert!(
            fold(
                &resolved(ExpectationStatus::Cancelled, 0.9, None),
                now,
                ExpectationTuning::default()
            )
            .is_none()
        );
    }

    /// 误差会随时间淡下去，但不是瞬间归零。
    #[test]
    fn error_pressure_decays_without_snapping_to_zero() {
        let now = Utc::now();
        let tuning = ExpectationTuning::default();
        let mut ledger = ExpectationLedger::new(tuning);
        let scope = ExecutiveScope::Conversation {
            conversation_id: crate::ConversationId::new(),
        };
        let mut error = fold(
            &resolved(ExpectationStatus::Expired, 0.8, Some(now)),
            now,
            tuning,
        )
        .expect("逾期");
        error.scope = scope.clone();
        ledger.record(error);

        let fresh = ledger.pressure_for(&scope, now);
        let a_day = ledger.pressure_for(&scope, now + chrono::Duration::hours(24));
        let a_week = ledger.pressure_for(&scope, now + chrono::Duration::days(7));
        assert!(fresh > a_day, "一天后必须比刚发生时轻");
        assert!(a_day > 0.0, "一天后不该归零");
        assert!(a_week < a_day, "一周后更轻");
        assert!(a_week >= 0.0);
    }

    /// 全局误差对所有作用域都算数："她今天一直不太顺"不该因为换了个人说话就消失。
    #[test]
    fn a_global_miss_colours_every_scope() {
        let now = Utc::now();
        let tuning = ExpectationTuning::default();
        let mut ledger = ExpectationLedger::new(tuning);
        let error = fold(
            &resolved(ExpectationStatus::Violated, 0.7, None),
            now,
            tuning,
        )
        .expect("被否定");
        // `resolved` 造的是会话作用域，这里把它搬到全局。
        let mut global = error;
        global.scope = ExecutiveScope::Global;
        ledger.record(global);

        let person = ExecutiveScope::Person {
            person_id: crate::PersonId::new(),
        };
        assert!(ledger.pressure_for(&person, now) > 0.0);
    }

    /// 账本必须有界：条目数不能随事件数单调增长。
    #[test]
    fn the_ledger_is_bounded_in_entries_and_scopes() {
        let now = Utc::now();
        let tuning = ExpectationTuning {
            max_entries_per_scope: 2,
            max_scopes: 3,
            ..ExpectationTuning::default()
        };
        let mut ledger = ExpectationLedger::new(tuning);
        for _ in 0..10 {
            for index in 0..6 {
                let mut error = fold(
                    &resolved(ExpectationStatus::Expired, 0.5, Some(now)),
                    now,
                    tuning,
                )
                .expect("逾期");
                error.scope = ExecutiveScope::Conversation {
                    conversation_id: crate::ConversationId::new(),
                };
                let _ = index;
                ledger.record(error);
            }
        }
        assert!(ledger.tracked_scopes() <= 3, "{}", ledger.tracked_scopes());
    }

    /// **"工具没有按预期收场"必须能被机器认出来、并且只认工具那一类。**
    ///
    /// 这是世界模型那条通道的 Core 侧端点：runtime 已经在 `prediction_errors`
    /// 里给出了误差，宿主只要挑出工具类的喂给世界模型。没有这个字段，宿主只能
    /// 去匹配中文字符串。
    #[test]
    fn only_tool_misses_are_routed_to_the_world_model() {
        let now = Utc::now();
        let tuning = ExpectationTuning::default();

        let tool_miss = |operation: &str, status: ExpectationStatus| {
            let mut expectation = Expectation::new(
                ActionId::new(),
                ExpectedEventPattern::ToolCompleted {
                    operation: operation.to_owned(),
                },
                0.9,
                Some(now - chrono::Duration::minutes(1)),
            );
            expectation.status = status;
            fold(
                &ResolvedExpectation {
                    expectation,
                    status,
                    scope: ExecutiveScope::Global,
                },
                now,
                tuning,
            )
            .expect("一次工具落空是一条误差")
        };

        let overdue = tool_miss("web.search", ExpectationStatus::Expired);
        let evidence = tool_expectation_evidence(&overdue).expect("工具类误差必须可路由");
        assert_eq!(evidence.operation, "web.search");
        assert_eq!(evidence.outcome, ExpectationOutcome::Overdue);
        assert!(evidence.magnitude > 0.0);

        // 别的类别的预期**不会**被误喂给世界模型。
        let mut host_expectation = Expectation::new(
            ActionId::new(),
            ExpectedEventPattern::HostEvent {
                kind: "build.failed".to_owned(),
            },
            0.9,
            Some(now - chrono::Duration::minutes(1)),
        );
        host_expectation.status = ExpectationStatus::Expired;
        let host_miss = fold(
            &ResolvedExpectation {
                expectation: host_expectation,
                status: ExpectationStatus::Expired,
                scope: ExecutiveScope::Global,
            },
            now,
            tuning,
        )
        .expect("逾期是一条误差");
        assert!(
            tool_expectation_evidence(&host_miss).is_none(),
            "宿主事件不是工具结果，不该进世界模型的校准"
        );
        assert_eq!(
            host_miss.subject,
            crate::ExpectationSubject::HostEvent {
                kind: "build.failed".to_owned()
            }
        );
    }

    /// 可路由形态与"给人看的那句话"是两个字段，各管各的。
    #[test]
    fn the_routable_subject_is_not_the_human_label() {
        let now = Utc::now();
        let error = fold(
            &resolved(ExpectationStatus::Expired, 0.8, Some(now)),
            now,
            ExpectationTuning::default(),
        )
        .expect("逾期");
        assert!(!error.outcome_label.is_empty(), "给人看的那句话要在");
        assert_eq!(
            error.subject,
            crate::ExpectationSubject::Event {
                event_type: crate::EventType::MessageReceived
            },
            "给机器看的那一侧必须是结构化的"
        );
    }

    #[test]
    fn tuning_rejects_nonsense_instead_of_panicking() {
        assert!(
            ExpectationTuning {
                confirmation_floor: f32::NAN,
                ..ExpectationTuning::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ExpectationTuning {
                pressure_half_life: Duration::ZERO,
                ..ExpectationTuning::default()
            }
            .validate()
            .is_err()
        );
        assert!(ExpectationTuning::default().validate().is_ok());
    }

    /// **并列压力下，"最重的几条"必须可复现。**
    ///
    /// `salient` 是"排序后截断"：同分的几条谁进 `take(limit)`，在补上次级判据之前
    /// 由 `HashMap` 迭代序决定——而那个序**每个 `HashMap` 实例都不同**。所以这里建
    /// 12 次全新的账本（每次的种子都不一样），断言**每一轮**给出的都是该轮
    /// id 升序的前三条——也就是"并列时按 id 兜底"，而不是"碰巧这一轮的
    /// HashMap 序恰好如此"。
    ///
    /// 判据是"改错会红"：把 `salient` 里那次 id 预排序删掉，这条测试会在某一次
    /// 迭代上失败（单次约 50% 概率，12 次几乎必红）。旧测试测不到这一格。
    #[test]
    fn tied_prediction_errors_come_out_in_a_reproducible_order() {
        let now = Utc::now();
        let tuning = ExpectationTuning::default();
        for round in 0..12 {
            let mut ledger = ExpectationLedger::new(tuning);
            let mut all_ids = Vec::new();
            for _ in 0..6 {
                // 同一份置信度、同一个时刻 ⇒ 六条误差**压力完全相同**，只剩 id 可分。
                let resolved = resolved(ExpectationStatus::Violated, 0.8, None);
                all_ids.push(resolved.expectation.id);
                let error = fold(&resolved, now, tuning).expect("violated 折得出误差");
                ledger.record(error);
            }
            all_ids.sort();
            let got: Vec<_> = ledger
                .salient(now, 3)
                .iter()
                .map(|error| error.correlation.expectation_id)
                .collect();
            assert_eq!(
                got,
                all_ids[..3].to_vec(),
                "第 {round} 轮：并列时没有按 id 兜底，取前 3 由 HashMap 序决定了"
            );
        }
    }
}
