//! A small platform-neutral host for exercising `yunxi-core`.
//!
//! The fake model turns text into Core intents and its fake environment
//! records admitted message actions. Optional host-owned JSON state supplies
//! the durable Core ports without adding filesystem concerns to `yunxi-core`.
//! The executable therefore remains independent from Kovi and QQ.
//!
//! The host reaches Core through the same seam every other adapter uses: one
//! [`ChannelAdapter`] (this host's action port + delivery resolver + capability
//! declaration) installed into a [`CoreHost`]. Core drives the loop, and the
//! host only keeps the bookkeeping Core cannot do (identity, journal, lifecycle
//! snapshot, autonomous scheduling).

mod journal;
mod state;

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
pub use journal::{CliJournal, JournalError, JournalRecord, MAX_JOURNAL_INPUT_BYTES};
use serde::{Deserialize, Serialize};
pub use state::{
    CliCoreState, CliStateError, CliStateStats, MAX_CLI_MEMORIES, MAX_CLI_MEMORIES_PER_SCOPE,
    MAX_CLI_OPEN_LOOPS, MAX_CLI_OPEN_LOOPS_PER_OWNER, MAX_CLI_PEOPLE, MAX_CLI_STATE_BYTES,
};
use yunxi_core::{
    ActAction, ActOutcome, ActPortFuture, ActionCapability, ActionDescriptor, ActionOutcome,
    ActionPort, ActionPortError, ActionRejection, ActionResult, AutonomousConversationTickEvent,
    AutonomousTurnDisposition, AutonomyPolicy, ChannelAdapter, CognitiveTurnObserver,
    ConversationId, ConversationKind, ConversationLifecycle, ConversationLifecycleError,
    ConversationTurnDirective, CoreHost, CoreServices, DecisionDisposition, DecisionPlan,
    DeliveryResolutionError, DeliveryResolver, DeliveryResolverFuture, DeliveryRoute, EffectScope,
    EnvironmentCapabilities, EventPriority, EventScope, ExecutionTimer, ExpressionOutcome,
    ExpressionPortFuture, MemoryStore, MessageContent, ModelBackend as CoreModelBackend,
    OpenLoopDraft, OpenLoopKind, OpenLoopStore, Owner, PersonId, PlannerError, PlannerInput,
    PlatformId, ProposedAction, RuntimeConfig, SpeakAction, StateUpdateProposal, TurnReport,
    WorldEvent, WorldEventKind,
};

/// Input marker used for autonomous turns in the optional CLI journal.
pub const AUTONOMOUS_TICK_INPUT: &str = "[autonomous tick]";
const AUTONOMOUS_RETRY_BACKOFF: ChronoDuration = ChronoDuration::seconds(1);

/// Deterministic model used by the standalone demo and acceptance tests.
///
/// Its reactive replies carry **no** `ConversationDirective`: core reads a
/// missing directive as `Wait`, so the host answers and then waits for the
/// human instead of scheduling another autonomous turn. Use
/// [`ContinueAfterReplyModel`] when the scenario needs the model to ask for a
/// continuation explicitly.
#[derive(Debug, Clone, Copy, Default)]
pub struct FakeModel;

