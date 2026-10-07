//! Host-agnostic cognitive loop driver.
//!
//! A runtime on its own only knows how to advance one step: take an event,
//! plan, arbitrate, dispatch, and turn action results into follow-up events.
//! Something still has to *drive* that step in a loop, and before this module
//! existed every host wrote that loop itself. A copy in the Kovi adapter and a
//! copy in `yunxi-cli` meant two different notions of when a turn is over, what
//! a failed turn should retry, and which event consumes the loop next.
//!
//! The driver owns the topology of the cycle and the disposition rules that
//! belong to Core semantics:
//!
//! - tool and action results re-enter the loop as follow-up events, so a
//!   multi-step task runs to completion inside the driver;
//! - the host-declared cancellation check (`should_process`) is consulted for
//!   every event, so a superseded lease never completes a turn;
//! - an autonomous turn's retry/finish decision is computed here from the
//!   action results and the plan's directive, not by the adapter.
//!
//! What stays on the host side is bookkeeping Core cannot perform: delivering
//! messages, writeback, lease release, and persistence. The driver reaches the
//! host only through [`CognitiveTurnObserver`].

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::executive::arbiter::{
    ActOutcome, ActionArbiter, ActionPort, ActionRejection, ActionResult, ExpressionOutcome,
};
use crate::executive::plan::{
    ConversationTurnDirective, DecisionPlan, PlannerError, StateUpdateProposal,
};
use crate::perception::event::{EventType, WorldEvent};
use crate::runtime::{
    CognitiveRuntime, PlannedProcessingOutcome, ProcessingOutcome, RuntimeObservation,
};
use crate::{PersonId, ProactiveMotive};

/// Upper bound for one `run` call without an explicit `max_turns` limit.
const MAX_TURNS_WITHOUT_LIMIT: usize = 1_000_000;

/// How one driven turn ended.
#[derive(Debug, Clone)]
pub enum TurnOutcome {
    /// The event was planned and dispatched. The plan may be a silent one.
    Planned {
        plan: DecisionPlan,
        actions: Vec<ActionResult>,
    },
    /// The host's cancellation guard discarded the turn before planning, so
    /// the host must release whatever lease the event carries.
    Cancelled,
    /// Core rejected the event envelope itself.
    InvalidEvent,
    /// The event could not be applied to working state.
    InvalidState,
}

/// Core's verdict for one driven turn.
#[derive(Debug, Clone)]
pub struct TurnReport {
    /// What happened to this turn.
    pub outcome: TurnOutcome,
    /// The observation Core recorded for the event, absent when the event was
    /// rejected before it could be observed. Compatibility hosts that run
    /// without a planner report this instead of a plan.
    pub observed: Option<RuntimeObservation>,
    /// Messages that actually crossed the delivery boundary this turn, in plan
    /// order. The host records these; Core does not persist.
    pub delivered_replies: Vec<String>,
    /// The directive the planner asked for, if any.
    pub expected_directive: Option<ConversationTurnDirective>,
    /// True when the processed event was an autonomous conversation tick.
    pub autonomous_tick: bool,
    /// The autonomous disposition, present only for autonomous ticks.
    pub autonomous: Option<AutonomousTurnDisposition>,
    /// **这一轮改出来的状态迁移**（有界，一行一条；没有就是空的）。
    ///
    /// 与 [`crate::CognitiveRuntime::recent_transitions`] 分开：那是跨回合的尾巴，
    /// 这个是"刚刚这一轮改了什么"。宿主拿它记日志、上面板——Core 自己不落库、不打印。
    pub state_transitions: Vec<String>,
    /// **这一轮决策的回放记录**（P0）。
    ///
    /// 给宿主落库用：离线评估与策略训练都要"当时看到了什么、有哪些候选、选了哪个、
    /// 概率多少、结果如何"，而这些只在当轮存在。**没有时间戳**——Core 的判定层不读
    /// 系统时钟，时间由宿主落库时补。
    ///
    /// 被拒的回合（事件非法、作用域非法）没有决策，所以是 `None`；**沉默的回合有记录**，
    /// 恰恰因为它也是决策（见 [`crate::replay::ReplayAction::Silent`]）。
    pub replay: Option<crate::replay::TurnReplay>,
    /// **这一次主动接触真的投出去了**（`is_turn_output == false`，落点是人）。
    ///
    /// 与 [`Self::delivered_replies`] 分开：那个集合只装"本轮产出"（回复），而主动
    /// 接触不是本轮的产出——它带自己的动机，宿主要拿它记限频账、按 `proactive`
    /// 标签落一条记忆。宿主的账本因此仍然**只在投递成真之后**才动（与并进回合之前
    /// 一致），只是"投递成真"这件事现在由 Core 观察并回报。
    pub initiative: Option<InitiativeTurnOutcome>,
}

/// 一条跨过投递边界的主动接触。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitiativeTurnOutcome {
    /// 这次接触冲着谁。
    pub person_id: PersonId,
    /// 判定给出的动机（宿主按它记"因这个理由开口"的子配额）。
    pub motive: ProactiveMotive,
    /// 平台确实收了这条 → 那句话本身；`None` = 结果不明（跨过了不可逆边界，
    /// 但无法证明平台收了）。
    ///
    /// **两种都要吃掉宿主的冷却与配额**（否则一次结果不明的投递会被立刻重放，
    /// 对方收到两条），但只有前者能变成记忆——这与并进回合之前那两条分支逐字相同
    /// （见 `proactive_chat::settle_reach_out_turn`）。
    pub delivered: Option<String>,
}

impl InitiativeTurnOutcome {
    /// 这一次投递**确实成立了**（可以落记忆、可以标记那个念头用过了）。
    #[must_use]
    pub const fn confirms_delivery(&self) -> bool {
        self.delivered.is_some()
    }
}

impl TurnReport {
    /// The plan this turn produced, if it produced one.
    #[must_use]
    pub fn plan(&self) -> Option<&DecisionPlan> {
        match &self.outcome {
            TurnOutcome::Planned { plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// The action results of this turn, if it reached dispatch.
    #[must_use]
    pub fn actions(&self) -> Option<&[ActionResult]> {
        match &self.outcome {
            TurnOutcome::Planned { actions, .. } => Some(actions),
            _ => None,
        }
    }

    /// A turn the host refused. Any action that already crossed its delivery
    /// boundary is preserved so the host can still record what went out.
    fn cancelled_turn(
        observation: Option<RuntimeObservation>,
        plan: Option<&DecisionPlan>,
        actions: &[ActionResult],
        state_transitions: Vec<String>,
    ) -> Self {
        let delivered_replies =
            plan.map_or_else(Vec::new, |plan| Self::collect_delivered(plan, actions));
        // 取消发生在**投递之后**时，那一条主动接触是实打实出去了的：宿主的账本
        // 必须照记，否则她会以为这一次从没发生、冷却与配额都白吃。
        let initiative = plan.and_then(|plan| initiative_outcome(plan, actions));
        Self {
            outcome: TurnOutcome::Cancelled,
            observed: observation,
            delivered_replies,
            expected_directive: None,
            autonomous_tick: observation.is_some_and(|observation| {
                observation.event_type == EventType::AutonomousConversationTick
            }),
            autonomous: None,
            initiative,
            state_transitions,
            // **取消的回合不进回放**：宿主把它丢掉了，所以这不是一次"生效的决策"。
            // 把它当成一次发言去训练，等于教模型"这一轮该说话"——而那一轮根本
            // 没有发生。取消率是宿主侧的另一件事，归 metrics，不归这份语料。
            replay: None,
        }
    }

    fn invalid(outcome: TurnOutcome) -> Self {
        Self {
            outcome,
            observed: None,
            delivered_replies: Vec::new(),
            expected_directive: None,
            autonomous_tick: false,
            autonomous: None,
            initiative: None,
            state_transitions: Vec::new(),
            replay: None,
        }
    }

    /// Collects the visible text of every message this turn actually delivered.
    fn collect_delivered(plan: &DecisionPlan, actions: &[ActionResult]) -> Vec<String> {
        let mut delivered = Vec::new();
        for (intent, action) in plan.intents.iter().zip(actions.iter()) {
            // "这一轮她说了什么" = 表达里**本轮产出**的那些。以前这个条件靠
            // `SendMessage` 这个变体表达，现在它是显式属性（台账 §6.2）——把判据
            // 留在这里，是为了让"主动接触不算本轮产出"这件事有一个地方写着。
            let crate::action::intent::CognitiveIntent::Speak {
                content,
                is_turn_output: true,
                ..
            } = intent
            else {
                continue;
            };
            let crossed_boundary = matches!(
                action,
                ActionResult::Executed {
                    outcome: crate::executive::arbiter::ActionOutcome::Expression(
                        ExpressionOutcome::Delivered { .. }
                    ),
                    ..
                }
            );
            if !crossed_boundary {
                continue;
            }
            let sent = content.history_text();
            let sent = sent.trim();
            if !sent.is_empty() {
                delivered.push(sent.to_owned());
            }
        }
        delivered
    }
}

/// 这一轮里有没有一条**真的投出去**的主动接触。
///
/// 判据与 [`TurnReport::collect_delivered`] 同形（意图与动作一一对齐、只认
/// `Delivered`），差的是它挑的是**非本轮产出**的那一条：主动接触是"她对某个人
/// 开口"，不是"这一轮她答了什么"。
fn initiative_outcome(
    plan: &DecisionPlan,
    actions: &[ActionResult],
) -> Option<InitiativeTurnOutcome> {
    for (intent, action) in plan.intents.iter().zip(actions.iter()) {
        let crate::action::intent::CognitiveIntent::Speak {
            target: crate::SpeakTarget::Person(person_id),
            is_turn_output: false,
            motive: Some(motive),
            content,
            ..
        } = intent
        else {
            continue;
        };
        // 三种结局里只有两种算"试过了"：真的送达，以及**跨过不可逆边界却说不清**
        // （`DeliveryIndeterminate`）。失败与没派发都没发生，宿主那本账不该动。
        let delivered = match action {
            ActionResult::Executed {
                outcome:
                    crate::executive::arbiter::ActionOutcome::Expression(ExpressionOutcome::Delivered {
                        ..
                    }),
                ..
            } => true,
            ActionResult::Executed {
                outcome:
                    crate::executive::arbiter::ActionOutcome::Expression(
                        ExpressionOutcome::DeliveryIndeterminate { .. },
                    ),
                ..
            } => false,
            _ => continue,
        };
        let line = content.as_text().trim();
        let line = (!line.is_empty()).then(|| line.to_owned());
        if delivered && line.is_none() {
            // 送达了却没有正文（空内容）：没有什么可落进记忆，也就不算一次开口。
            continue;
        }
        return Some(InitiativeTurnOutcome {
            person_id: *person_id,
            motive: *motive,
            delivered: delivered.then_some(line).flatten(),
        });
    }
    None
}

/// What the host must do with an autonomous conversation turn now that Core
/// has seen its action results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutonomousTurnDisposition {
    /// The turn never crossed a delivery boundary and may be attempted again
    /// inside the host's bounded retry budget.
    Retry,
    /// The turn consumed its claim and its continuation decision is final.
    Finish {
        delivered: bool,
        directive: ConversationTurnDirective,
    },
}

/// Host callbacks and declaration points for one driven loop.
///
/// Every method has a default so a host implements only what it genuinely
/// needs; a minimal host can drive Core with an empty implementation.
///
/// `Sync` is required because [`should_process`](Self::should_process) is a
/// query, not a mutation: the runtime hands it to the step guard, which must
/// be a shared `Fn`. A host that wants to record which events were checked
/// uses interior mutability rather than a `&mut` borrow.
pub trait CognitiveTurnObserver: Send + Sync {
    /// Host-declared cancellation check. Returning `false` means this event's
    /// work was superseded (typically because an external lease was replaced)
    /// and the turn must be released rather than completed.
    ///
    /// **Pure query, and asked more than once per turn**: once when the event
    /// is taken from the queue, again after planning, and again before each
    /// intent is dispatched. A `false` answer at any point discards whatever
    /// the turn produced — including a prefix of intents that already
    /// dispatched — so the host must release the lease the event carries. An
    /// implementation that consumes a one-shot token or decrements a counter
    /// will be refused on the second question and have its turn wrongly
    /// reported as cancelled.
    ///
    /// Compatibility drivers ([`run_observed`], [`drain_observed`]) never ask:
    /// a runtime without a planner cannot produce a continuation, so there is
    /// no superseded work to skip.
    fn should_process(&self, _event: &WorldEvent) -> bool {
        true
    }

    /// Called immediately before each event is taken from the queue so the
    /// host can refresh anything the next turn reads (dynamic capabilities,
    /// configuration, clocks).
    fn before_turn(&mut self) -> TurnHook<'_> {
        Box::pin(async {})
    }

    /// Called once per turn whose event reached a decision.
    ///
    /// Asynchronous because the work Core cannot do — writeback, reply
    /// linkage, lease bookkeeping — is asynchronous in every real host.
    fn on_turn<'a>(&'a mut self, event: &'a WorldEvent, report: &'a TurnReport) -> TurnHook<'a>;

