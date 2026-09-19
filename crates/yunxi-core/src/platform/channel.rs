//! Platform adapter boundary for Yunxi Core.
//!
//! A channel adapter is the only object a host needs to provide for visible
//! delivery. It combines the platform-neutral delivery resolver and action
//! port with a small capability descriptor. QQ, WeChat, a desktop client, or
//! a test host can implement the same trait without changing Core state or
//! planner code.

use crate::{
    ActionArbiter, ActionArbiterConfig, ActionPort, Admission, CognitiveRuntime,
    CognitiveTurnObserver, CoreServices, DeliveryResolver, EnvironmentCapabilities, ExecutionTimer,
    ModelBackend, PlannedProcessingOutcome, PlannerError, PlatformId, RuntimeConfig, SubmitError,
    WorldEvent,
};
use std::sync::Arc;

/// Host implementation of one external conversation channel.
pub trait ChannelAdapter: ActionPort + DeliveryResolver + Send + Sync {
    /// Stable lower-case channel name such as `qq` or `wechat`.
    fn platform_id(&self) -> PlatformId;

    /// Actions currently available on this channel. Core uses this snapshot
    /// to expose only actions the adapter can actually execute.
    fn capabilities(&self) -> EnvironmentCapabilities;

    /// Whether this host provides the execution timer Core's action budget
    /// needs.
    ///
    /// The default is [`ExecutionTimer::Undeclared`], and that is deliberate:
    /// a host that forgets to answer must **fail closed** (Core refuses a
    /// dispatch that asks for an execution budget) rather than receive an
    /// unbounded wait. A host that drives Core from a Tokio runtime declares
    /// [`ExecutionTimer::Declared`] here.
    fn execution_timer(&self) -> ExecutionTimer {
        ExecutionTimer::Undeclared
    }
}

/// A reusable Core host runner. It owns no platform types: adapters translate
/// normalized Core actions into concrete API calls at the ActionPort boundary.
pub struct CoreHost {
    ingress: crate::RuntimeIngress,
    runtime: CognitiveRuntime,
    arbiter: ActionArbiter,
    adapter: Arc<dyn ChannelAdapter>,
}

impl std::fmt::Debug for CoreHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CoreHost")
            .field("platform", &self.adapter.platform_id())
            .field("capabilities", &self.adapter.capabilities())
            .finish_non_exhaustive()
    }
}

impl CoreHost {
    /// Installs one model-backed runtime and one channel adapter. The
    /// resulting host can be embedded in a QQ, WeChat, desktop, or CLI event
    /// loop with identical Core behavior.
    pub fn new(
        config: RuntimeConfig,
        services: CoreServices,
        adapter: Arc<dyn ChannelAdapter>,
    ) -> Result<Self, crate::RuntimeConfigError> {
        let (ingress, runtime) = CognitiveRuntime::new_with_services(config, services)?;
        let arbiter = ActionArbiter::new(
            ActionArbiterConfig::default()
                .with_capabilities(adapter.capabilities())
                .with_execution_timer(adapter.execution_timer()),
        )
        .with_delivery_resolver(adapter.clone());
        Ok(Self {
            ingress,
            runtime,
            arbiter,
            adapter,
        })
    }

    /// Submit an event through Core's bounded ingress queue.
    pub async fn submit(&self, event: WorldEvent) -> Result<Admission, SubmitError> {
        self.ingress.submit(event).await
    }

    /// Process one already-normalized event, including planning, arbitration,
    /// delivery, and derived feedback events.
    pub async fn process_event(
        &mut self,
        event: WorldEvent,
    ) -> Result<PlannedProcessingOutcome, PlannerError> {
        self.runtime
            .process_event_with_planner_and_actions(event, &self.arbiter, self.adapter.as_ref())
            .await
    }