impl CoreModelBackend for FakeModel {
    fn plan<'a>(&'a self, input: &'a PlannerInput) -> yunxi_core::ModelBackendFuture<'a> {
        Box::pin(async move {
            if let WorldEventKind::AutonomousConversationTick(_) = input.event.kind() {
                let Some(conversation_id) = input.event.scope().conversation_id() else {
                    return Ok(DecisionPlan::silent());
                };
                let conversation = input.state.conversation.as_ref();
                let tick_count = conversation
                    .map(|conversation| {
                        conversation
                            .recent_events
                            .iter()
                            .filter(|event| {
                                event.event_type
                                    == yunxi_core::EventType::AutonomousConversationTick
                            })
                            .count()
                    })
                    .unwrap_or_default();
                let previous_user_message = conversation.and_then(|conversation| {
                    conversation
                        .recent_events
                        .iter()
                        .rev()
                        .find(|event| event.event_type == yunxi_core::EventType::MessageReceived)
                        .and_then(|event| event.text.clone())
                });
                let (text, directive) = if tick_count <= 1 {
                    let text = previous_user_message.map_or_else(
                        || "I had another thought while we were quiet.".to_owned(),
                        |previous| format!("I kept thinking about that: {previous}"),
                    );
                    (text, ConversationTurnDirective::Continue)
                } else {
                    (
                        "That is enough of a thought for now; I will pause here.".to_owned(),
                        ConversationTurnDirective::End,
                    )
                };
                return Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![yunxi_core::CognitiveIntent::reply(
                        conversation_id,
                        MessageContent::text(text),
                    )],
                    state_updates: vec![StateUpdateProposal::ConversationDirective {
                        conversation_id,
                        directive,
                    }],

                    expectations: Vec::new(),

                    goal: None,
                });
            }
            let Some(WorldEventKind::MessageReceived(message)) = Some(input.event.kind()) else {
                return Ok(DecisionPlan::silent());
            };
            if message.content.as_text().eq_ignore_ascii_case("/noop") {
                return Ok(DecisionPlan::silent());
            }

            let prior_memories = input
                .memories
                .iter()
                .filter(|memory| memory.occurred_at() < message.timestamp)
                .count();
            let relation_before = input.relation;
            let mut relation =
                relation_before.unwrap_or_else(|| yunxi_core::RelationState::new(message.sender));
            relation.familiarity = (relation.familiarity + 0.05).clamp(-1.0, 1.0);
            relation.comfort = (relation.comfort + 0.02).clamp(-1.0, 1.0);
            let mut affect = input.affect;
            affect.arousal = (affect.arousal + 0.01).clamp(-1.0, 1.0);
            affect.social_energy = (affect.social_energy - 0.01).clamp(0.0, 1.0);
            affect.curiosity = (affect.curiosity + 0.01).clamp(0.0, 1.0);
            let state_updates = vec![
                StateUpdateProposal::Affect(affect),
                StateUpdateProposal::Relation(relation),
            ];

            let context = if prior_memories == 0
                && input.open_loops.is_empty()
                && relation_before.is_none()
            {
                String::new()
            } else {
                format!(
                    " [context: {prior_memories} memories, {} open loops, familiarity {:.2}, energy {:.2}]",
                    input.open_loops.len(),
                    relation_before.map_or(0.0, |state| state.familiarity),
                    input.affect.social_energy,
                )
            };

            let text = message.content.as_text();
            if let Some(summary) = text.strip_prefix("/todo ").map(str::trim)
                && !summary.is_empty()
            {
                let draft = OpenLoopDraft::new(
                    Owner::Conversation(message.conversation_id),
                    OpenLoopKind::FollowUp,
                    summary,
                )
                .map_err(|error| yunxi_core::ModelBackendError::InvalidPlan {
                    reason: error.to_string(),
                })?;
                return Ok(DecisionPlan {
                    disposition: DecisionDisposition::SpecialAction,
                    intents: vec![yunxi_core::CognitiveIntent::reply(
                        message.conversation_id,
                        MessageContent::text(format!("Yunxi noted: {summary}{context}")),
                    )],
                    // 未结之事是 Core 自己的状态，走状态更新通道——它不是动作，
                    // 也不需要宿主替她记账。
                    state_updates: {
                        let mut updates = state_updates;
                        updates.push(yunxi_core::StateUpdateProposal::CreateOpenLoop { draft });
                        updates
                    },

                    expectations: Vec::new(),

                    goal: None,
                });
            }

            if text.eq_ignore_ascii_case("/done") {
                let intents = vec![yunxi_core::CognitiveIntent::reply(
                    message.conversation_id,
                    MessageContent::text(if input.open_loops.is_empty() {
                        format!("Yunxi found no open item.{context}")
                    } else {
                        format!("Yunxi closed the next open item.{context}")
                    }),
                )];
                let mut state_updates = state_updates;
                if let Some(item) = input.open_loops.first() {
                    state_updates.push(yunxi_core::StateUpdateProposal::ResolveOpenLoop {
                        open_loop_id: item.id(),
                    });
                }
                return Ok(DecisionPlan {
                    disposition: DecisionDisposition::SpecialAction,
                    intents,
                    state_updates,

                    expectations: Vec::new(),

                    goal: None,
                });
            }

            Ok(DecisionPlan {
                disposition: DecisionDisposition::Reply,
                intents: vec![yunxi_core::CognitiveIntent::reply(
                    message.conversation_id,
                    MessageContent::text(format!("Yunxi heard: {text}{context}")),
                )],
                state_updates,

                expectations: Vec::new(),

                goal: None,
            })
        })
    }
}

/// [`FakeModel`] plus an **explicit** request to keep talking.
///
/// The distinction is the whole point of core's contract: a plan without a
/// `ConversationDirective` means `Wait`, so a host must not manufacture a
/// continuation. A model that wants one has to say so, which is what this
/// fixture does — it is what the standalone demo runs, and what the acceptance
/// tests use when they need the autonomous loop to be reachable.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContinueAfterReplyModel;

impl CoreModelBackend for ContinueAfterReplyModel {
    fn plan<'a>(&'a self, input: &'a PlannerInput) -> yunxi_core::ModelBackendFuture<'a> {
        Box::pin(async move {
            let WorldEventKind::MessageReceived(message) = input.event.kind() else {
                return FakeModel.plan(input).await;
            };
            let mut plan = FakeModel.plan(input).await?;
            if !matches!(plan.disposition, DecisionDisposition::Silent) {
                plan.state_updates
                    .push(StateUpdateProposal::ConversationDirective {
                        conversation_id: message.conversation_id,
                        directive: ConversationTurnDirective::Continue,
                    });
            }
            Ok(plan)
        })
    }
}

/// An in-memory environment that records every action delivered by Core.
#[derive(Debug, Default)]
pub struct FakeEnvironment {
    deliveries: Mutex<Vec<ProposedAction>>,
}

impl FakeEnvironment {
    #[must_use]
    pub fn deliveries(&self) -> Vec<ProposedAction> {
        self.deliveries
            .lock()
            .expect("fake environment lock poisoned")
            .clone()
    }
}

impl ActionPort for FakeEnvironment {
    fn execute_expression<'a>(
        &'a self,
        action: &'a yunxi_core::SpeakAction,
    ) -> yunxi_core::ExpressionPortFuture<'a> {
        let action = action.clone();
        Box::pin(async move {
            let mut deliveries = self
                .deliveries
                .lock()
                .expect("fake environment lock poisoned");
            let sequence = deliveries.len() + 1;
            let conversation_id = action.conversation_id();
            deliveries.push(ProposedAction::Speak(action));
            Ok(yunxi_core::PortAnswer::Outcome(
                ExpressionOutcome::Delivered {
                    external_reference: Some(format!("fake-delivery-{sequence}")),
                    message_id: Some(yunxi_core::MessageId::new()),
                    conversation_id,
                },
            ))
        })
    }
}