    /// Called once when planning itself failed. The runtime consumed the event,
    /// so the host must release any lease or reservation carried by it.
    fn on_planner_error<'a>(
        &'a mut self,
        event: &'a WorldEvent,
        error: &'a PlannerError,
    ) -> TurnHook<'a>;

    /// Called after every turn, including rejected ones.
    fn on_turn_end(&mut self) -> TurnHook<'_> {
        Box::pin(async {})
    }

    /// **她没有收到任何事件，按自己的节拍维护了一下自己。**
    ///
    /// 这不是一个回合：没有知觉、没有规划、没有动作，也没有"她说没说话"这件事。
    /// 宿主在这里能做的只有记录与持久化（Executive 快照、日志）。默认什么都不做——
    /// 一个只关心回合的宿主可以完全忽略它。
    fn on_tick<'a>(&'a mut self, _reports: &'a [crate::TickReport]) -> TurnHook<'a> {
        Box::pin(async {})
    }
}

/// A host hook in progress.
///
/// The trait is boxed rather than using `async fn` in traits so that drivers
/// can accept `&mut dyn CognitiveTurnObserver`; a generic parameter would push
/// the whole loop into every call site instead.
pub type TurnHook<'a> = std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Drives a runtime as a resident loop until the queue closes.
///
/// This is the production shape: the driver blocks while the queue is idle so
/// the host can stay resident, and returns when every producer has dropped
/// their handle. Tool results and action outcomes re-enter the runtime as
/// follow-up events during the same call, so a multi-step task runs to its
/// terminal response without the host re-entering the loop.
///
/// Returns the number of turns consumed. Tests and bounded scaffolding that
/// must return once the queue is quiet use [`drain`] instead.
pub async fn run(
    runtime: &mut CognitiveRuntime,
    arbiter: &ActionArbiter,
    port: &dyn ActionPort,
    observer: &mut dyn CognitiveTurnObserver,
) -> usize {
    drive(runtime, arbiter, port, observer, None).await
}

/// [`run`] with a bound on how many turns one call may consume.
///
/// The bound is a safety valve for hosts that must yield the loop; it is not
/// the loop's stopping condition. A turn limit that silently truncates a real
/// task is indistinguishable from a task that finished, so hosts should pass
/// `None` unless they have a concrete reason to yield.
pub async fn run_bounded(
    runtime: &mut CognitiveRuntime,
    arbiter: &ActionArbiter,
    port: &dyn ActionPort,
    observer: &mut dyn CognitiveTurnObserver,
    max_turns: Option<usize>,
) -> usize {
    drive(runtime, arbiter, port, observer, max_turns).await
}

/// Drives the runtime until it is quiescent, never waiting for new work.
///
/// A bounded driver returns as soon as no event is ready, which is what unit
/// tests and scaffolding need. It is not the production loop: quiescence is
/// indistinguishable from "the next message has not arrived yet", so a host
/// that must stay resident uses [`run`].
pub async fn drain(
    runtime: &mut CognitiveRuntime,
    arbiter: &ActionArbiter,
    port: &dyn ActionPort,
    observer: &mut dyn CognitiveTurnObserver,
) -> usize {
    let mut driven = 0;
    while runtime.has_pending_event() {
        observer.before_turn().await;
        let Some(step) = step(runtime, arbiter, port, observer).await else {
            return driven;
        };
        match step {
            Step::Turn {
                event,
                result,
                dismissed,
            } => {
                record(result, dismissed, &event, observer, runtime).await;
                observer.on_turn_end().await;
                driven += 1;
            }
            // 队列不空时不会走到这里（`wait_for_work` 先看事件）。真走到了，
            // 也照样按"她维护了自己"处理：节拍永远不是一个回合。
            Step::Ticked(reports) => observer.on_tick(&reports).await,
        }
    }
    driven
}

async fn drive(
    runtime: &mut CognitiveRuntime,
    arbiter: &ActionArbiter,
    port: &dyn ActionPort,
    observer: &mut dyn CognitiveTurnObserver,
    max_turns: Option<usize>,
) -> usize {
    restore_durable_state(runtime).await;
    let limit = match max_turns {
        Some(0) => return 0,
        Some(limit) => limit,
        None => MAX_TURNS_WITHOUT_LIMIT,
    };
    let mut driven = 0;
    while driven < limit {
        observer.before_turn().await;
        let Some(step) = step(runtime, arbiter, port, observer).await else {
            return driven;
        };
        match step {
            Step::Turn {
                event,
                result,
                dismissed,
            } => {
                record(result, dismissed, &event, observer, runtime).await;
                observer.on_turn_end().await;
                driven += 1;
            }
            // **节拍不算一个回合。** 它没有事件、没有动作、也没有账要记在
            // 回合那一栏里——把两者混在一起会让"她说了几句话"这类读数失真。
            Step::Ticked(reports) => observer.on_tick(&reports).await,
        }
    }
    driven
}

/// 开机那一件事：把一个进程能带走、但进程自己不拥有的状态装回来。
///
/// 只有校准账本。它不是"世界状态"（那是宿主的世界模型）、也不是"她记得什么"
/// （那是记忆库），而是**她对自己判断力的记录**——丢了它，重启之后每个工具都
/// 重新变得可信，而这件事在界面上看起来跟"她本来就不知道"一模一样。
///
/// 装不回来不阻断循环：账本退化成"从今天重新记账"，而这次失败进
/// [`CognitiveRuntime::recent_transitions`]（诊断面看得见），不是静默吞掉。
async fn restore_durable_state(runtime: &mut CognitiveRuntime) {
    if let Err(error) = runtime.restore_calibration().await {
        runtime.note_startup_failure(format!("calibration restore failed: {error}"));
    }
}

/// Advances the runtime by exactly one event.
///
/// Returns `None` when the queue closed. The third value reports whether the
/// host's cancellation guard dismissed the turn: Core answers a refusal by
/// discarding the plan, which is indistinguishable from a model that chose
/// silence unless the guard call is observed here.
async fn step(
    runtime: &mut CognitiveRuntime,
    arbiter: &ActionArbiter,
    port: &dyn ActionPort,
    observer: &mut dyn CognitiveTurnObserver,
) -> Option<Step> {
    // **先等，再判。** `wait_for_work` 会把"到点的认知节拍"跑掉并原样交回来，
    // 于是"没人跟她说话"不再是"她停止存在"——衰减、预期结算、校准落库、未结
    // 之事复盘都在这些拍里发生。
    let event = match runtime.wait_for_work().await {
        crate::runtime::Waited::Event(event) => event,
        crate::runtime::Waited::Ticked(reports) => return Some(Step::Ticked(reports)),
        crate::runtime::Waited::Closed => return None,
    };
    // An atomic flag keeps the guard a shared, cross-thread `Fn` while still
    // recording its answer. Core may consult the guard before planning, after
    // planning, and before each dispatched intent, so what matters is whether
    // it ever said no. The first consultation happens before the first await,
    // so a refusal can never be published late.
    let dismissed = AtomicBool::new(false);
    let result = {
        let observer = &*observer;
        let dismissed = &dismissed;
        let guard = || {
            if observer.should_process(&event) {
                true
            } else {
                dismissed.store(true, Ordering::Relaxed);
                false
            }
        };
        runtime
            .process_event_with_planner_and_actions_guarded(event.clone(), arbiter, port, &guard)
            .await
    };
    Some(Step::Turn {
        event,
        result,
        dismissed: dismissed.load(Ordering::Relaxed),
    })
}