    /// Submits one event and drives Core's own host-agnostic loop until the
    /// queue is quiescent, reporting every turn to `observer`.
    ///
    /// This is the driver-backed counterpart of [`Self::process_event`], and
    /// it is what a host that needs turn reports (delivered replies, the
    /// planner's continuation directive, the autonomous-turn disposition)
    /// should call. Multi-round tool follow-ups, the host cancellation guard,
    /// and Core's disposition rules stay inside Core instead of being
    /// re-implemented by each adapter.
    ///
    /// Returns how many turns were driven.
    pub async fn process_event_observed(
        &mut self,
        event: WorldEvent,
        observer: &mut dyn CognitiveTurnObserver,
    ) -> Result<usize, SubmitError> {
        self.ingress.submit(event).await?;
        Ok(crate::platform::driver::drain(
            &mut self.runtime,
            &self.arbiter,
            self.adapter.as_ref(),
            observer,
        )
        .await)
    }

    /// Replaces the adapter's declared capability set inside Core.
    ///
    /// A host whose action surface changes at runtime updates its adapter and
    /// calls this so Core's admission check and the adapter keep one
    /// declaration. The arbiter's policy (ceiling, cooldown, limits) is
    /// preserved; admission bookkeeping is not, so call this while configuring
    /// the host rather than in the middle of a turn.
    pub fn set_capabilities(&mut self, capabilities: EnvironmentCapabilities) {
        let config = self
            .arbiter
            .config()
            .clone()
            .with_capabilities(capabilities);
        self.arbiter = ActionArbiter::new(config).with_delivery_resolver(self.adapter.clone());
    }

    /// Replaces the service container while keeping Core's in-flight state.
    pub fn install_services(&mut self, services: CoreServices) {
        self.runtime.install_services(services);
    }

    /// Drain the next queued event. Returns `None` after the ingress channel
    /// is closed and all pending tool follow-ups have been consumed.
    pub async fn process_next(&mut self) -> Option<Result<PlannedProcessingOutcome, PlannerError>> {
        self.runtime
            .process_next_with_planner_and_actions(&self.arbiter, self.adapter.as_ref())
            .await
    }

    #[must_use]
    pub fn platform_id(&self) -> PlatformId {
        self.adapter.platform_id()
    }

    #[must_use]
    pub fn capabilities(&self) -> EnvironmentCapabilities {
        self.adapter.capabilities()
    }

    #[must_use]
    pub fn adapter(&self) -> &Arc<dyn ChannelAdapter> {
        &self.adapter
    }

    #[must_use]
    pub fn runtime(&self) -> &CognitiveRuntime {
        &self.runtime
    }
}