/// The CLI host's Core channel adapter.
///
/// This is the object Core reaches the host through: the action port delivers
/// the host's own messages, the delivery resolver answers which conversation a
/// person is currently reachable at, and the capability snapshot is the
/// declaration Core's admission check reads. The call counters exist so a test
/// can show the seam is really on the path, not merely implemented.
pub struct CliChannelAdapter<E> {
    environment: Arc<E>,
    identity: Mutex<CliRoute>,
    capabilities: Mutex<EnvironmentCapabilities>,
    capabilities_reads: AtomicUsize,
    resolutions: AtomicUsize,
    expressions: AtomicUsize,
    acts: AtomicUsize,
}

impl<E> fmt::Debug for CliChannelAdapter<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CliChannelAdapter")
            .field("platform", &"cli")
            .field("capabilities_reads", &self.capabilities_reads)
            .field("resolutions", &self.resolutions)
            .field("expressions", &self.expressions)
            .field("acts", &self.acts)
            .finish_non_exhaustive()
    }
}

/// Where this host's one person is currently reachable.
#[derive(Debug, Clone, Copy)]
struct CliRoute {
    person_id: PersonId,
    route: DeliveryRoute,
}

impl<E> CliChannelAdapter<E> {
    fn new(environment: Arc<E>, person_id: PersonId, conversation_id: ConversationId) -> Self {
        Self {
            environment,
            identity: Mutex::new(CliRoute {
                person_id,
                route: DeliveryRoute::new(conversation_id, ConversationKind::Direct),
            }),
            capabilities: Mutex::new(EnvironmentCapabilities::empty()),
            capabilities_reads: AtomicUsize::new(0),
            resolutions: AtomicUsize::new(0),
            expressions: AtomicUsize::new(0),
            acts: AtomicUsize::new(0),
        }
    }

    /// Follows the persistent snapshot's stable identity after a restart.
    fn set_identity(&self, person_id: PersonId, conversation_id: ConversationId) {
        *self
            .identity
            .lock()
            .expect("CLI channel identity lock poisoned") = CliRoute {
            person_id,
            route: DeliveryRoute::new(conversation_id, ConversationKind::Direct),
        };
    }

    fn declare(&self, descriptor: ActionDescriptor) {
        let mut capabilities = self
            .capabilities
            .lock()
            .expect("CLI capability lock poisoned");
        if !capabilities.actions.contains(&descriptor) {
            capabilities.actions.push(descriptor);
        }
    }

    /// How many times Core has read this adapter's capability declaration.
    #[must_use]
    pub fn capability_reads(&self) -> usize {
        self.capabilities_reads.load(Ordering::SeqCst)
    }

    /// How many person reach-outs Core has asked this adapter to resolve.
    #[must_use]
    pub fn resolution_calls(&self) -> usize {
        self.resolutions.load(Ordering::SeqCst)
    }

    /// How many 表达 Core has dispatched through this adapter.
    #[must_use]
    pub fn expression_calls(&self) -> usize {
        self.expressions.load(Ordering::SeqCst)
    }

    /// How many 作为 Core has dispatched through this adapter.
    #[must_use]
    pub fn act_calls(&self) -> usize {
        self.acts.load(Ordering::SeqCst)
    }
}

impl<E> ActionPort for CliChannelAdapter<E>
where
    E: ActionPort,
{
    fn execute_expression<'a>(&'a self, action: &'a SpeakAction) -> ExpressionPortFuture<'a> {
        self.expressions.fetch_add(1, Ordering::SeqCst);
        self.environment.execute_expression(action)
    }

    fn execute_act<'a>(&'a self, action: &'a ActAction) -> ActPortFuture<'a> {
        self.acts.fetch_add(1, Ordering::SeqCst);
        self.environment.execute_act(action)
    }
}

impl<E> DeliveryResolver for CliChannelAdapter<E>
where
    E: ActionPort,
{
    fn resolve<'a>(&'a self, person_id: PersonId) -> DeliveryResolverFuture<'a> {
        self.resolutions.fetch_add(1, Ordering::SeqCst);
        // The CLI has exactly one conversation and one participant, so anything
        // else is honestly unavailable rather than silently routed to it.
        let identity = *self
            .identity
            .lock()
            .expect("CLI channel identity lock poisoned");
        let resolved = if person_id == identity.person_id {
            Ok(identity.route)
        } else {
            Err(DeliveryResolutionError::Unavailable { person_id })
        };
        Box::pin(async move { resolved })
    }
}

impl<E> ChannelAdapter for CliChannelAdapter<E>
where
    E: ActionPort,
{
    fn platform_id(&self) -> PlatformId {
        PlatformId::new("cli").expect("`cli` is a valid platform id")
    }

    fn capabilities(&self) -> EnvironmentCapabilities {
        self.capabilities_reads.fetch_add(1, Ordering::SeqCst);
        self.capabilities
            .lock()
            .expect("CLI capability lock poisoned")
            .clone()
    }

    fn execution_timer(&self) -> ExecutionTimer {
        // This host drives Core on a real (single-threaded) Tokio runtime — see
        // `CliExecutor`. Declaring it here is what keeps Core's action-execution
        // budget armed for this host instead of being refused.
        ExecutionTimer::Declared
    }
}

/// The CLI host's Tokio reactor, built on first use.
///
/// Core enforces its action-execution budget with Tokio's timer (the Mind
/// snapshot budget already had the same requirement), so this host drives Core
/// on a real single-threaded Tokio runtime instead of a hand-rolled spin loop.
/// That is what makes it an ordinary host: the same seam and the same timeout
/// promise as every other adapter. Lazy so a host driven only through the async
/// entry points never builds one.
#[derive(Debug, Default)]
struct CliExecutor {
    runtime: OnceLock<tokio::runtime::Runtime>,
}