/// 驱动循环走到的一步。
#[allow(clippy::large_enum_variant)]
enum Step {
    /// 一个完整的回合：事件 → 知觉 → 规划 → 裁决 → 投递。
    Turn {
        event: WorldEvent,
        result: Result<PlannedProcessingOutcome, PlannerError>,
        dismissed: bool,
    },
    /// 一拍认知节拍（没有事件）。
    Ticked(Vec<crate::TickReport>),
}

/// Drives a runtime that has no planner installed, until the queue closes.
///
/// Compatibility mode consumes events and observes them into working state.
/// Without a planner Core cannot produce a continuation, so every event is
/// terminal here — including autonomous ticks.
pub async fn run_observed(
    runtime: &mut CognitiveRuntime,
    observer: &mut dyn CognitiveTurnObserver,
) -> usize {
    observe(runtime, observer, None, true).await
}

/// [`drain`] for a runtime that has no planner installed.
pub async fn drain_observed(
    runtime: &mut CognitiveRuntime,
    observer: &mut dyn CognitiveTurnObserver,
) -> usize {
    observe(runtime, observer, None, false).await
}

/// [`run_observed`] with a bound on how many turns one call may consume.
pub async fn run_observed_bounded(
    runtime: &mut CognitiveRuntime,
    observer: &mut dyn CognitiveTurnObserver,
    max_turns: Option<usize>,
) -> usize {
    observe(runtime, observer, max_turns, true).await
}

async fn observe(
    runtime: &mut CognitiveRuntime,
    observer: &mut dyn CognitiveTurnObserver,
    max_turns: Option<usize>,
    resident: bool,
) -> usize {
    restore_durable_state(runtime).await;
    let limit = match max_turns {
        Some(0) => return 0,
        Some(limit) => limit,
        None => MAX_TURNS_WITHOUT_LIMIT,
    };
    let mut driven = 0;
    while driven < limit {
        if !resident && !runtime.has_pending_event() {
            return driven;
        }
        observer.before_turn().await;
        let (event, outcome) = match runtime.wait_for_work().await {
            crate::runtime::Waited::Event(event) => {
                let outcome = runtime.process_event(event.clone());
                (event, outcome)
            }
            crate::runtime::Waited::Ticked(reports) => {
                observer.on_tick(&reports).await;
                continue;
            }
            crate::runtime::Waited::Closed => return driven,
        };
        // A compatibility runtime has no planner, so it never produces a
        // continuation and there is no superseded work to skip: the host's
        // cancellation query is not consulted here. Rejected events are still
        // reported so the host can release the lease they carry.
        let report = match outcome {
            ProcessingOutcome::Observed(observation) => {
                let features = capture_pre_decision_features(&event, runtime);
                let state_transitions = runtime.take_turn_transitions();
                // 兼容宿主没有规划器：这一轮的动作总是"沉默"——而沉默也是决策的一种，
                // 照样记一条（**缺席本身是训练数据**）。
                let mut replay = crate::replay::TurnReplay::planned(
                    &observation,
                    crate::replay::ReplayAction::Silent,
                    false,
                    0,
                    &state_transitions,
                    observation.expression_disposition,
                );
                attach_pre_decision(&mut replay, features, &event, runtime);
                TurnReport {
                    outcome: TurnOutcome::Planned {
                        plan: DecisionPlan::silent(),
                        actions: Vec::new(),
                    },
                    observed: Some(observation),
                    delivered_replies: Vec::new(),
                    expected_directive: None,
                    autonomous_tick: observation.event_type
                        == EventType::AutonomousConversationTick,
                    autonomous: None,
                    initiative: None,
                    state_transitions,
                    replay: Some(replay),
                }
            }
            ProcessingOutcome::RejectedEvent { .. } => {
                TurnReport::invalid(TurnOutcome::InvalidEvent)
            }
            ProcessingOutcome::RejectedState { .. } => {
                TurnReport::invalid(TurnOutcome::InvalidState)
            }
        };
        observer.on_turn(&event, &report).await;
        observer.on_turn_end().await;
        driven += 1;
    }
    driven
}

async fn record(
    result: Result<PlannedProcessingOutcome, PlannerError>,
    dismissed: bool,
    event: &WorldEvent,
    observer: &mut dyn CognitiveTurnObserver,
    runtime: &mut CognitiveRuntime,
) {
    match result {
        // The host refused the event, so Core discarded the turn. A refusal
        // still reaches here as a `Planned` outcome — sometimes with the
        // already-executed prefix of a multi-intent plan — which is why
        // `dismissed` has to travel alongside the result.
        Ok(PlannedProcessingOutcome::Planned {
            observation,
            plan,
            actions,
            ..
        }) if dismissed => {
            let report = TurnReport::cancelled_turn(
                Some(observation),
                Some(&plan),
                &actions,
                runtime.take_turn_transitions(),
            );
            observer.on_turn(event, &report).await;
        }
        Ok(PlannedProcessingOutcome::Planned {
            observation,
            plan,
            actions,
            ..
        }) => {
            let features = capture_pre_decision_features(event, runtime);
            let state_transitions = runtime.take_turn_transitions();
            let mut report = planned_report(observation, &plan, actions, state_transitions);
            if let Some(replay) = report.replay.as_mut() {
                attach_pre_decision(replay, features, event, runtime);
            }
            observer.on_turn(event, &report).await;
        }
        Ok(PlannedProcessingOutcome::RejectedEvent { .. }) => {
            observer
                .on_turn(event, &TurnReport::invalid(TurnOutcome::InvalidEvent))
                .await;
        }
        Ok(PlannedProcessingOutcome::RejectedState { .. }) => {
            observer
                .on_turn(event, &TurnReport::invalid(TurnOutcome::InvalidState))
                .await;
        }
        Err(error) => observer.on_planner_error(event, &error).await,
    }
}

/// Snapshot pre-decision features from the inbound event and the runtime
/// tracker. Must run **before** `take_turn_transitions` (that reset clears
/// the frozen delta count) and **before** the speak/silent classification.
fn capture_pre_decision_features(
    event: &WorldEvent,
    runtime: &CognitiveRuntime,
) -> crate::PreDecisionFeatures {
    crate::compute_pre_decision_features(
        event,
        runtime.scope_activity(),
        runtime.pre_decision_delta_lines(),
    )
}

fn attach_pre_decision(
    replay: &mut crate::replay::TurnReplay,
    features: crate::PreDecisionFeatures,
    event: &WorldEvent,
    runtime: &mut CognitiveRuntime,
) {
    let spoke = replay.chosen_action == crate::replay::ReplayAction::Speak.as_str();
    replay.pre_decision = Some(features);
    crate::commit_scope_activity(event, runtime.scope_activity_mut(), spoke);
}

fn planned_report(
    observation: RuntimeObservation,
    plan: &DecisionPlan,
    actions: Vec<ActionResult>,
    state_transitions: Vec<String>,
) -> TurnReport {
    let autonomous_tick = observation.event_type == EventType::AutonomousConversationTick;
    let conversation_id = observation.scope.conversation_id();
    let expected_directive = conversation_id.and_then(|conversation_id| {
        plan.state_updates.iter().find_map(|update| match update {
            StateUpdateProposal::ConversationDirective {
                conversation_id: updated,
                directive,
            } if *updated == conversation_id => Some(*directive),
            _ => None,
        })
    });
    let delivered_replies = TurnReport::collect_delivered(plan, &actions);
    let initiative = initiative_outcome(plan, &actions);
    let autonomous = autonomous_tick.then(|| {
        let delivered = !delivered_replies.is_empty();
        if autonomous_turn_should_retry(&actions, delivered, expected_directive) {
            AutonomousTurnDisposition::Retry
        } else {
            AutonomousTurnDisposition::Finish {
                delivered,
                directive: resolved_directive(delivered, expected_directive),
            }
        }
    });
    // 决策标签的判据（顺序即优先级）：主动接触 → 有可见正文 → 有动作结算 → 沉默。
    // 主动接触排在前面，因为它是"落点是人、且不是本轮产出"的那一类；它与"有正文"
    // 理论上互斥，但真同时出现时宁可记成前者——那才是这一轮真正在做的事。
    let chosen = if initiative.is_some() {
        crate::replay::ReplayAction::Initiative
    } else if !delivered_replies.is_empty() {
        crate::replay::ReplayAction::Speak
    } else if !actions.is_empty() {
        crate::replay::ReplayAction::Act
    } else {
        crate::replay::ReplayAction::Silent
    };

    // The advisor already ran before dispatch (`apply_neuro_speak_gate`).
    // chosen_action here is the action that actually happened after a neuro
    // silent suppressed the reply or a neuro speak allowed the planned one.
    let mut replay = crate::replay::TurnReplay::planned(
        &observation,
        chosen,
        !delivered_replies.is_empty(),
        actions.len(),
        &state_transitions,
        observation.expression_disposition,
    );
    replay.decision_source = Some(
        observation
            .neuro_decision
            .map(|record| record.source.as_str().to_owned())
            .unwrap_or_else(|| "rules".to_owned()),
    );
    replay.decision_reason = Some(
        observation
            .neuro_decision
            .map(|record| record.reason.as_str().to_owned())
            .unwrap_or_else(|| "no_advisor".to_owned()),
    );

    TurnReport {
        outcome: TurnOutcome::Planned {
            plan: plan.clone(),
            actions,
        },
        observed: Some(observation),
        delivered_replies,
        expected_directive,
        autonomous_tick,
        autonomous,
        initiative,
        state_transitions,
        replay: Some(replay),
    }
}

