//! Minimal Strong -> Intrinsic -> Reflex selection.

use super::{CognitiveCapabilitySnapshot, CognitiveTier};
use crate::executive::plan::PlannerInput;
use crate::model::{
    ModelBackend, ModelBackendError, ModelBackendFuture, ModelExecution, ModelResponse,
    ModelResponseFuture,
};
use crate::perception::event::{AttachmentKind, WorldEventKind};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelFallbackPolicy {
    pub strong_to_intrinsic: bool,
    /// Total attempts for one turn. V3 intentionally caps this at two.
    pub max_model_attempts: u8,
}

impl Default for ModelFallbackPolicy {
    fn default() -> Self {
        Self {
            strong_to_intrinsic: true,
            max_model_attempts: 2,
        }
    }
}

impl ModelFallbackPolicy {
    pub fn validate(self) -> Result<(), &'static str> {
        if !(1..=2).contains(&self.max_model_attempts) {
            return Err("max_model_attempts must be within 1..=2");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSelection {
    Strong,
    Intrinsic,
    Reflex,
}

impl ModelSelection {
    #[must_use]
    pub const fn tier(self) -> CognitiveTier {
        match self {
            Self::Strong => CognitiveTier::Standard,
            Self::Intrinsic => CognitiveTier::Intrinsic,
            Self::Reflex => CognitiveTier::Reflex,
        }
    }
}

#[derive(Debug, Default)]
pub struct CognitiveStackMetrics {
    pub strong_calls: AtomicU64,
    pub intrinsic_calls: AtomicU64,
    pub fallback_count: AtomicU64,
    pub reflex_selections: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CognitiveStackMetricsSnapshot {
    pub strong_calls: u64,
    pub intrinsic_calls: u64,
    pub fallback_count: u64,
    pub reflex_selections: u64,
}

impl CognitiveStackMetrics {
    #[must_use]
    pub fn snapshot(&self) -> CognitiveStackMetricsSnapshot {
        CognitiveStackMetricsSnapshot {
            strong_calls: self.strong_calls.load(Ordering::Relaxed),
            intrinsic_calls: self.intrinsic_calls.load(Ordering::Relaxed),
            fallback_count: self.fallback_count.load(Ordering::Relaxed),
            reflex_selections: self.reflex_selections.load(Ordering::Relaxed),
        }
    }
}

/// A thin composite backend. It never retries a successful Strong call and
/// never loops back from Intrinsic to Strong.
pub struct CognitiveModelStack {
    pub intrinsic: Arc<dyn ModelBackend>,
    pub strong: Option<Arc<dyn ModelBackend>>,
    pub policy: ModelFallbackPolicy,
    metrics: Arc<CognitiveStackMetrics>,
}

impl std::fmt::Debug for CognitiveModelStack {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CognitiveModelStack")
            .field("has_strong", &self.strong.is_some())
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl CognitiveModelStack {
    pub fn new(
        intrinsic: Arc<dyn ModelBackend>,
        strong: Option<Arc<dyn ModelBackend>>,
        policy: ModelFallbackPolicy,
    ) -> Result<Self, &'static str> {
        policy.validate()?;
        Ok(Self {
            intrinsic,
            strong,
            policy,
            metrics: Arc::new(CognitiveStackMetrics::default()),
        })
    }

    #[must_use]
    pub fn metrics(&self) -> Arc<CognitiveStackMetrics> {
        Arc::clone(&self.metrics)
    }

    #[must_use]
    pub fn select(&self, input: &PlannerInput) -> ModelSelection {
        let preferred = input.executive.cognitive_capability.preferred_tier;
        if input.executive.version == 0 {
            // PlannerInput predates ExecutiveSnapshot. Preserve the old
            // backend-presence behavior for those callers; a versioned
            // snapshot below is the authoritative capability contract.
            if preferred.is_strong() && self.strong.is_some() {
                ModelSelection::Strong
            } else if preferred != CognitiveTier::Reflex {
                ModelSelection::Intrinsic
            } else {
                ModelSelection::Reflex
            }
        } else {
            let mut capability = input.executive.cognitive_capability.clone();
            // The composite backend knows whether a Strong implementation was
            // actually installed. Do not let a stale persisted bit create a
            // Strong selection that cannot be executed.
            capability.strong_available &= self.strong.is_some();
            Self::select_from_capability(&capability, input_requires_vision(input))
        }
    }

    /// Select a tier from a versioned, host-independent capability snapshot.
    /// This is also used by host adapters whose invocation path must retain
    /// platform-specific ticket and delivery context.
    #[must_use]
    pub fn select_from_capability(
        capability: &CognitiveCapabilitySnapshot,
        requires_vision: bool,
    ) -> ModelSelection {
        let intrinsic_available = intrinsic_can_serve(capability, requires_vision);
        if capability.preferred_tier.is_strong() && capability.strong_available {
            ModelSelection::Strong
        } else if capability.preferred_tier != CognitiveTier::Reflex && intrinsic_available {
            ModelSelection::Intrinsic
        } else {
            ModelSelection::Reflex
        }
    }

    /// 选定一档并执行，**连同执行来源一起返回**。
    ///
    /// 归因落在这里而不是上层：只有这一层知道它把这次调用派给了谁，
    /// 也只有这一层知道本体是在强档失败之后接手的。子后端自己报告的来源
    /// 优先（它可能比本层知道得更多，例如本体模型版本）；它若说不出，
    /// 就用这里确知的派发事实补上。
    pub async fn complete_with_selection(
        &self,
        input: &PlannerInput,
    ) -> Result<ModelResponse, ModelBackendError> {
        match self.select(input) {
            ModelSelection::Strong => {
                self.metrics.strong_calls.fetch_add(1, Ordering::Relaxed);
                let strong = self.strong.as_ref().expect("selection checked presence");
                match strong.complete_attributed(input).await {
                    Ok(response) => Ok(ModelResponse {
                        execution: response.execution.or(ModelExecution::Strong),
                        ..response
                    }),
                    Err(error)
                        if self.policy.strong_to_intrinsic
                            && self.policy.max_model_attempts >= 2
                            && is_retryable(&error)
                            && intrinsic_can_serve_for_input(input) =>
                    {
                        self.metrics.fallback_count.fetch_add(1, Ordering::Relaxed);
                        self.metrics.intrinsic_calls.fetch_add(1, Ordering::Relaxed);
                        self.intrinsic_response(input, true).await
                    }
                    Err(error) => Err(error),
                }
            }
            ModelSelection::Intrinsic => {
                // 复检必须用**和 `select` 同一份**能力快照：`select` 会把
                // `strong_available` 按"强档是否真的装了"掩掉，这里若直接用原始
                // 快照，一个过期的 strong 位就会让复检判成 Strong ≠ Intrinsic，
                // 于是 Intrinsic 永远不被调用、每次 complete 都 Unavailable
                // （与上面那句注释说的正好相反）。
                if input.executive.version > 0 {
                    let mut capability = input.executive.cognitive_capability.clone();
                    capability.strong_available &= self.strong.is_some();
                    if Self::select_from_capability(&capability, input_requires_vision(input))
                        != ModelSelection::Intrinsic
                    {
                        // A capability transition can happen between input
                        // construction and invocation. Never call an Intrinsic
                        // backend after the versioned snapshot says it cannot
                        // serve this request.
                        self.metrics
                            .reflex_selections
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(ModelBackendError::Unavailable);
                    }
                }
                self.metrics.intrinsic_calls.fetch_add(1, Ordering::Relaxed);
                self.intrinsic_response(input, false).await
            }
            ModelSelection::Reflex => {
                self.metrics
                    .reflex_selections
                    .fetch_add(1, Ordering::Relaxed);
                Err(ModelBackendError::Unavailable)
            }
        }
    }

    /// 调本体后端，并把"确实是本体答的"补进它自己的来源报告。
    async fn intrinsic_response(
        &self,
        input: &PlannerInput,
        fallback_used: bool,
    ) -> Result<ModelResponse, ModelBackendError> {
        let response = self.intrinsic.complete_attributed(input).await?;
        // 版本从子后端拿；它说不出时退回能力快照里**已安装**的那一份——
        // 那是引擎的属性，不是"我打算走哪一档"的意图。
        let installed = input
            .executive
            .cognitive_capability
            .intrinsic_version
            .clone();
        let known = ModelExecution::intrinsic(
            fallback_used,
            response
                .execution
                .intrinsic_version()
                .cloned()
                .or(installed),
        );
        let execution = response.execution.or(known);
        let execution = if fallback_used {
            execution.mark_fallback()
        } else {
            execution
        };
        Ok(ModelResponse {
            plan: response.plan,
            execution,
        })
    }
}

fn intrinsic_can_serve(capability: &CognitiveCapabilitySnapshot, requires_vision: bool) -> bool {
    capability.intrinsic_health.can_serve()
        && capability.text_available
        && (!requires_vision || capability.vision_available)
}

fn intrinsic_can_serve_for_input(input: &PlannerInput) -> bool {
    if input.executive.version == 0 {
        // Legacy PlannerInput values predate the capability snapshot. Their
        // injected Intrinsic backend is the only availability signal they
        // have, so retain the v1 fallback contract for those callers.
        true
    } else {
        intrinsic_can_serve(
            &input.executive.cognitive_capability,
            input_requires_vision(input),
        )
    }
}

fn input_requires_vision(input: &PlannerInput) -> bool {
    matches!(
        input.event.kind(),
        WorldEventKind::MessageReceived(message)
            if message
                .content
                .attachments()
                .iter()
                .any(|attachment| attachment.kind() == AttachmentKind::Image)
    )
}

impl ModelBackend for CognitiveModelStack {
    fn complete<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
        Box::pin(async move {
            self.complete_with_selection(input)
                .await
                .map(|response| response.plan)
        })
    }

    fn complete_attributed<'a>(&'a self, input: &'a PlannerInput) -> ModelResponseFuture<'a> {
        Box::pin(self.complete_with_selection(input))
    }

    /// **转发给两个后端。** 复合后端不转发的话，trait 的默认空实现会把这条通知
    /// 吃掉——第一道门的反事实读数就又变成"机制存在、但没有生产者"，
    /// 而那正是 §9.68 量出来的那一格。谁想读谁读：默认实现都不做事，
    /// 所以转发本身不改变任何既有行为。
    fn note_gate_blocked_turn(&self, input: &PlannerInput) {
        self.intrinsic.note_gate_blocked_turn(input);
        if let Some(strong) = self.strong.as_ref() {
            strong.note_gate_blocked_turn(input);
        }
    }
}

fn is_retryable(error: &ModelBackendError) -> bool {
    matches!(
        error,
        ModelBackendError::Unavailable
            | ModelBackendError::Failed {
                retryable: true,
                ..
            }
    )
}