impl CliExecutor {
    fn block_on<F>(&self, future: F) -> F::Output
    where
        F: Future,
    {
        self.runtime
            .get_or_init(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .expect("CLI Tokio runtime must build")
            })
            .block_on(future)
    }
}

/// The outcome shown by the CLI host after Core arbitration and delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostResponse {
    Empty,
    Noop,
    Delivered {
        message: String,
        external_reference: Option<String>,
    },
    Deferred {
        message: String,
        reason: String,
    },
}

#[derive(Debug)]
pub enum CliError {
    Planner(PlannerError),
    Rejected(ActionRejection),
    Port(ActionPortError),
    Journal(JournalError),
    State(CliStateError),
    Autonomy(ConversationLifecycleError),
    Runtime(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Planner(error) => write!(formatter, "planner error: {error}"),
            Self::Rejected(error) => write!(formatter, "action rejected: {error}"),
            Self::Port(error) => write!(formatter, "action port failed: {error}"),
            Self::Journal(error) => write!(formatter, "journal error: {error}"),
            Self::State(error) => write!(formatter, "state error: {error}"),
            Self::Autonomy(error) => write!(formatter, "autonomy error: {error}"),
            Self::Runtime(error) => write!(formatter, "runtime error: {error}"),
        }
    }
}

impl std::error::Error for CliError {}

/// A minimal host that connects a model decision to Core's action boundary.
pub struct CliHost<M, E> {
    model: Arc<M>,
    environment: Arc<E>,
    adapter: Arc<CliChannelAdapter<E>>,
    core_host: tokio::sync::Mutex<CoreHost>,
    executor: CliExecutor,
    person_id: PersonId,
    conversation_id: ConversationId,
    journal: Option<Arc<CliJournal>>,
    core_state: Arc<CliCoreState>,
    autonomy_policy: AutonomyPolicy,
    lifecycle: Mutex<ConversationLifecycle>,
    autonomy_retry_after: Mutex<Option<DateTime<Utc>>>,
    turn_gate: tokio::sync::Mutex<()>,
}

impl<M, E> fmt::Debug for CliHost<M, E>
where
    M: fmt::Debug,
    E: fmt::Debug,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CliHost")
            .field("model", &self.model)
            .field("environment", &self.environment)
            .field("adapter", &self.adapter)
            .field("person_id", &self.person_id)
            .field("conversation_id", &self.conversation_id)
            .field("autonomy_policy", &self.autonomy_policy)
            .field("journal", &self.journal)
            .field("core_state", &self.core_state.path())
            .finish_non_exhaustive()
    }
}