/// Whether an autonomous turn that produced no visible message deserves
/// another bounded attempt.
///
/// Action results are stronger evidence than the model's directive: a
/// deferred or retryable result means the message never crossed the
/// side-effect boundary. A `Continue` directive with no action at all means a
/// further thought was requested but never materialized. A missing, `Wait`, or
/// `End` directive is a legitimate silent turn and must not become a hot loop.
#[must_use]
fn autonomous_turn_should_retry(
    actions: &[ActionResult],
    delivered: bool,
    expected_directive: Option<ConversationTurnDirective>,
) -> bool {
    if delivered {
        return false;
    }
    if !actions.is_empty() {
        return autonomous_action_needs_retry(actions);
    }
    expected_directive == Some(ConversationTurnDirective::Continue)
}

/// Whether a failed action never crossed an irreversible delivery boundary.
///
/// Indeterminate delivery is deliberately terminal: replaying it could
/// duplicate a message whose platform outcome is unknown.
#[must_use]
fn autonomous_action_needs_retry(actions: &[ActionResult]) -> bool {
    actions.iter().any(|action| match action {
        ActionResult::Executed {
            outcome: crate::executive::arbiter::ActionOutcome::Deferred { .. },
            ..
        } => true,
        ActionResult::Failed { error, .. } => error.retryable,
        ActionResult::Rejected(rejection) => matches!(
            rejection,
            ActionRejection::CapabilityUnavailable { .. }
                | ActionRejection::CooldownActive { .. }
                | ActionRejection::RateLimitExceeded { .. }
                | ActionRejection::IdempotencyStateFull { .. }
                | ActionRejection::CooldownStateFull { .. }
                | ActionRejection::Stale { .. }
                | ActionRejection::TargetUnavailable { .. }
                | ActionRejection::DeliveryResolutionFailed { .. }
        ),
        ActionResult::Noop
        | ActionResult::Executed {
            outcome:
                crate::executive::arbiter::ActionOutcome::Expression(ExpressionOutcome::Delivered { .. })
                | crate::executive::arbiter::ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate { .. })
                | crate::executive::arbiter::ActionOutcome::Act(ActOutcome::ToolCompleted { .. })
                | crate::executive::arbiter::ActionOutcome::Act(ActOutcome::ToolFailed { .. })
                // 结果未知的**作为**和结果未知的**表达**一样不自动重放：动作可能
                // 已经跑了。两者的载荷不同（"话可能说出去了" / "动作可能跑了"），
                // 但对"要不要再来一次"的回答相同。
                | crate::executive::arbiter::ActionOutcome::Act(ActOutcome::Indeterminate { .. }),
            ..
        } => false,
    })
}

