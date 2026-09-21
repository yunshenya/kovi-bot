//! 模型能力端口（Model Port）——**Core 与"语言/语义能力"之间的唯一边界**。
//!
//! # 为什么它单独一个模块，而不是留在 `planner.rs` 里
//!
//! 这三样东西（trait + future + error）以前和 `Planner` 挤在同一个文件里，于是
//! "**模型能力是什么**"与"**怎么把模型的回答变成一次决策**"成了同一件事。它们
//! 其实是两个问题、两个变化原因：
//!
//! ```text
//! Planner ──需要语言/语义能力──▶ ModelBackend ──▶ plugins/model ──▶ LLM
//!    │                                │
//!    │ 规划逻辑、输出校验              │ 能力契约（谁来实现、能返回什么、坏了算什么）
//!    └── 换规划策略改这里              └── 换模型/换宿主改这里
//! ```
//!
//! 换一个宿主不该动 `Planner`；换一个规划策略不该动端口。所以端口归 `model/`
//! （与 `IntrinsicModelBackend`、`CognitiveModelStack` 这些实现放在一起），
//! 规划逻辑留在 `planner/`。
//!
//! # 已知取舍：模块级存在一条双向引用
//!
//! 端口的签名要提到 [`crate::executive::plan::PlannerInput`] 与 [`crate::executive::plan::PlannerOutput`]
//! （受限快照进、声明式决策出），而 `Planner` 又要持有 `Arc<dyn ModelBackend>`：
//! 于是 `model` 与 `planner` 互相引用。Rust 在 crate 内部允许这样，而且**概念上
//! 仍是单向的**——"规划需要一个模型端口"，反过来不成立。
//!
//! 要消掉这条双向引用，只有一条路：把请求/应答契约（`PlannerInput` /
//! `DecisionPlan` 及其兄弟，约 890 行）也搬进 `model/`。那等于让 `model` 变成
//! 全 core 的词汇中心（runtime / executive / mind 都在用 `StateUpdateProposal`、
//! `DecisionDisposition`），代价大于收益。**2026-09-18 明确选择接受这条双向引用。**

use crate::executive::plan::{PlannerInput, PlannerOutput};
use crate::model::{CognitiveTier, IntrinsicModelVersion};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use thiserror::Error;

pub type ModelBackendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<PlannerOutput, ModelBackendError>> + Send + 'a>>;

/// 带执行来源的模型应答。
pub type ModelResponseFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ModelResponse, ModelBackendError>> + Send + 'a>>;

/// 计划本身回答"决定做什么"，`execution` 回答"这是谁做的"。
///
/// 两者必须一起返回。只在计划里回一条文字、让上层拿**调用前**的能力快照去猜
/// 实际模型，会把"我打算走强档"记成"强档答了"：强档失败、本体接手的那一轮
/// 于是被账本写成 `Standard / fallback_used=false / version=None`，
/// 污染后续的模型评估与训练样本归因。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub plan: PlannerOutput,
    pub execution: ModelExecution,
}

/// **这一轮的计划实际由谁产生。**
///
/// 只能由真的分发了这次调用的那一层报告，不能由上层从调用前的意图推断。
/// [`Self::Unattributed`] 是一个如实的不确定：宿主中继、测试替身说不出执行
/// 来源时用它，上层**不得**把它折算成某一档。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelExecution {
    /// 宿主的强档模型。
    Strong,
    /// Core 的本体模型。`fallback_used` 表示强档先失败过。
    Intrinsic {
        fallback_used: bool,
        version: Option<IntrinsicModelVersion>,
    },
    /// Core 自己的确定性兜底：这一轮没有任何模型参与。
    Reflex,
    /// 这个后端不报告执行来源。
    Unattributed,
}

impl ModelExecution {
    #[must_use]
    pub const fn intrinsic(fallback_used: bool, version: Option<IntrinsicModelVersion>) -> Self {
        Self::Intrinsic {
            fallback_used,
            version,
        }
    }

    /// 执行档位；`None` 表示这一轮没有可归因的模型。
    #[must_use]
    pub const fn tier(&self) -> Option<CognitiveTier> {
        match self {
            Self::Strong => Some(CognitiveTier::Standard),
            Self::Intrinsic { .. } => Some(CognitiveTier::Intrinsic),
            Self::Reflex => Some(CognitiveTier::Reflex),
            Self::Unattributed => None,
        }
    }

    #[must_use]
    pub const fn fallback_used(&self) -> bool {
        matches!(
            self,
            Self::Intrinsic {
                fallback_used: true,
                ..
            }
        )
    }

    #[must_use]
    pub fn intrinsic_version(&self) -> Option<&IntrinsicModelVersion> {
        match self {
            Self::Intrinsic { version, .. } => version.as_ref(),
            _ => None,
        }
    }