impl<M, E> CliHost<M, E>
where
    M: CoreModelBackend + 'static,
    E: ActionPort + 'static,
{
    #[must_use]
    pub fn new(model: M, environment: E, conversation_id: ConversationId) -> Self {
        let model = Arc::new(model);
        let environment = Arc::new(environment);
        let person_id = PersonId::new();
        let core_state = Arc::new(CliCoreState::in_memory_for(person_id, conversation_id));
        let adapter = Arc::new(CliChannelAdapter::new(
            Arc::clone(&environment),
            person_id,
            conversation_id,
        ));
        adapter.declare(ActionDescriptor::new(ActionCapability::Speak));
        // Every host seam concern lives on the adapter: Core's runtime, the
        // action port it dispatches through, the delivery resolver it asks
        // about people, and the capability set it admits against.
        let core_host = CoreHost::new(
            RuntimeConfig::default(),
            core_services(&model, &core_state),
            adapter.clone(),
        )
        .expect("default CLI runtime configuration must be valid");
        let autonomy_policy = AutonomyPolicy::default();
        let lifecycle = ConversationLifecycle::new(conversation_id, ConversationKind::Direct)
            .expect("default CLI autonomy policy must be valid");
        Self {
            model,
            environment,
            adapter,
            core_host: tokio::sync::Mutex::new(core_host),
            executor: CliExecutor::default(),
            person_id,
            conversation_id,
            journal: None,
            core_state,
            autonomy_policy,
            lifecycle: Mutex::new(lifecycle),
            autonomy_retry_after: Mutex::new(None),
            turn_gate: tokio::sync::Mutex::new(()),
        }
    }

    /// Replaces the ephemeral stores with a shared persistent CLI snapshot.
    /// The snapshot's stable person and conversation IDs become this host's
    /// local identity so all scopes continue to hydrate after a restart.
    #[must_use]
    pub fn with_core_state(mut self, core_state: Arc<CliCoreState>) -> Self {
        self.person_id = core_state.person_id();
        self.conversation_id = core_state.conversation_id();
        self.adapter
            .set_identity(self.person_id, self.conversation_id);
        self.core_host
            .get_mut()
            .install_services(core_services(&self.model, &core_state));
        let lifecycle = ConversationLifecycle::new(self.conversation_id, ConversationKind::Direct)
            .expect("default CLI autonomy policy must be valid");
        *self
            .lifecycle
            .get_mut()
            .expect("owned CLI lifecycle lock cannot be poisoned") = lifecycle;
        *self
            .autonomy_retry_after
            .get_mut()
            .expect("owned CLI autonomy retry lock cannot be poisoned") = None;
        self.core_state = core_state;
        self
    }

    /// Declares an additional Core action capability for this host.
    ///
    /// Core's arbiter refuses any action the host has not declared, so a model
    /// that asks for a tool gets nowhere until the host advertises the
    /// capability. This is also how a host exercises the driver's tool
    /// follow-up path without changing the default demo surface.
    #[must_use]
    pub fn with_action_capability(mut self, capability: ActionCapability) -> Self {
        self.adapter.declare(ActionDescriptor::new(capability));
        self.publish_capabilities();
        self
    }

    /// Pushes the adapter's current declaration into Core's admission check.
    fn publish_capabilities(&mut self) {
        let capabilities = self.adapter.capabilities();
        self.core_host.get_mut().set_capabilities(capabilities);
    }

    /// Declares one tool this host exposes, and how far its effects reach.
    ///
    /// Core refuses a tool the host has not declared, so a model that asks for
    /// one gets a rejection rather than reaching the environment.
    #[must_use]
    pub fn with_tool(
        mut self,
        name: impl Into<String>,
        effect: EffectScope,
        may_carry_foreign_text: bool,
    ) -> Self {
        self.adapter
            .declare(ActionDescriptor::new(ActionCapability::Act));
        self.adapter
            .declare(ActionDescriptor::tool(name, effect, may_carry_foreign_text));
        self.publish_capabilities();
        self
    }

    /// Enables an optional durable write-ahead journal for this host.
    #[must_use]
    pub fn with_journal(mut self, journal: Arc<CliJournal>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Replaces the default idle and cooldown windows used by the standalone
    /// autonomous conversation loop. This is primarily useful for deterministic
    /// host tests; production-like callers should keep the defaults.
    pub fn try_with_autonomy_policy(mut self, policy: AutonomyPolicy) -> Result<Self, CliError> {
        policy.validate().map_err(CliError::Autonomy)?;
        self.autonomy_policy = policy;
        Ok(self)
    }

    /// Returns a copy of the current host autonomy policy.
    #[must_use]
    pub const fn autonomy_policy(&self) -> AutonomyPolicy {
        self.autonomy_policy
    }

    /// Returns the serializable lifecycle snapshot used by the scheduler.
    pub fn lifecycle(&self) -> Result<ConversationLifecycle, CliError> {
        self.lifecycle
            .lock()
            .map_err(|_| CliError::Runtime("autonomy lifecycle lock poisoned".to_owned()))
            .map(|lifecycle| lifecycle.clone())
    }

    /// Returns the configured journal, if this host was built with one.
    #[must_use]
    pub fn journal(&self) -> Option<&CliJournal> {
        self.journal.as_deref()
    }

    #[must_use]
    pub const fn conversation_id(&self) -> ConversationId {
        self.conversation_id
    }

    #[must_use]
    pub const fn person_id(&self) -> PersonId {
        self.person_id
    }

    #[must_use]
    pub fn core_state(&self) -> &CliCoreState {
        &self.core_state
    }

    #[must_use]
    pub fn model(&self) -> &M {
        &self.model
    }

    #[must_use]
    pub fn environment(&self) -> &E {
        &self.environment
    }

    /// The host's Core channel adapter: its platform identity, its live
    /// capability declaration, and the call counters that show Core really
    /// reaches this host through it.
    #[must_use]
    pub fn adapter(&self) -> &CliChannelAdapter<E> {
        &self.adapter
    }

    /// Processes one line of user input through model, intent, arbiter, and
    /// environment boundaries.
    pub fn process_line(&self, input: &str) -> Result<HostResponse, CliError> {
        self.executor
            .block_on(self.process_line_at_async(input, Utc::now()))
    }

    /// Async variant of [`Self::process_line`].
    pub async fn process_line_async(&self, input: &str) -> Result<HostResponse, CliError> {
        self.process_line_at_async(input, Utc::now()).await
    }

    /// Deterministic-clock variant of [`Self::process_line`]. Hosts and tests
    /// can use this to advance the lifecycle without sleeping.
    pub fn process_line_at(
        &self,
        input: &str,
        occurred_at: DateTime<Utc>,
    ) -> Result<HostResponse, CliError> {
        self.executor
            .block_on(self.process_line_at_async(input, occurred_at))
    }

    /// Async variant of [`Self::process_line_at`].
    ///
    /// This is the host's real entry point: the caller supplies the runtime
    /// (which is also what arms Core's action-execution budget), and the sync
    /// wrappers above drive it on the host's own single-threaded Tokio runtime.
    pub async fn process_line_at_async(
        &self,
        input: &str,
        occurred_at: DateTime<Utc>,
    ) -> Result<HostResponse, CliError> {
        let _turn_guard = self.turn_gate.lock().await;
        let input = input.trim();
        if input.is_empty() {
            return Ok(HostResponse::Empty);
        }

        {
            let mut lifecycle = self
                .lifecycle
                .lock()
                .map_err(|_| CliError::Runtime("autonomy lifecycle lock poisoned".to_owned()))?;
            lifecycle
                .observe_inbound(ConversationKind::Direct, self.person_id, occurred_at)
                .map_err(CliError::Autonomy)?;
        }
        *self
            .autonomy_retry_after
            .lock()
            .map_err(|_| CliError::Runtime("CLI autonomy retry lock poisoned".to_owned()))? = None;

        let journal = self.journal.clone();
        let journal_sequence = journal
            .as_deref()
            .map(|journal| {
                journal
                    .start(self.conversation_id, input)
                    .map_err(CliError::Journal)
            })
            .transpose()?;

        let event = WorldEvent::message_received(
            EventPriority::High,
            yunxi_core::MessageReceivedEvent {
                message_id: yunxi_core::MessageId::new(),
                conversation_id: self.conversation_id,
                sender: self.person_id,
                content: MessageContent::text(input),
                reply_to: None,
                timestamp: occurred_at,
                conversation_kind: ConversationKind::Direct,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: true,
                visible_reply_allowed: true,
            },
        );
        if let Err(error) =
            self.core_state
                .remember_message(self.conversation_id, input, occurred_at)
        {
            return finish_journal(
                journal.as_deref(),
                journal_sequence,
                Err(CliError::State(error)),
            );
        }
        let result = match self.run_event(event).await {
            Ok((report, response)) => {
                if response_is_delivered(&response) {
                    self.record_reactive_outbound(occurred_at, &report)
                        .map(|()| response)
                } else {
                    Ok(response)
                }
            }
            Err(error) => Err(error),
        };

        finish_journal(journal.as_deref(), journal_sequence, result)
    }

    /// Runs one due autonomous conversation turn, if the lifecycle says the
    /// conversation is idle and its continuation cooldown has elapsed.
    pub fn process_autonomous_tick(&self) -> Result<Option<HostResponse>, CliError> {
        self.executor
            .block_on(self.process_autonomous_tick_at_async(Utc::now()))
    }

    /// Deterministic-clock variant used by hosts and acceptance tests.
    /// Returning `None` means no turn was due; `Some(Noop)` means a due turn
    /// was claimed but the planner elected not to speak.
    pub fn process_autonomous_tick_at(
        &self,
        occurred_at: DateTime<Utc>,
    ) -> Result<Option<HostResponse>, CliError> {
        self.executor
            .block_on(self.process_autonomous_tick_at_async(occurred_at))
    }

    /// Async variant of [`Self::process_autonomous_tick_at`].
    pub async fn process_autonomous_tick_at_async(
        &self,
        occurred_at: DateTime<Utc>,
    ) -> Result<Option<HostResponse>, CliError> {
        let _turn_guard = self.turn_gate.lock().await;
        if self
            .autonomy_retry_after
            .lock()
            .map_err(|_| CliError::Runtime("CLI autonomy retry lock poisoned".to_owned()))?
            .is_some_and(|retry_after| occurred_at < retry_after)
        {
            return Ok(None);
        }
        let claimed = {
            let mut lifecycle = self
                .lifecycle
                .lock()
                .map_err(|_| CliError::Runtime("autonomy lifecycle lock poisoned".to_owned()))?;
            lifecycle
                .claim_autonomous(occurred_at, self.autonomy_policy)
                .map_err(CliError::Autonomy)?
        };
        if !claimed {
            return Ok(None);
        }

        let journal = self.journal.clone();
        let journal_sequence = match journal.as_deref() {
            Some(journal) => match journal.start(self.conversation_id, AUTONOMOUS_TICK_INPUT) {
                Ok(sequence) => Some(sequence),
                Err(error) => {
                    self.release_autonomous_claim_for_retry(occurred_at)?;
                    return Err(CliError::Journal(error));
                }
            },
            None => None,
        };
        let event = WorldEvent::new(
            occurred_at,
            EventScope::Conversation {
                conversation_id: self.conversation_id,
            },
            EventPriority::High,
            WorldEventKind::AutonomousConversationTick(AutonomousConversationTickEvent {
                conversation_kind: Some(ConversationKind::Direct),
                person_id: Some(self.person_id),
                claim_token: None,
                ..Default::default()
            }),
        );
        let host_result = match self.run_event(event).await {
            Ok((report, response)) => {
                // Core classified the turn: it decided whether the claim may be
                // retried and, if not, what continuation this turn earned. A
                // silent turn is a valid decision to pause, so a missing
                // directive never becomes an implicit Continue.
                match report.autonomous {
                    Some(AutonomousTurnDisposition::Retry) => {
                        self.release_autonomous_claim_for_retry(occurred_at)?;
                        return Ok(Some(response));
                    }
                    Some(AutonomousTurnDisposition::Finish {
                        delivered,
                        directive,
                    }) => {
                        self.finish_autonomous_claim(occurred_at, delivered, directive)?;
                    }
                    None => {
                        // The final turn was not an autonomous one, which can
                        // only happen if the driver consumed something else
                        // first. Treat it as an unproductive turn.
                        self.finish_autonomous_claim(
                            occurred_at,
                            false,
                            ConversationTurnDirective::Wait,
                        )?;
                    }
                }
                *self.autonomy_retry_after.lock().map_err(|_| {
                    CliError::Runtime("CLI autonomy retry lock poisoned".to_owned())
                })? = None;
                Ok(response)
            }
            Err(error) => {
                self.release_autonomous_claim_for_retry(occurred_at)?;
                Err(error)
            }
        };

        finish_journal(journal.as_deref(), journal_sequence, host_result).map(Some)
    }

    /// Submits one event to Core and drives the resulting cycle.
    ///
    /// Returns what Core decided for the final turn along with the host
    /// response. Core owns the loop: it plans, dispatches through this host's
    /// channel adapter, and feeds action results back as follow-up events, so a
    /// plan that asks for a tool carries its result back to the model instead of
    /// ending the cycle.
    async fn run_event(&self, event: WorldEvent) -> Result<(TurnReport, HostResponse), CliError> {
        let mut core_host = self.core_host.lock().await;
        let mut observer = CliTurnObserver::default();
        core_host
            .process_event_observed(event, &mut observer)
            .await
            .map_err(|error| CliError::Runtime(format!("core event submission failed: {error}")))?;
        if let Some(error) = observer.planner_error {
            return Err(CliError::Runtime(format!("planner error: {error}")));
        }
        // A cycle may span several rounds, and an autonomous tick's own round is
        // not necessarily the last one — a tool follow-up can come after it.
        // Core's verdict for the tick lives on that round's report, so keep it
        // instead of reporting whatever round happened to finish last.
        let autonomous_report = observer
            .turns
            .iter()
            .find(|report| report.autonomous_tick)
            .cloned();
        let Some(mut report) = observer.turns.pop() else {
            return Err(CliError::Runtime(
                "runtime rejected the CLI event".to_owned(),
            ));
        };
        if let Some(autonomous) = autonomous_report {
            report.autonomous = autonomous.autonomous;
            report.autonomous_tick = true;
        }
        let Some(plan) = report.plan() else {
            return Err(CliError::Runtime(
                "runtime rejected the CLI event".to_owned(),
            ));
        };
        let actions = report.actions().unwrap_or_default();
        let response = response_from_actions(plan, actions.to_vec())?;
        Ok((report, response))
    }

    fn record_reactive_outbound(
        &self,
        occurred_at: DateTime<Utc>,
        report: &TurnReport,
    ) -> Result<(), CliError> {
        // Core's contract: a plan without a `ConversationDirective` means the
        // model answered without asking to continue, so the session waits for
        // the human. Pass the directive through unchanged and let Core's
        // `record_outbound` apply its own default — substituting `Continue` here
        // would schedule an autonomous turn after every visible reply.
        let mut lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| CliError::Runtime("autonomy lifecycle lock poisoned".to_owned()))?;
        lifecycle
            .record_outbound(occurred_at, report.expected_directive, self.autonomy_policy)
            .map_err(CliError::Autonomy)
    }

    fn finish_autonomous_claim(
        &self,
        occurred_at: DateTime<Utc>,
        delivered: bool,
        directive: ConversationTurnDirective,
    ) -> Result<(), CliError> {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| CliError::Runtime("autonomy lifecycle lock poisoned".to_owned()))?;
        lifecycle
            .finish_autonomous_claim(occurred_at, delivered, directive, self.autonomy_policy)
            .map_err(CliError::Autonomy)
    }

    fn release_autonomous_claim_for_retry(
        &self,
        occurred_at: DateTime<Utc>,
    ) -> Result<(), CliError> {
        let mut lifecycle = self
            .lifecycle
            .lock()
            .map_err(|_| CliError::Runtime("autonomy lifecycle lock poisoned".to_owned()))?;
        lifecycle
            .release_autonomous_claim()
            .map_err(CliError::Autonomy)?;
        drop(lifecycle);
        *self
            .autonomy_retry_after
            .lock()
            .map_err(|_| CliError::Runtime("CLI autonomy retry lock poisoned".to_owned()))? =
            Some(occurred_at + AUTONOMOUS_RETRY_BACKOFF);
        Ok(())
    }
}

