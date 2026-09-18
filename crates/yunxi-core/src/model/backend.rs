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
use std::future::Future;
use std::pin::Pin;
use thiserror::Error;

pub type ModelBackendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<PlannerOutput, ModelBackendError>> + Send + 'a>>;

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