/// Convenience constructor for callers that already hold an `Arc` model and
/// want Core to install the standard service container.
pub fn services_with_model(model: Arc<dyn ModelBackend>) -> CoreServices {
    CoreServices::new(model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ActionPortError, DeliveryResolutionError, DeliveryResolverFuture, ExpressionOutcome,
        MessageContent, PersonId,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Debug)]
    struct FakeAdapter;

    impl ActionPort for FakeAdapter {
        fn execute_expression<'a>(
            &'a self,
            action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            let conversation_id = action.conversation_id();
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("fake".to_owned()),
                    message_id: Some(crate::MessageId::new()),
                    conversation_id,
                }))
            })
        }
    }

    impl DeliveryResolver for FakeAdapter {
        fn resolve<'a>(&'a self, _person_id: PersonId) -> DeliveryResolverFuture<'a> {
            Box::pin(async {
                Err(DeliveryResolutionError::failed(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "fake has no reach-out route",
                )))
            })
        }
    }

    impl ChannelAdapter for FakeAdapter {
        fn platform_id(&self) -> PlatformId {
            PlatformId::new("fake").expect("valid platform")
        }

        fn capabilities(&self) -> EnvironmentCapabilities {
            EnvironmentCapabilities::empty()
                .with_action(crate::ActionDescriptor::new(crate::ActionCapability::Speak))
        }
    }

    #[test]
    fn adapter_boundary_exposes_platform_without_host_types() {
        let adapter = FakeAdapter;
        assert_eq!(adapter.platform_id().as_str(), "fake");
        assert!(
            adapter
                .capabilities()
                .supports(crate::ActionCapability::Speak, crate::ActionScope::Global)
        );
    }

    #[test]
    fn platform_id_rejects_host_specific_uppercase_names() {
        assert!(PlatformId::new("QQ").is_err());
    }

    /// 一个真的会数自己有没有被调用的适配器。
    ///
    /// `CoreHost` 是 Core 许诺的宿主接缝，但它长时间没有任何构造点与用例；
    /// 这个测试让接缝上的东西**真的被调用**（动作经适配器的 `ActionPort` 出去、
    /// 人目标表达查适配器的 `DeliveryResolver`），而不是只读代码断言类型存在。
    #[derive(Debug)]
    struct CountingAdapter {
        person_id: PersonId,
        route: crate::DeliveryRoute,
        resolutions: AtomicUsize,
        expressions: AtomicUsize,
    }

    impl ActionPort for CountingAdapter {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            self.expressions.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("counting-adapter".to_owned()),
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }
    }

    impl DeliveryResolver for CountingAdapter {
        fn resolve<'a>(&'a self, person_id: PersonId) -> DeliveryResolverFuture<'a> {
            self.resolutions.fetch_add(1, Ordering::SeqCst);
            let resolved = if person_id == self.person_id {
                Ok(self.route)
            } else {
                Err(DeliveryResolutionError::Unavailable { person_id })
            };
            Box::pin(async move { resolved })
        }
    }

    impl ChannelAdapter for CountingAdapter {
        fn platform_id(&self) -> PlatformId {
            PlatformId::new("counting").expect("valid platform")
        }

        fn capabilities(&self) -> EnvironmentCapabilities {
            EnvironmentCapabilities::new([crate::ActionDescriptor::new(
                crate::ActionCapability::Speak,
            )])
        }

        fn execution_timer(&self) -> ExecutionTimer {
            // The `#[tokio::test]` harness below is this fixture's host, and it
            // really does provide a reactor, so it declares the timer instead
            // of relying on the fail-closed default.
            ExecutionTimer::Declared
        }
    }

    /// 人目标表达：只有真的把适配器接上（含 delivery resolver）才走得通。
    #[derive(Debug)]
    struct ReachOutModel {
        person_id: PersonId,
    }

    impl ModelBackend for ReachOutModel {
        fn plan<'a>(&'a self, _input: &'a crate::PlannerInput) -> crate::ModelBackendFuture<'a> {
            Box::pin(async move {
                Ok(crate::DecisionPlan {
                    disposition: crate::DecisionDisposition::SpecialAction,
                    intents: vec![crate::CognitiveIntent::Speak {
                        target: crate::SpeakTarget::Person(self.person_id),
                        medium: crate::SpeakMedium::Message,
                        content: MessageContent::text("checking in"),
                        is_turn_output: false,
                        reply_to: None,
                        motive: Some(crate::ProactiveMotive::CheckIn),
                    }],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),
                    goal: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn core_host_drives_its_adapter_and_resolves_person_targets() {
        let person_id = PersonId::new();
        let conversation_id = crate::ConversationId::new();
        let adapter = Arc::new(CountingAdapter {
            person_id,
            route: crate::DeliveryRoute::new(conversation_id, crate::ConversationKind::Direct),
            resolutions: AtomicUsize::new(0),
            expressions: AtomicUsize::new(0),
        });
        let model: Arc<dyn ModelBackend> = Arc::new(ReachOutModel { person_id });
        let mut host = CoreHost::new(
            RuntimeConfig::default(),
            CoreServices::new(model),
            adapter.clone(),
        )
        .expect("valid host");
        assert_eq!(host.platform_id().as_str(), "counting");
        let event = WorldEvent::new(
            chrono::Utc::now(),
            crate::EventScope::Person { person_id },
            crate::EventPriority::High,
            crate::WorldEventKind::HostDeclared(
                crate::HostDeclaredEvent::new(
                    "contact.requested",
                    crate::AttentionDisposition::Attend,
                    "check in with this person",
                )
                .expect("valid host event"),
            ),
        );

        let outcome = host.process_event(event).await.expect("planned turn");
        assert!(matches!(outcome, PlannedProcessingOutcome::Planned { .. }));
        assert_eq!(
            adapter.resolutions.load(Ordering::SeqCst),
            1,
            "a person-targeted speak must go through the adapter's delivery resolver"
        );
        assert_eq!(
            adapter.expressions.load(Ordering::SeqCst),
            1,
            "the action must reach the same adapter's action port"
        );
    }

    #[allow(dead_code)]
    fn _send_message_is_a_core_value() {
        let _ = MessageContent::text("hello");
        let _ = ActionPortError::new("unused", false);
    }
}