fn finish_journal(
    journal: Option<&CliJournal>,
    sequence: Option<u64>,
    result: Result<HostResponse, CliError>,
) -> Result<HostResponse, CliError> {
    if let (Some(journal), Some(sequence)) = (journal, sequence) {
        let journal_result = match &result {
            Ok(response) => journal.complete(sequence, response),
            Err(error) => journal.fail(sequence, error.to_string()),
        };
        // A completed action must not be reported as a planner failure if
        // only the post-action audit record could not be written. For a
        // successful turn, however, surface the journal failure so a host
        // can repair its storage rather than silently lose durability.
        if let Err(error) = journal_result
            && result.is_ok()
        {
            return Err(CliError::Journal(error));
        }
    }
    result
}

fn response_is_delivered(response: &HostResponse) -> bool {
    matches!(response, HostResponse::Delivered { .. })
}

fn response_from_actions(
    plan: &DecisionPlan,
    actions: Vec<ActionResult>,
) -> Result<HostResponse, CliError> {
    if actions.len() != plan.intents.len() {
        return Err(CliError::Runtime(format!(
            "runtime returned {} action results for {} intents",
            actions.len(),
            plan.intents.len()
        )));
    }
    let visible = plan
        .intents
        .iter()
        .enumerate()
        .find_map(|(index, intent)| intent_message(intent).map(|message| (index, message)));
    let mut visible_reference = None;
    let mut delivered = false;
    let mut deferred_reason = None;
    for (index, action) in actions.into_iter().enumerate() {
        match action {
            ActionResult::Noop => {}
            ActionResult::Executed {
                outcome:
                    ActionOutcome::Expression(ExpressionOutcome::Delivered {
                        external_reference, ..
                    }),
                ..
            } => {
                delivered = true;
                if visible
                    .as_ref()
                    .is_some_and(|(visible_index, _)| *visible_index == index)
                {
                    visible_reference = external_reference;
                }
            }
            ActionResult::Executed {
                outcome: ActionOutcome::Deferred { reason },
                ..
            } => {
                deferred_reason.get_or_insert(reason);
            }
            ActionResult::Executed {
                outcome: ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate { reason, .. }),
                ..
            } => {
                deferred_reason.get_or_insert_with(|| format!("delivery_indeterminate:{reason}"));
            }
            ActionResult::Executed {
                outcome:
                    ActionOutcome::Act(ActOutcome::ToolCompleted { .. })
                    | ActionOutcome::Act(ActOutcome::ToolFailed { .. })
                    // 结果未知的工具同样是**作为**的结果，不是"她说了什么"：
                    // 它不进可见投递，也不该被当成宿主延迟的理由（台账 §6.4）。
                    | ActionOutcome::Act(ActOutcome::Indeterminate { .. }),
                ..
            } => {
                // Tool results are observations for a later planner turn, not
                // proof that this host delivered a visible message.
            }
            ActionResult::Rejected(error) => return Err(CliError::Rejected(error)),
            ActionResult::Failed { error, .. } => return Err(CliError::Port(error)),
        }
    }
    let message = visible.map_or_else(String::new, |(_, message)| message);
    if let Some(reason) = deferred_reason {
        return Ok(HostResponse::Deferred { message, reason });
    }
    if delivered {
        return Ok(HostResponse::Delivered {
            message,
            external_reference: visible_reference,
        });
    }
    Ok(HostResponse::Noop)
}