    /// 用已知来源替换未知来源；已知来源不被覆盖。
    ///
    /// 复合后端拿它把"我把它派给了本体"这条自己确知的事实，补到子后端
    /// 说不出执行来源的应答上。
    #[must_use]
    pub fn or(self, known: Self) -> Self {
        match self {
            Self::Unattributed => known,
            attributed => attributed,
        }
    }

    /// 把"这次是降级来的"标上；不改变来源与版本。
    #[must_use]
    pub fn mark_fallback(self) -> Self {
        match self {
            Self::Intrinsic { version, .. } => Self::Intrinsic {
                fallback_used: true,
                version,
            },
            other => other,
        }
    }
}

/// Platform-neutral model boundary.  An implementation may use a local
/// model, a remote service, or a deterministic policy engine.  It receives
/// typed Core data and returns a declarative plan only.
pub trait ModelBackend: Send + Sync {
    /// Produces one declarative plan.  Backends that use a different
    /// vocabulary can implement [`Self::complete`] instead; the default
    /// methods keep both names available without coupling Core to a vendor.
    fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
        Box::pin(async { Err(ModelBackendError::Unavailable) })
    }

    fn complete<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
        self.plan(input)
    }

    /// **这一轮被注意力判据挡下了**——规划器压根没跑，模型没被叫起来。
    ///
    /// 只报告**事实**：这一条事件本来有机会产生可见回复（
    /// [`EventType::may_produce_a_visible_reply`](crate::EventType::may_produce_a_visible_reply)），
    /// 而判定只让它被旁观。至于要不要据此问一句"她本来会不会开口"、要不要留一条
    /// 反事实读数，是**后端的事**：有模型的后端会问（那是一次额外的、只记录不投递的
    /// 调用，见 plugins/model 的 `decision_shadow_ask`），确定性后端什么都不做。
    ///
    /// # 为什么由 Core 报告，而不是后端自己去数
    ///
    /// 门有十几处，而"哪一轮被挡下"这个事实只有 Core 知道；反过来，调用模型这件事
    /// **只有后端能做**（Core 是平台中立的，不调模型、不落库）。所以这里切一刀：
    /// Core 报事实，后端决定读不读。§9.68 量的那一格（第一道门挡下 751 条事件、
    /// 权重那一侧一条读数都没有）正是缺了这一刀。
    ///
    /// 默认实现是**空操作**：不实现它的后端行为完全不变。
    fn note_gate_blocked_turn(&self, _input: &PlannerInput) {}

    /// 计划 + 执行来源。决策账本用这一条，不用 [`Self::complete`]。
    ///
    /// 默认实现把结果标成 [`ModelExecution::Unattributed`]：一个后端如果不知道
    /// 该报告什么，就**如实说不确定**，而不是让上层拿调用前的意图当执行事实。
    /// 复合后端（[`super::CognitiveModelStack`]）与本体后端会覆盖它。
    fn complete_attributed<'a>(&'a self, input: &'a PlannerInput) -> ModelResponseFuture<'a> {
        let future = self.complete(input);
        Box::pin(async move {
            future.await.map(|plan| ModelResponse {
                plan,
                execution: ModelExecution::Unattributed,
            })
        })
    }
}

/// 模型端口坏了，还是它说了非法的话——**两件事必须分得开**。
///
/// 它们后续的处置完全不同：`Unavailable`/`Failed` 是"这次没拿到话"，
/// 而 `InvalidPlan` 是"拿到了但不能用"，后者进的是校验与遥测那一侧。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelBackendError {
    #[error("model backend is unavailable")]
    Unavailable,
    #[error("model backend returned an invalid plan: {reason}")]
    InvalidPlan { reason: String },
    #[error("model backend failed: {message}")]
    Failed { message: String, retryable: bool },
}

impl ModelBackendError {
    #[must_use]
    pub fn failed(message: impl Into<String>, retryable: bool) -> Self {
        Self::Failed {
            message: message.into(),
            retryable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ModelBackend, ModelBackendError, ModelBackendFuture};
    use crate::executive::plan::{PlannerInput, PlannerStateSnapshot};

    /// 默认实现是 **fail-closed**：没实现 `plan` 的后端回 `Unavailable`，
    /// 而不是悄悄回一个空计划——空计划会被下游当成"她决定不说话"。
    #[tokio::test]
    async fn a_backend_without_plan_fails_closed() {
        struct Bare;
        impl ModelBackend for Bare {}

        let input = PlannerInput::new(
            crate::perception::event::WorldEvent::new(
                chrono::Utc::now(),
                crate::EventScope::Global,
                crate::EventPriority::High,
                crate::WorldEventKind::IdleTick,
            ),
            PlannerStateSnapshot::empty(),
        );
        let future: ModelBackendFuture<'_> = Bare.plan(&input);
        assert_eq!(future.await, Err(ModelBackendError::Unavailable));
    }
}