/// The continuation decision an autonomous turn settles on.
///
/// A turn that delivered obeys the planner's directive; an explicit `End`
/// survives even when nothing was delivered (she decided to stop talking); and
/// anything else waits for the host scheduler rather than promising a
/// continuation that was never produced.
#[must_use]
fn resolved_directive(
    delivered: bool,
    expected_directive: Option<ConversationTurnDirective>,
) -> ConversationTurnDirective {
    match (delivered, expected_directive) {
        (true, Some(directive)) => directive,
        (false, Some(ConversationTurnDirective::End)) => ConversationTurnDirective::End,
        _ => ConversationTurnDirective::Wait,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::intent::{CognitiveIntent, ToolNotificationPolicy};
    use crate::action::types::ActionScope;
    use crate::executive::arbiter::{
        ActOutcome, ActionArbiterConfig, ActionOutcome, ActionResult, EnvironmentCapabilities,
        ExecutionTimer, ExpressionOutcome,
    };
    use crate::executive::plan::{DecisionDisposition, PlannerInput};
    use crate::identity::{ConversationId, ConversationKind, MessageId, PersonId};
    use crate::model::{ModelBackend, ModelBackendError, ModelBackendFuture};
    use crate::perception::event::{
        EventPriority, MessageContent, MessageReceivedEvent, WorldEventKind,
    };
    use crate::platform::ports::CoreServices;
    use crate::runtime::RuntimeConfig;
    use chrono::Utc;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    thread_local! {
        static DRIVER_TEST_RUNTIME: tokio::runtime::Runtime =
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("driver test runtime must build");
    }

    #[test]
    fn autonomous_retry_follows_evidence_not_optimism() {
        // Nothing delivered and no action: only an explicit Continue retries.
        assert!(!autonomous_turn_should_retry(&[], false, None));
        assert!(!autonomous_turn_should_retry(
            &[],
            false,
            Some(ConversationTurnDirective::Wait)
        ));
        assert!(!autonomous_turn_should_retry(
            &[],
            false,
            Some(ConversationTurnDirective::End)
        ));
        assert!(autonomous_turn_should_retry(
            &[],
            false,
            Some(ConversationTurnDirective::Continue)
        ));
        // A delivered turn never retries, whatever the directive said.
        assert!(!autonomous_turn_should_retry(
            &[],
            true,
            Some(ConversationTurnDirective::Continue)
        ));
    }

    #[test]
    fn autonomous_delivery_boundary_decides_retry() {
        let receipt = crate::executive::arbiter::ActionReceipt {
            action_id: None,
            idempotency_key: None,
            admitted_at: Utc::now(),
        };
        let deferred = ActionResult::Executed {
            receipt: receipt.clone(),
            outcome: ActionOutcome::Deferred {
                reason: "state_busy".to_owned(),
            },
        };
        let indeterminate = ActionResult::Executed {
            receipt,
            outcome: ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate {
                reason: "timeout".to_owned(),
                conversation_id: None,
            }),
        };
        // Deferred never crossed the boundary: retry.
        assert!(autonomous_action_needs_retry(&[deferred]));
        // Indeterminate may already have reached the user: terminal.
        assert!(!autonomous_action_needs_retry(&[indeterminate]));
        assert!(!autonomous_action_needs_retry(&[ActionResult::Noop]));
    }

    #[test]
    fn resolved_directive_keeps_only_what_the_turn_earned() {
        assert_eq!(
            resolved_directive(true, Some(ConversationTurnDirective::Continue)),
            ConversationTurnDirective::Continue
        );
        assert_eq!(
            resolved_directive(false, Some(ConversationTurnDirective::Continue)),
            ConversationTurnDirective::Wait
        );
        assert_eq!(
            resolved_directive(false, Some(ConversationTurnDirective::End)),
            ConversationTurnDirective::End
        );
        assert_eq!(
            resolved_directive(true, None),
            ConversationTurnDirective::Wait
        );
    }

    #[derive(Debug, Clone, Copy)]
    struct ThreeStepModel;

    impl ModelBackend for ThreeStepModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(ModelBackendError::Unavailable)?;
                match input.event.kind() {
                    WorldEventKind::MessageReceived(_) => Ok(DecisionPlan {
                        disposition: DecisionDisposition::Reply,
                        intents: vec![CognitiveIntent::Act {
                            tool_name: "step.one".to_owned(),
                            input: "{}".to_owned(),
                            scope: ActionScope::Conversation(conversation_id),
                            notification_policy: ToolNotificationPolicy::Final,
                        }],
                        state_updates: Vec::new(),
                        expectations: Vec::new(),

                        goal: None,
                    }),
                    WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up => {
                        let next = if tool.operation == "step.one" {
                            CognitiveIntent::Act {
                                tool_name: "step.two".to_owned(),
                                input: "{}".to_owned(),
                                scope: ActionScope::Conversation(conversation_id),
                                notification_policy: ToolNotificationPolicy::Final,
                            }
                        } else {
                            CognitiveIntent::reply(
                                conversation_id,
                                MessageContent::text("三步完成"),
                            )
                        };
                        Ok(DecisionPlan {
                            disposition: DecisionDisposition::Reply,
                            intents: vec![next],
                            state_updates: Vec::new(),
                            expectations: Vec::new(),

                            goal: None,
                        })
                    }
                    _ => Ok(DecisionPlan::silent()),
                }
            })
        }
    }

    /// An action port that completes tools and delivers messages immediately.
    #[derive(Debug, Default)]
    struct ImmediatePort;

    impl ActionPort for ImmediatePort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("cli-message:1".to_owned()),
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }

        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ActOutcome::ToolCompleted {
                    operation: tool.tool_name.clone(),
                    output: "ok".to_owned(),
                }))
            })
        }
    }

    #[derive(Debug, Default)]
    struct Recorder {
        turns: Vec<TurnOutcome>,
        delivered: Vec<Vec<String>>,
        planner_errors: usize,
        turn_ends: usize,
        /// 她自己在等消息的时候跑了几拍（不是回合）。
        ticks: Vec<crate::TickKind>,
        /// 每份回合报告里带来的**本轮状态迁移**。
        transitions: Vec<Vec<String>>,
        /// 每份回合报告里带来的**回放记录**（P0）。
        replays: Vec<Option<crate::replay::TurnReplay>>,
        /// `should_process` is a shared query, so recording uses interior
        /// mutability exactly as a real host would.
        authorized: Mutex<Vec<bool>>,
        replying_allowed: bool,
    }

    impl CognitiveTurnObserver for Recorder {
        fn should_process(&self, event: &WorldEvent) -> bool {
            let authorized = match event.kind() {
                WorldEventKind::ToolCompleted(_) => self.replying_allowed,
                _ => true,
            };
            self.authorized
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(authorized);
            authorized
        }

        fn on_turn<'a>(
            &'a mut self,
            _event: &'a WorldEvent,
            report: &'a TurnReport,
        ) -> TurnHook<'a> {
            self.turns.push(report.outcome.clone());
            self.delivered.push(report.delivered_replies.clone());
            self.transitions.push(report.state_transitions.clone());
            self.replays.push(report.replay.clone());
            Box::pin(async {})
        }

        fn on_planner_error<'a>(
            &'a mut self,
            _event: &'a WorldEvent,
            _error: &'a PlannerError,
        ) -> TurnHook<'a> {
            self.planner_errors += 1;
            Box::pin(async {})
        }

        fn on_turn_end(&mut self) -> TurnHook<'_> {
            self.turn_ends += 1;
            Box::pin(async {})
        }

        fn on_tick<'a>(&'a mut self, reports: &'a [crate::TickReport]) -> TurnHook<'a> {
            self.ticks
                .extend(reports.iter().map(crate::TickReport::kind));
            Box::pin(async {})
        }
    }

    /// An arbiter for a test environment that declares the fixture tools.
    ///
    /// Core refuses a tool the host never declared, so the fixtures below say
    /// what they expose just as a real host does.
    fn arbiter() -> ActionArbiter {
        let mut capabilities = EnvironmentCapabilities::all();
        capabilities.actions.extend([
            crate::ActionDescriptor::tool("step.one", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("step.two", crate::EffectScope::outward(), false),
            crate::ActionDescriptor::tool("web.search", crate::EffectScope::outward(), false),
        ]);
        ActionArbiter::new(ActionArbiterConfig {
            capabilities,
            // `block_on` below drives this fixture on a real Tokio runtime, so
            // the fixture declares the timer just as a production host does.
            execution_timer: ExecutionTimer::Declared,
            ..ActionArbiterConfig::default()
        })
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        // Core's action-execution budget is enforced with Tokio's timer, so any
        // harness that dispatches actions runs on a real reactor — the same
        // requirement every production host has. The hand-rolled spin executor
        // this replaced only worked while the arbiter silently skipped the
        // budget for hosts without a reactor.
        DRIVER_TEST_RUNTIME.with(|runtime| runtime.block_on(future))
    }

    fn message_event(conversation_id: ConversationId) -> WorldEvent {
        let timestamp = Utc::now();
        WorldEvent::message_received(
            EventPriority::High,
            MessageReceivedEvent {
                message_id: MessageId::new(),
                conversation_id,
                sender: PersonId::new(),
                content: MessageContent::text("做三步"),
                reply_to: None,
                timestamp,
                conversation_kind: ConversationKind::Direct,
                addressed_to_agent: true,
                replies_to_agent: false,
                continuation_to_agent: false,
                stop_requested: false,
                explicit_request: false,
                visible_reply_allowed: true,
            },
        )
    }

    struct Fixture {
        runtime: CognitiveRuntime,
        arbiter: ActionArbiter,
        port: ImmediatePort,
        observer: Recorder,
    }

    fn fixture(replying_allowed: bool) -> Fixture {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        // Installing services also installs the planner that shares their
        // model, so the fixture exercises the same wiring a host uses.
        runtime.install_services(CoreServices::with_model(ThreeStepModel));
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        Fixture {
            runtime,
            // The driver can only reach tools when the host declares them; a
            // default arbiter rejects every action.
            arbiter: arbiter(),
            port: ImmediatePort,
            observer: Recorder {
                replying_allowed,
                ..Recorder::default()
            },
        }
    }

    #[test]
    fn driver_carries_a_multi_step_tool_task_to_its_final_reply() {
        // The model only advances after each tool result reaches it, so this
        // asserts the loop really drove planning -> tool -> follow-up -> tool
        // -> follow-up -> delivery inside one `run` call.
        let mut fixture = fixture(true);
        let driven = block_on(drain(
            &mut fixture.runtime,
            &fixture.arbiter,
            &fixture.port,
            &mut fixture.observer,
        ));
        assert_eq!(driven, 3, "start, second tool, final reply");
        assert_eq!(fixture.observer.delivered.len(), 3);
        assert_eq!(
            fixture.observer.delivered.last().expect("final turn"),
            &vec!["三步完成".to_owned()]
        );
        assert_eq!(fixture.observer.planner_errors, 0);
        assert_eq!(fixture.observer.turn_ends, 3);
    }

    #[test]
    fn cancelled_turns_are_released_instead_of_planned() {
        // A superseded lease must not complete a turn: Core reports the
        // cancellation so the host releases the claim it carries. The first
        // turn is the message that was still authorized; the follow-up it
        // produced is the superseded one.
        let mut fixture = fixture(false);
        let driven = block_on(drain(
            &mut fixture.runtime,
            &fixture.arbiter,
            &fixture.port,
            &mut fixture.observer,
        ));
        assert_eq!(driven, 2);
        assert!(
            matches!(
                fixture.observer.turns.as_slice(),
                [TurnOutcome::Planned { .. }, TurnOutcome::Cancelled]
            ),
            "turns={:?}",
            fixture.observer.turns
        );
        assert_eq!(fixture.observer.delivered[0], Vec::<String>::new());
        // Core consults the guard before planning, after planning, and before
        // each dispatched intent; the assertions only care that the follow-up
        // was refused.
        let authorized = fixture
            .observer
            .authorized
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(authorized.first(), Some(&true));
        assert_eq!(authorized.last(), Some(&false));
    }

    #[test]
    fn bounded_run_yields_after_the_requested_turns() {
        let mut fixture = fixture(true);
        let driven = block_on(run_bounded(
            &mut fixture.runtime,
            &fixture.arbiter,
            &fixture.port,
            &mut fixture.observer,
            Some(1),
        ));
        assert_eq!(driven, 1);
        // The remaining follow-ups are still queued, so the host can resume.
        let resumed = block_on(drain(
            &mut fixture.runtime,
            &fixture.arbiter,
            &fixture.port,
            &mut fixture.observer,
        ));
        assert_eq!(resumed, 2);
        assert_eq!(fixture.observer.turn_ends, 3);
    }

    /// **常驻驱动会为了她自己的节拍醒过来——即使没有任何消息。**
    ///
    /// 这是"Runtime 是调度器、宿主不需要自己起定时器"的落点：等待事件与等待下一
    /// 拍是同一个 `select`，到点了就先跑一拍，再回去等消息。在此之前 `next_tick_at`
    /// 与 `run_due_ticks` 两个方法在全仓**没有一个调用者**——衰减、预期结算、校准
    /// 落库、未结之事复盘全都只在测试里跑过。
    #[test]
    fn a_resident_driver_wakes_up_for_cognitive_ticks() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) = CognitiveRuntime::new(RuntimeConfig {
            // 快节拍压到毫秒级，用例才不用等三十秒。
            ticks: crate::TickTuning {
                fast_interval: chrono::Duration::milliseconds(1),
                ..crate::TickTuning::default()
            },
            ..RuntimeConfig::default()
        })
        .expect("runtime builds");
        runtime.install_services(CoreServices::with_model(ThreeStepModel));
        // 事件已经排队，但先让时间走过一整拍：驱动第一圈该先跑节拍。
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        std::thread::sleep(std::time::Duration::from_millis(20));

        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        // 只跑一个回合：节拍不计数，所以它必须在处理完事件之后才停。
        let driven = block_on(run_bounded(
            &mut runtime,
            &arbiter,
            &ImmediatePort,
            &mut observer,
            Some(1),
        ));
        assert_eq!(driven, 1, "回合照常算一个");
        assert_eq!(observer.turn_ends, 1, "节拍不该被当成回合记账");
        assert!(
            observer.ticks.contains(&crate::TickKind::Fast),
            "等消息的时候该跑过快节拍：{:?}",
            observer.ticks
        );
    }

    /// Records what each round could see of the task's own history, then
    /// drives a two-tool task. The second round must see the first attempt,
    /// which is the entire reason working memory exists.
    #[derive(Debug)]
    struct WorkingMemoryProbe {
        seen: Mutex<Vec<Vec<(String, String)>>>,
    }

    impl ModelBackend for WorkingMemoryProbe {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(ModelBackendError::Unavailable)?;
                let seen: Vec<(String, String)> = input
                    .working_memory
                    .attempts()
                    .map(|attempt| {
                        (
                            attempt.tool().to_owned(),
                            attempt.outcome().clone().describe(),
                        )
                    })
                    .collect();
                self.seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(seen);
                match input.event.kind() {
                    WorldEventKind::MessageReceived(_) => Ok(DecisionPlan {
                        disposition: DecisionDisposition::Reply,
                        intents: vec![CognitiveIntent::Act {
                            tool_name: "step.one".to_owned(),
                            input: "{\"q\":1}".to_owned(),
                            scope: ActionScope::Conversation(conversation_id),
                            notification_policy: ToolNotificationPolicy::Final,
                        }],
                        state_updates: Vec::new(),
                        expectations: Vec::new(),

                        goal: None,
                    }),
                    WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up => {
                        let next = if tool.operation == "step.one" {
                            CognitiveIntent::Act {
                                tool_name: "step.two".to_owned(),
                                input: "{\"q\":2}".to_owned(),
                                scope: ActionScope::Conversation(conversation_id),
                                notification_policy: ToolNotificationPolicy::Final,
                            }
                        } else {
                            CognitiveIntent::reply(conversation_id, MessageContent::text("完成"))
                        };
                        Ok(DecisionPlan {
                            disposition: DecisionDisposition::Reply,
                            intents: vec![next],
                            state_updates: Vec::new(),
                            expectations: Vec::new(),

                            goal: None,
                        })
                    }
                    _ => Ok(DecisionPlan::silent()),
                }
            })
        }
    }

    /// **状态迁移要真的走到回合报告上。**
    ///
    /// 这是"她这一轮改了什么"从 Core 到宿主的唯一通道：runtime 每轮把迁移记进本轮账，
    /// 驱动在报告构建处取走。少了任何一个环节，宿主就只能看到结果、看不到状态是怎么变的
    /// （那条链路此前只有机制、没有网）。
    #[test]
    fn the_turn_report_carries_this_rounds_state_transitions() {
        let conversation_id = ConversationId::new();

        /// 一个"改话题"的计划：它必须产出状态差分（`SetTopic` 走 `CognitiveState::apply`）。
        struct TopicModel {
            conversation_id: ConversationId,
        }

        impl ModelBackend for TopicModel {
            fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
                let conversation_id = self.conversation_id;
                Box::pin(async move {
                    Ok(DecisionPlan {
                        disposition: DecisionDisposition::Reply,
                        intents: vec![CognitiveIntent::reply(
                            conversation_id,
                            MessageContent::text("好"),
                        )],
                        state_updates: vec![StateUpdateProposal::SetTopic {
                            conversation_id,
                            topic: "体检结果".to_owned(),
                        }],
                        expectations: Vec::new(),
                        goal: None,
                    })
                })
            }
        }

        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_services(CoreServices::new(Arc::new(TopicModel { conversation_id })));
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));

        assert_eq!(observer.transitions.len(), 1, "一轮一份报告");
        let lines = &observer.transitions[0];
        assert!(
            !lines.is_empty(),
            "改话题要产出状态迁移，否则宿主看不到这一轮改了什么"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("working[proposal]")),
            "迁移里要有那条提案触发的落库：{lines:?}"
        );

        // 下一轮的账是干净的：本轮账取走即清，不会把上一轮的行再报一遍。
        assert!(
            runtime.take_turn_transitions().is_empty(),
            "报告取走之后，本轮账不该还留着东西"
        );
    }

    /// **回放记录要真的随回合报告出来，且四条标签按证据选。**
    ///
    /// 这是 P0 的数据入口：宿主拿它落库，离线评估与表达头训练都吃这份语料。
    /// 判据必须落在**报告**上（而不是 `TurnReplay::planned` 的单元测试上）——
    /// 单元测试证明"函数算得对"，这条证明"它真的被接进了回合"。
    #[test]
    fn the_turn_report_carries_a_replay_record() {
        let conversation_id = ConversationId::new();

        /// 一个正常回复的计划。
        struct ReplyModel {
            conversation_id: ConversationId,
        }

        impl ModelBackend for ReplyModel {
            fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
                let conversation_id = self.conversation_id;
                Box::pin(async move {
                    Ok(DecisionPlan {
                        disposition: DecisionDisposition::Reply,
                        intents: vec![CognitiveIntent::reply(
                            conversation_id,
                            MessageContent::text("在的"),
                        )],
                        state_updates: Vec::new(),
                        expectations: Vec::new(),
                        goal: None,
                    })
                })
            }
        }

        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_services(CoreServices::new(Arc::new(ReplyModel { conversation_id })));
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));

        let replay = observer.replays[0]
            .as_ref()
            .expect("走到决策的回合必须带一条回放记录");
        assert_eq!(replay.chosen_action, "speak", "这一轮真的说了话");
        assert_eq!(replay.action_set, vec!["speak".to_owned()]);
        assert!(replay.delivered, "有正文跨过投递边界");
        assert_eq!(replay.event_type, "message_received");
        assert_eq!(replay.scope_kind, "conversation");
        assert_eq!(
            replay.propensity,
            crate::replay::DETERMINISTIC_PROPENSITY,
            "今天的策略是确定性的：倾向值 1.0 是真实值，不是占位符"
        );
        assert_eq!(
            replay.policy_version,
            crate::replay::REPLAY_POLICY_VERSION,
            "策略版本必须随记录一起落下来，否则离线评估分不清策略"
        );
        assert!(
            replay.action_results > 0,
            "有动作结算就该有计数：{}",
            replay.action_results
        );
        // **冲动处置必须随报告出来，而且要是判定的那一份。**
        //
        // 这一轮的判据是"她说了话、而且冲动过了阈值"，所以读数只能是 `Spoken`。
        // 钉具体值而不是 `is_some()`：后者放得过"永远写同一个错值"——
        // 而这一列的全部价值就在于四分类各自说得清（`silenced` 与 `waited`
        // 在外人看来都是"她没说话"）。
        assert_eq!(
            replay.expression_disposition,
            Some(crate::ImpulseDisposition::Spoken),
            "走到表达闸门、又真的说出口的一轮，读数必须是 impulse_spoken"
        );
    }

    #[test]
    fn speaking_does_not_mutate_logged_pre_decision_features() {
        let conversation_id = ConversationId::new();

        struct ReplyModel {
            conversation_id: ConversationId,
        }

        impl ModelBackend for ReplyModel {
            fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
                let conversation_id = self.conversation_id;
                Box::pin(async move {
                    Ok(DecisionPlan {
                        disposition: DecisionDisposition::Reply,
                        intents: vec![CognitiveIntent::reply(
                            conversation_id,
                            MessageContent::text("在的"),
                        )],
                        state_updates: Vec::new(),
                        expectations: Vec::new(),
                        goal: None,
                    })
                })
            }
        }

        let event = message_event(conversation_id);
        let expected = crate::compute_pre_decision_features(
            &event,
            &crate::ScopeActivityTracker::default(),
            0,
        );
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_services(CoreServices::new(Arc::new(ReplyModel { conversation_id })));
        block_on(handle.submit(event)).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));

        let replay = observer.replays[0]
            .as_ref()
            .expect("speak turn must carry a replay");
        assert_eq!(replay.chosen_action, "speak");
        let features = replay
            .pre_decision
            .as_ref()
            .expect("pre-decision features must be attached");
        assert_eq!(features.mentioned_bot, expected.mentioned_bot);
        assert_eq!(features.reply_to_bot, expected.reply_to_bot);
        assert_eq!(features.is_private, expected.is_private);
        assert_eq!(features.secs_since_bot_spoke, None);
        assert_eq!(features.secs_since_last_inbound, None);
        assert_eq!(features.burst_len, 1);
        assert_eq!(features.msg_chars, expected.msg_chars);
        assert_eq!(features.has_question, expected.has_question);
        assert!(
            features.turngate_score.is_none(),
            "TurnGate is not scored on this path"
        );
    }

    #[test]
    fn each_round_sees_what_the_task_already_tried() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        let probe = Arc::new(WorkingMemoryProbe {
            seen: Mutex::new(Vec::new()),
        });
        runtime.install_services(CoreServices::new(
            Arc::clone(&probe) as Arc<dyn ModelBackend>
        ));
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        let driven = block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));
        assert_eq!(driven, 3);

        let seen = probe
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(seen.len(), 3, "one record per round");
        // The first round is a fresh task: nothing tried yet.
        assert!(seen[0].is_empty());
        // The second round knows the first tool and how it ended.
        assert_eq!(
            seen[1],
            vec![("step.one".to_owned(), "succeeded: ok".to_owned())]
        );
        // The third round carries the whole chain in order.
        assert_eq!(
            seen[2],
            vec![
                ("step.one".to_owned(), "succeeded: ok".to_owned()),
                ("step.two".to_owned(), "succeeded: ok".to_owned()),
            ]
        );
    }

    #[test]
    fn a_finished_task_does_not_leave_its_memory_behind() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_services(CoreServices::with_model(ThreeStepModel));
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));
        assert!(
            !runtime.has_working_memory(),
            "a terminal task must release its working memory"
        );
    }

    /// Reports, per round, every working-memory entry it can see.
    #[derive(Debug, Default)]
    struct ExpectationProbe {
        rounds: Mutex<Vec<Vec<String>>>,
    }

    impl ModelBackend for ExpectationProbe {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let seen: Vec<String> = input
                    .working_memory
                    .entries()
                    .iter()
                    .map(|entry| match &entry.payload {
                        crate::state::working_memory::WorkingEntryPayload::Attempt(attempt) => {
                            attempt.tool().to_owned()
                        }
                        crate::state::working_memory::WorkingEntryPayload::Observation(
                            observation,
                        ) => observation.describe(),
                    })
                    .collect();
                self.rounds
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(seen);
                let conversation_id = input
                    .event
                    .scope()
                    .conversation_id()
                    .ok_or(ModelBackendError::Unavailable)?;
                match input.event.kind() {
                    WorldEventKind::MessageReceived(_) => Ok(DecisionPlan {
                        disposition: DecisionDisposition::Reply,
                        intents: vec![CognitiveIntent::Act {
                            tool_name: "web.search".to_owned(),
                            input: "{}".to_owned(),
                            scope: ActionScope::Conversation(conversation_id),
                            notification_policy: ToolNotificationPolicy::Final,
                        }],
                        state_updates: Vec::new(),
                        expectations: Vec::new(),

                        goal: None,
                    }),
                    WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up => {
                        Ok(DecisionPlan {
                            disposition: DecisionDisposition::Reply,
                            intents: vec![CognitiveIntent::reply(
                                conversation_id,
                                MessageContent::text("好"),
                            )],
                            state_updates: Vec::new(),
                            expectations: Vec::new(),

                            goal: None,
                        })
                    }
                    _ => Ok(DecisionPlan::silent()),
                }
            })
        }
    }

    /// An action port whose tool always fails, so an expectation of success
    /// cannot be met.
    #[derive(Debug, Default)]
    struct FailingToolPort;

    impl ActionPort for FailingToolPort {
        fn execute_expression<'a>(
            &'a self,
            _action: &'a crate::SpeakAction,
        ) -> crate::ExpressionPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ExpressionOutcome::Delivered {
                    external_reference: Some("cli-message:1".to_owned()),
                    message_id: None,
                    conversation_id: None,
                }))
            })
        }

        fn execute_act<'a>(&'a self, tool: &'a crate::ActAction) -> crate::ActPortFuture<'a> {
            Box::pin(async move {
                Ok(crate::PortAnswer::Outcome(ActOutcome::ToolFailed {
                    operation: tool.tool_name.clone(),
                    error_category: "network".to_owned(),
                    detail: "timeout".to_owned(),
                }))
            })
        }
    }

    #[test]
    fn a_met_expectation_reaches_the_next_round() {
        // A tool failure is visible in the event. What is *not* visible is
        // "the thing I was waiting for never arrived" — that only exists if the
        // expectation's resolution travels back into the task.
        let outcome = run_expectation_probe(crate::executive::ExpectedEventPattern::ToolFailed {
            operation: "web.search".to_owned(),
        });
        assert_eq!(outcome.len(), 2, "two rounds: the tool, then its follow-up");
        assert!(outcome[0].is_empty(), "the first round has no history");
        assert_eq!(
            outcome[1].len(),
            2,
            "attempt plus observation: {:?}",
            outcome[1]
        );
        assert_eq!(outcome[1][0], "web.search");
        assert!(
            outcome[1][1].contains("如期发生"),
            "a met expectation must say so: {}",
            outcome[1][1]
        );
    }

    /// A task that stops producing events settles what it was still waiting
    /// for, and frees the quota it held.
    ///
    /// This is the case wall-clock deadlines cannot cover: the expectation is
    /// still valid when the task ends, and nothing else will ever be observed
    /// against it.
    #[test]
    fn a_finished_task_settles_the_expectations_it_left_open() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_services(CoreServices::with_model(ThreeStepModel));
        let event = message_event(conversation_id);
        let expectation = crate::executive::Expectation::new(
            crate::ActionId::new(),
            crate::executive::ExpectedEventPattern::ToolCompleted {
                operation: "never.happens".to_owned(),
            },
            0.9,
            // No deadline: only the end of the task can settle it.
            None,
        );
        assert_eq!(runtime.register_expectation(&event, expectation), Ok(true));
        block_on(handle.submit(event)).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));
        assert!(
            runtime
                .executive()
                .snapshot()
                .pending_expectations
                .is_empty(),
            "a task that ended must not leave expectations holding quota"
        );
        assert!(!runtime.has_working_memory());
    }

    /// Runs a two-round tool task with one expectation registered on the first
    /// root, and returns what each round could see.
    fn run_expectation_probe(pattern: crate::executive::ExpectedEventPattern) -> Vec<Vec<String>> {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        let probe = Arc::new(ExpectationProbe::default());
        runtime.install_services(CoreServices::new(
            Arc::clone(&probe) as Arc<dyn ModelBackend>
        ));
        let event = message_event(conversation_id);
        let expectation = crate::executive::Expectation::new(
            crate::ActionId::new(),
            pattern,
            0.9,
            // Far enough out that it is still pending when the tool round runs.
            Some(Utc::now() + chrono::Duration::hours(1)),
        );
        assert_eq!(runtime.register_expectation(&event, expectation), Ok(true));
        block_on(handle.submit(event)).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        let driven = block_on(drain(
            &mut runtime,
            &arbiter,
            &FailingToolPort,
            &mut observer,
        ));
        assert_eq!(driven, 2, "the tool round and its follow-up");
        let rounds = probe
            .rounds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        rounds.clone()
    }

    #[test]
    fn expectations_cannot_be_registered_for_a_finished_task() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_services(CoreServices::with_model(ThreeStepModel));
        let event = message_event(conversation_id);
        block_on(handle.submit(event.clone())).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));
        // The task is over, so a late expectation could never be observed by
        // it and would only hold quota.
        let late = crate::executive::Expectation::new(
            crate::ActionId::new(),
            crate::executive::ExpectedEventPattern::EventType(EventType::IdleTick),
            0.5,
            None,
        );
        assert_eq!(runtime.register_expectation(&event, late), Ok(false));
    }

    /// A turn that requested no tool still ends. Tracking that end cannot lean
    /// on the tool-budget ledger, because such a turn never allocates an entry
    /// there — which is exactly how a late registration used to slip through.
    #[test]
    fn a_task_without_tool_rounds_also_stops_accepting_expectations() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        runtime.install_services(CoreServices::with_model(PlainReplyModel));
        let event = message_event(conversation_id);
        block_on(handle.submit(event.clone())).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        let driven = block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));
        assert_eq!(driven, 1, "one plain reply, no tool round");

        let late = crate::executive::Expectation::new(
            crate::ActionId::new(),
            crate::executive::ExpectedEventPattern::EventType(EventType::IdleTick),
            0.5,
            None,
        );
        assert_eq!(
            runtime.register_expectation(&event, late),
            Ok(false),
            "a finished task must refuse late expectations even without a tool round"
        );
    }

    /// Answers every message directly; never asks for a tool.
    #[derive(Debug, Clone, Copy)]
    struct PlainReplyModel;

    impl ModelBackend for PlainReplyModel {
        fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move {
                let WorldEventKind::MessageReceived(message) = input.event.kind() else {
                    return Ok(DecisionPlan::silent());
                };
                Ok(DecisionPlan {
                    disposition: DecisionDisposition::Reply,
                    intents: vec![CognitiveIntent::reply(
                        message.conversation_id,
                        MessageContent::text("好"),
                    )],
                    state_updates: Vec::new(),
                    expectations: Vec::new(),

                    goal: None,
                })
            })
        }
    }

    #[test]
    fn observed_mode_consumes_events_without_a_planner() {
        let conversation_id = ConversationId::new();
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        let mut observer = Recorder::default();
        let driven = block_on(drain_observed(&mut runtime, &mut observer));
        assert_eq!(driven, 1);
        assert!(matches!(
            observer.turns.as_slice(),
            [TurnOutcome::Planned { .. }]
        ));
        assert_eq!(observer.turn_ends, 1);
        // **没有规划器就没有表达闸门，也就没有冲动读数。** 这一格必须是 `None`
        // 而不是某个默认取值：落库时它是 SQL `NULL`，读的人据此知道
        // 「这一轮没问过她」——把它写成 `no_impulse` 就是把"没问过"读成
        // "问过了、她没想接"，而那正是这一列最容易骗人的地方。
        let replay = observer.replays[0]
            .as_ref()
            .expect("只观察的宿主也照样记一条回放（缺席本身是训练数据）");
        assert_eq!(
            replay.expression_disposition, None,
            "没走到表达闸门的一轮不带读数"
        );
    }

    /// **主动接触的投递结局分两种，而且分得对。**
    ///
    /// 宿主按这份回报记账：送达与"跨过边界却说不清"**都要吃掉冷却与配额**
    /// （否则一次结果不明的投递会被立刻重放，对方收到两条），但只有送达能落记忆、
    /// 能标记那个念头用过了。这条判据以前住在宿主里（`proactive_chat` 拿
    /// `ReachOutDeliveryOutcome` 分三档），投递搬进 Core 之后它跟着搬到这里——
    /// 判错的方向是**重复发送**或**凭空写一条她其实没发过的记忆**。
    #[test]
    fn initiative_outcome_distinguishes_delivered_indeterminate_and_failed() {
        let person_id = PersonId::new();
        let plan =
            DecisionPlan::new(DecisionDisposition::Reply).with_intent(CognitiveIntent::proactive(
                person_id,
                MessageContent::text("在吗"),
                crate::ProactiveMotive::CheckIn,
                crate::SpeakMedium::Message,
            ));
        let receipt = || crate::executive::arbiter::ActionReceipt {
            action_id: None,
            idempotency_key: None,
            admitted_at: Utc::now(),
        };
        let executed = |outcome| {
            vec![ActionResult::Executed {
                receipt: receipt(),
                outcome: crate::executive::arbiter::ActionOutcome::Expression(outcome),
            }]
        };

        let delivered = initiative_outcome(
            &plan,
            &executed(ExpressionOutcome::Delivered {
                external_reference: None,
                message_id: None,
                conversation_id: None,
            }),
        )
        .expect("送达的主动接触必须有回报");
        assert_eq!(delivered.person_id, person_id);
        assert_eq!(delivered.motive, crate::ProactiveMotive::CheckIn);
        assert_eq!(delivered.delivered.as_deref(), Some("在吗"));
        assert!(delivered.confirms_delivery());

        let indeterminate = initiative_outcome(
            &plan,
            &executed(ExpressionOutcome::DeliveryIndeterminate {
                reason: "response channel cancelled".to_owned(),
                conversation_id: None,
            }),
        )
        .expect("结果不明同样要回报：它必须吃掉冷却，否则会被重放");
        assert!(!indeterminate.confirms_delivery());
        assert_eq!(indeterminate.delivered, None);

        assert!(
            initiative_outcome(
                &plan,
                &[ActionResult::Failed {
                    receipt: receipt(),
                    error: crate::ActionPortError::new("transport", true),
                }],
            )
            .is_none(),
            "确定没发出去的那一次什么都没发生，宿主那本账不该动"
        );
    }

    /// 台账 §6.2：Core 必须知道"这一轮她说了什么"。收口之后这句话是
    /// `is_turn_output` 这个**属性**，不再是 `SendMessage` 这个变体——主动接触
    /// 也是表达，但它不是本轮的产出，不能进这本账。
    #[test]
    fn only_the_turns_own_output_counts_as_a_delivered_reply() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let delivered = || ActionResult::Executed {
            receipt: crate::executive::arbiter::ActionReceipt {
                action_id: None,
                idempotency_key: None,
                admitted_at: Utc::now(),
            },
            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered {
                external_reference: None,
                message_id: None,
                conversation_id: Some(conversation_id),
            }),
        };

        let reply_plan = DecisionPlan::new(DecisionDisposition::Reply).with_intent(
            CognitiveIntent::reply(conversation_id, MessageContent::text("我在")),
        );
        assert_eq!(
            TurnReport::collect_delivered(&reply_plan, &[delivered()]),
            vec!["我在".to_owned()]
        );

        let reach_out_plan =
            DecisionPlan::new(DecisionDisposition::Reply).with_intent(CognitiveIntent::proactive(
                person_id,
                MessageContent::text("在吗"),
                crate::ProactiveMotive::CheckIn,
                crate::SpeakMedium::Message,
            ));
        assert!(
            TurnReport::collect_delivered(&reach_out_plan, &[delivered()]).is_empty(),
            "主动接触不是这一轮的产出，不能进 delivered_replies"
        );
    }

    // Neuro advisor decision point tests. The advisor now runs before dispatch,
    // so behavioral tests go through the driver; planned_report only records
    // the source already stored on the observation.

    struct StubAdvisor {
        should_speak: bool,
        probability: f32,
    }
    impl crate::TurnDecisionAdvisor for StubAdvisor {
        fn advise(&self, replay: &crate::TurnReplay) -> Option<crate::TurnAdvice> {
            assert!(
                replay.action_results == 0 && !replay.delivered,
                "advisor must see pre-decision features, not execution outcomes"
            );
            Some(crate::TurnAdvice {
                speak_probability: self.probability,
                should_speak: self.should_speak,
            })
        }
    }

    struct UnavailableAdvisor;
    impl crate::TurnDecisionAdvisor for UnavailableAdvisor {
        fn advise(&self, _replay: &crate::TurnReplay) -> Option<crate::TurnAdvice> {
            None
        }
    }

    /// Stands in for `[model.neuro] enabled = false`.
    struct DisabledConfigAdvisor;
    impl crate::TurnDecisionAdvisor for DisabledConfigAdvisor {
        fn advise(&self, _replay: &crate::TurnReplay) -> Option<crate::TurnAdvice> {
            None
        }
    }

    /// Stands in for a NeuroRuntime whose circuit breaker has tripped.
    struct TrippedBreakerAdvisor;
    impl crate::TurnDecisionAdvisor for TrippedBreakerAdvisor {
        fn advise(&self, _replay: &crate::TurnReplay) -> Option<crate::TurnAdvice> {
            None
        }
    }

    struct ReplyModel {
        conversation_id: ConversationId,
    }
    impl ModelBackend for ReplyModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            let conversation_id = self.conversation_id;
            Box::pin(async move {
                Ok(DecisionPlan::new(DecisionDisposition::Reply).with_intent(
                    CognitiveIntent::reply(conversation_id, MessageContent::text("在的")),
                ))
            })
        }
    }

    struct SilentModel;
    impl ModelBackend for SilentModel {
        fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
            Box::pin(async move { Ok(DecisionPlan::silent()) })
        }
    }

    fn make_test_obs() -> crate::runtime::RuntimeObservation {
        use crate::perception::attention::{
            AttentionDisposition, AttentionReason, AttentionResult,
        };
        use crate::state::working::StateUpdate;
        crate::runtime::RuntimeObservation {
            event_id: crate::EventId::new(),
            trace_id: crate::EventId::new(),
            root_event_id: crate::EventId::new(),
            event_type: crate::perception::event::EventType::MessageReceived,
            scope: crate::EventScope::Global,
            priority: crate::perception::event::EventPriority::Normal,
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
            stages: Default::default(),
            expression_disposition: None,
            neuro_decision: None,
        }
    }

    fn drive_with_model_and_advisor(
        conversation_id: ConversationId,
        model: Arc<dyn ModelBackend>,
        advisor: Option<Arc<dyn crate::TurnDecisionAdvisor>>,
    ) -> Recorder {
        drive_with_model_advisor_and_quiet(conversation_id, model, advisor, None)
    }

    fn drive_with_model_advisor_and_quiet(
        conversation_id: ConversationId,
        model: Arc<dyn ModelBackend>,
        advisor: Option<Arc<dyn crate::TurnDecisionAdvisor>>,
        quiet: Option<Arc<dyn crate::QuietSpeakGate>>,
    ) -> Recorder {
        let (handle, mut runtime) =
            CognitiveRuntime::new(RuntimeConfig::default()).expect("runtime");
        let mut services = CoreServices::new(model);
        if let Some(advisor) = advisor {
            services = services.with_neuro_advisor(advisor);
        }
        if let Some(quiet) = quiet {
            services = services.with_quiet_speak_gate(quiet);
        }
        runtime.install_services(services);
        block_on(handle.submit(message_event(conversation_id))).expect("submit");
        let arbiter = arbiter();
        let mut observer = Recorder {
            replying_allowed: true,
            ..Recorder::default()
        };
        block_on(drain(&mut runtime, &arbiter, &ImmediatePort, &mut observer));
        observer
    }

    struct SuppressingQuietGate;
    impl crate::QuietSpeakGate for SuppressingQuietGate {
        fn consult(&self, _event: &WorldEvent) -> crate::QuietConsult {
            crate::QuietConsult::suppress_turn()
        }
    }

    #[test]
    fn neuro_no_advisor_uses_rules() {
        let obs = make_test_obs();
        let plan = DecisionPlan::new(crate::DecisionDisposition::Reply);
        let report = planned_report(obs, &plan, vec![], vec![]);
        let replay = report.replay.as_ref().unwrap();
        assert_eq!(replay.chosen_action, "silent");
        assert_eq!(replay.decision_source.as_deref(), Some("rules"));
        assert_eq!(replay.decision_reason.as_deref(), Some("no_advisor"));
    }

    #[test]
    fn neuro_unavailable_advisor_uses_rules() {
        let conversation_id = ConversationId::new();
        let observer = drive_with_model_and_advisor(
            conversation_id,
            Arc::new(ReplyModel { conversation_id }),
            Some(Arc::new(UnavailableAdvisor) as Arc<dyn crate::TurnDecisionAdvisor>),
        );
        let replay = observer.replays[0].as_ref().expect("replay");
        assert_eq!(replay.chosen_action, "speak");
        assert_eq!(replay.decision_source.as_deref(), Some("rules"));
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some("advisor_unavailable")
        );
        assert_eq!(observer.delivered[0], vec!["在的".to_owned()]);
    }

    #[test]
    fn neuro_disabled_config_uses_rules() {
        let conversation_id = ConversationId::new();
        let observer = drive_with_model_and_advisor(
            conversation_id,
            Arc::new(ReplyModel { conversation_id }),
            Some(Arc::new(DisabledConfigAdvisor) as Arc<dyn crate::TurnDecisionAdvisor>),
        );
        let replay = observer.replays[0].as_ref().expect("replay");
        assert_eq!(replay.chosen_action, "speak");
        assert_eq!(replay.decision_source.as_deref(), Some("rules"));
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some("advisor_unavailable")
        );
    }

    #[test]
    fn neuro_tripped_breaker_uses_rules() {
        let conversation_id = ConversationId::new();
        let observer = drive_with_model_and_advisor(
            conversation_id,
            Arc::new(ReplyModel { conversation_id }),
            Some(Arc::new(TrippedBreakerAdvisor) as Arc<dyn crate::TurnDecisionAdvisor>),
        );
        let replay = observer.replays[0].as_ref().expect("replay");
        assert_eq!(replay.chosen_action, "speak");
        assert_eq!(replay.decision_source.as_deref(), Some("rules"));
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some("advisor_unavailable")
        );
    }

    #[test]
    fn neuro_advisor_does_not_invent_a_reply() {
        let observer = drive_with_model_and_advisor(
            ConversationId::new(),
            Arc::new(SilentModel),
            Some(Arc::new(StubAdvisor {
                should_speak: true,
                probability: 0.9,
            }) as Arc<dyn crate::TurnDecisionAdvisor>),
        );
        let replay = observer.replays[0].as_ref().expect("replay");
        assert_eq!(replay.chosen_action, "silent");
        assert!(
            observer.delivered[0].is_empty(),
            "neuro speak must not invent template text"
        );
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some("advisor_spoke_without_generation")
        );
    }

    #[test]
    fn neuro_advisor_allows_planned_reply() {
        let conversation_id = ConversationId::new();
        let observer = drive_with_model_and_advisor(
            conversation_id,
            Arc::new(ReplyModel { conversation_id }),
            Some(Arc::new(StubAdvisor {
                should_speak: true,
                probability: 0.9,
            }) as Arc<dyn crate::TurnDecisionAdvisor>),
        );
        let replay = observer.replays[0].as_ref().expect("replay");
        assert_eq!(replay.chosen_action, "speak");
        assert_eq!(observer.delivered[0], vec!["在的".to_owned()]);
        assert_eq!(replay.decision_source.as_deref(), Some("neuro"));
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some("advisor_confirmed_speak")
        );
    }

    #[test]
    fn neuro_advisor_suppresses_planned_reply() {
        let conversation_id = ConversationId::new();
        let observer = drive_with_model_and_advisor(
            conversation_id,
            Arc::new(ReplyModel { conversation_id }),
            Some(Arc::new(StubAdvisor {
                should_speak: false,
                probability: 0.1,
            }) as Arc<dyn crate::TurnDecisionAdvisor>),
        );
        let replay = observer.replays[0].as_ref().expect("replay");
        assert_eq!(replay.chosen_action, "silent");
        assert!(
            observer.delivered[0].is_empty(),
            "neuro silent must suppress the reply before dispatch"
        );
        assert_eq!(replay.decision_source.as_deref(), Some("neuro"));
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some("advisor_overrode_speak")
        );
    }

    #[test]
    fn neuro_advisor_does_not_override_initiative() {
        let person_id = PersonId::new();
        let conversation_id = ConversationId::new();
        let mut obs = make_test_obs();
        obs.neuro_decision = Some(crate::neuro_advisor::NeuroDecisionRecord {
            source: crate::neuro_advisor::NeuroDecisionSource::Rules,
            reason: crate::neuro_advisor::NeuroDecisionReason::NonSpeakSilentAction,
        });
        let plan =
            DecisionPlan::new(DecisionDisposition::Reply).with_intent(CognitiveIntent::proactive(
                person_id,
                MessageContent::text("在吗"),
                crate::ProactiveMotive::CheckIn,
                crate::SpeakMedium::Message,
            ));
        let actions = vec![ActionResult::Executed {
            receipt: crate::executive::arbiter::ActionReceipt {
                action_id: None,
                idempotency_key: None,
                admitted_at: Utc::now(),
            },
            outcome: ActionOutcome::Expression(ExpressionOutcome::Delivered {
                external_reference: None,
                message_id: None,
                conversation_id: Some(conversation_id),
            }),
        }];
        let report = planned_report(obs, &plan, actions, vec![]);
        let replay = report.replay.as_ref().unwrap();
        assert_eq!(replay.chosen_action, "initiative");
        assert_eq!(replay.decision_source.as_deref(), Some("rules"));
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some("non_speak_silent_action")
        );
    }

    #[test]
    fn quiet_commitment_suppresses_planned_reply_before_dispatch() {
        let conversation_id = ConversationId::new();
        let observer = drive_with_model_advisor_and_quiet(
            conversation_id,
            Arc::new(ReplyModel { conversation_id }),
            None,
            Some(Arc::new(SuppressingQuietGate) as Arc<dyn crate::QuietSpeakGate>),
        );
        let replay = observer.replays[0].as_ref().expect("replay");
        assert_eq!(replay.chosen_action, "silent");
        assert!(
            observer.delivered[0].is_empty(),
            "quiet commitment must drop the speak before dispatch"
        );
        assert_eq!(replay.decision_source.as_deref(), Some("rules"));
        assert_eq!(
            replay.decision_reason.as_deref(),
            Some(crate::QUIET_COMMITMENT_REASON)
        );
    }
}