fn core_services<M>(model: &Arc<M>, core_state: &Arc<CliCoreState>) -> CoreServices
where
    M: CoreModelBackend + 'static,
{
    CoreServices::new(Arc::clone(model) as Arc<dyn CoreModelBackend>)
        .with_memory(Arc::clone(core_state) as Arc<dyn MemoryStore>)
        .with_open_loops(Arc::clone(core_state) as Arc<dyn OpenLoopStore>)
        .with_relations(Arc::clone(core_state) as Arc<dyn yunxi_core::RelationStore>)
        .with_affect(Arc::clone(core_state) as Arc<dyn yunxi_core::AffectStore>)
}

/// Records what Core decided while the CLI drives its loop.
///
/// The CLI keeps no external lease, so its cancellation query never refuses an
/// event; the observer exists to collect the final turn and surface a planner
/// failure that the old single-step call returned directly.
#[derive(Debug, Default)]
struct CliTurnObserver {
    turns: Vec<TurnReport>,
    /// The driver reports planner errors by reference and `PlannerError` is not
    /// `Clone`, so the message is captured rather than the value.
    planner_error: Option<String>,
}

impl CognitiveTurnObserver for CliTurnObserver {
    fn on_turn<'a>(
        &'a mut self,
        _event: &'a WorldEvent,
        report: &'a TurnReport,
    ) -> yunxi_core::TurnHook<'a> {
        // A planner failure from an earlier round must not be reported as the
        // whole call's failure once a later round has succeeded: the earlier
        // round's delivery already happened.
        self.planner_error = None;
        self.turns.push(report.clone());
        Box::pin(async {})
    }

    fn on_planner_error<'a>(
        &'a mut self,
        _event: &'a WorldEvent,
        error: &'a PlannerError,
    ) -> yunxi_core::TurnHook<'a> {
        if self.planner_error.is_none() {
            self.planner_error = Some(error.to_string());
        }
        Box::pin(async {})
    }
}

fn intent_message(intent: &yunxi_core::CognitiveIntent) -> Option<String> {
    let action = intent.propose_action().ok()?;
    action_message(&action)
}

fn action_message(action: &ProposedAction) -> Option<String> {
    match action {
        ProposedAction::Speak(action) => Some(action.content.as_text().to_owned()),
        ProposedAction::Act(_) | ProposedAction::Noop => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunxi_core::{ActionReceipt, CognitiveIntent};

    #[test]
    fn secondary_deferred_action_defers_the_host_response() {
        let conversation_id = ConversationId::new();
        // 承诺不再是动作，"第二个动作被推迟"这件事换一个动作变体来验。
        let plan = DecisionPlan {
            disposition: DecisionDisposition::SpecialAction,
            intents: vec![
                CognitiveIntent::reply(conversation_id, MessageContent::text("noted")),
                CognitiveIntent::use_tool(
                    "time.now",
                    "{}",
                    yunxi_core::ActionScope::Conversation(conversation_id),
                ),
            ],
            state_updates: Vec::new(),
            expectations: Vec::new(),

            goal: None,
        };
        let receipt = ActionReceipt {
            action_id: None,
            idempotency_key: None,
            admitted_at: chrono::Utc::now(),
        };
        let response = response_from_actions(
            &plan,
            vec![
                ActionResult::Executed {
                    receipt: receipt.clone(),
                    outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered {
                        external_reference: Some("message-1".to_owned()),
                        message_id: None,
                        conversation_id: Some(conversation_id),
                    }),
                },
                ActionResult::Executed {
                    receipt,
                    outcome: ActionOutcome::Deferred {
                        reason: "state_busy".to_owned(),
                    },
                },
            ],
        )
        .expect("deferred response");
        assert_eq!(
            response,
            HostResponse::Deferred {
                message: "noted".to_owned(),
                reason: "state_busy".to_owned(),
            }
        );
    }

    #[test]
    fn tool_results_are_not_reported_as_visible_delivery() {
        let conversation_id = ConversationId::new();
        let plan = DecisionPlan {
            disposition: DecisionDisposition::SpecialAction,
            intents: vec![CognitiveIntent::use_tool(
                "time.now",
                "{}",
                yunxi_core::ActionScope::Conversation(conversation_id),
            )],
            state_updates: Vec::new(),
            expectations: Vec::new(),

            goal: None,
        };
        let receipt = ActionReceipt {
            action_id: None,
            idempotency_key: None,
            admitted_at: chrono::Utc::now(),
        };

        for outcome in [
            ActionOutcome::Act(ActOutcome::ToolCompleted {
                operation: "time.now".to_owned(),
                output: "12:00".to_owned(),
            }),
            ActionOutcome::Act(ActOutcome::ToolFailed {
                operation: "time.now".to_owned(),
                error_category: "unavailable".to_owned(),
                detail: "clock unavailable".to_owned(),
            }),
        ] {
            let response = response_from_actions(
                &plan,
                vec![ActionResult::Executed {
                    receipt: receipt.clone(),
                    outcome,
                }],
            )
            .expect("tool outcome should remain a non-visible observation");
            assert_eq!(response, HostResponse::Noop);
        }
    }
}
