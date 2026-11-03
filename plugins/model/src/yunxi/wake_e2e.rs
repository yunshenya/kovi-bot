//! **宿主端全链路证据：从离线念头一路走到投递，再回流进下一轮判定。**
//!
//! 这条链此前只有分段证据，没有一条用例把它串起来：
//!
//! | 段 | 此前的证据 | 位置 |
//! |---|---|---|
//! | Core 想出念头并发出唤醒请求 | `offline_thinking_emits_a_host_wake_request_once_per_claim` | `yunxi-core` |
//! | 宿主路由 / 重试 / 取消唤醒请求 | `thought_wake_routes_to_person_direct_conversation_once` 等 | `autonomous` |
//! | Core 的规划、动作与反馈 | `delivered_message_feedback_is_valid_and_updates_working_state` 等 | `yunxi-core` |
//!
//! 三段各自的网都是真的，但**段与段之间的接缝没有网**：把 `run_wake_requests`
//! 里的"接纳即确认"改掉、把 tick 事件的作用域写错、或者让投递不再回流，三段
//! 的单测都照样全绿，因为每一段都只喂自己构造的输入。这个模块补的就是那条缝。
//!
//! 走法是生产的顺序，且**每一步都用生产那个函数**，不在测试里重搭：
//!
//! ```text
//! ① 复盘节拍想出来的离线念头
//! ② WakeRequest（Core 队列，handle.drain_wake_requests）
//! ③ 宿主调度器：入队 → 到期取出 → 认领会话（autonomous::*）
//! ④ AutonomousConversationTick（bridge::autonomous_tick_event，生产构造点）
//! ⑤ Core 接纳 → 宿主确认唤醒（"接纳即确认"，见第二条用例）
//! ⑥ 表达闸门 → 规划器 → ActionPort
//! ⑦ MessageSent / ActionSucceeded
//! ⑧ 下一轮：她自己的冷却把模型拦在门外（反馈真的回流了）
//! ```
//!
//! 两件事在这里被钉死，因为它们都是**架构决定而不是缺陷**：
//!
//! 1. **唤醒不是强制开口。** `WakeRequest` 只是请求；放不放模型过去仍由表达闸门判。
//!    第一条用例的最后一轮就是"同一批读数、第二次 tick，一次模型调用都不花"。
//! 2. **确认之后不再回头。** tick 被 Core 接纳的那一刻唤醒就被确认；此后
//!    规划器/模型失败走的是宿主 autonomous claim 的有限重试，**不会**把同一个
//!    `WakeRequest` 放回 Core 队列。第二条用例钉这一点。

use super::autonomous::{self, AutonomousTickReadings, clear_registry, make_retry_due_for_test};
use super::bridge;
use crate::config::ProactiveConfig;
use chrono::{DateTime, Duration, Utc};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use yunxi_core::{
    ActionArbiter, ActionArbiterConfig, ActionPort, Admission, CognitiveIntent, CognitiveRuntime,
    ConversationId, ConversationKind, ConversationTurnDirective, CoreServices, DecisionDisposition,
    DecisionPlan, EnvironmentCapabilities, EventPriority, EventType, ExecutionTimer,
    ExecutiveReasonTag, ExpressionBrief, ExpressionMotive, ExpressionOutcome, ExpressionPortFuture,
    Memory, MemoryDraft, MemoryId, MemoryKind, MemoryQuery, MemoryScope, MemoryStore,
    MemoryStoreError, MemoryStoreFuture, MessageContent, MessageId, MessageReceivedEvent,
    ModelBackend, ModelBackendFuture, OpenLoop, OpenLoopDraft, OpenLoopId, OpenLoopKind,
    OpenLoopStore, OpenLoopStoreError, OpenLoopStoreFuture, Owner, PersonId,
    PlannedProcessingOutcome, Planner, PlannerInput, PortAnswer, ProactiveCandidate,
    ProactiveContext, ProactiveTuning, ProspectiveSignal, RuntimeConfig, RuntimeIngress,
    SpeakAction, SpeakTarget, TickKind, TickTuning, WorldEvent, WorldEventKind,
};

// ---------------------------------------------------------------------------
// 端口替身
//
// Core 的 store 端口在 `yunxi-core` 里有测试替身，但它们是 `#[cfg(test)]` 私有的，
// 跨 crate 拿不到。这里的三个替身只做这一条链路需要的事：给出一件到点的未结之事
// （离线念头的来源）、记下模型到底有没有被叫醒、以及真的把一句话投出去。
// ---------------------------------------------------------------------------

/// 召回恒返回一条记忆。
///
/// 它只是让 `think_offline` 的读库那一步成功——**唤醒压力来自未结之事**：
/// 记忆那条路的权重是 0.6，够不着 0.70 的唤醒门槛，这本身就是设计的形状
/// （"她记得"不该自己把宿主叫起来，"她手上还有件事没了"才该）。
struct RecallOnceMemoryStore;

impl MemoryStore for RecallOnceMemoryStore {
    fn remember<'a>(&'a self, draft: &'a MemoryDraft) -> MemoryStoreFuture<'a, Memory> {
        Box::pin(async move {
            Memory::from_draft(MemoryId::new(), draft, Utc::now()).map_err(|error| {
                MemoryStoreError::InvalidRequest {
                    reason: error.to_string(),
                }
            })
        })
    }

    fn recall<'a>(&'a self, query: &'a MemoryQuery) -> MemoryStoreFuture<'a, Vec<Memory>> {
        Box::pin(async move {
            let draft = MemoryDraft::new(
                query.scope(),
                MemoryKind::Fact,
                "他说过今晚告诉我面试结果",
                Utc::now(),
            )
            .expect("valid test memory draft");
            Ok(vec![
                Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("valid test memory"),
            ])
        })
    }

    fn forget(&self, _scope: MemoryScope, _id: MemoryId) -> MemoryStoreFuture<'_, bool> {
        Box::pin(async { Ok(false) })
    }
}

/// 一件（或几件）已经躺在库里的未结之事。
///
/// `defer` / `resolve` / `cancel` 在两条用例里都不会被走到；它们返回明确的
/// `NotFound` 而不是 `unimplemented!()`，因为一处静默的 panic 会把"这条路径
/// 没被覆盖"伪装成"用例失败了"。
struct DueOpenLoopStore {
    loops: Vec<OpenLoop>,
}

impl DueOpenLoopStore {
    fn find(&self, id: OpenLoopId) -> Result<OpenLoop, OpenLoopStoreError> {
        self.loops
            .iter()
            .find(|open_loop| open_loop.id() == id)
            .cloned()
            .ok_or(OpenLoopStoreError::NotFound { id })
    }
}

impl OpenLoopStore for DueOpenLoopStore {
    fn create<'a>(&'a self, draft: &'a OpenLoopDraft) -> OpenLoopStoreFuture<'a, OpenLoop> {
        Box::pin(async move {
            OpenLoop::from_draft(OpenLoopId::new(), draft, Utc::now()).map_err(|error| {
                OpenLoopStoreError::InvalidRequest {
                    reason: error.to_string(),
                }
            })
        })
    }

    fn get<'a>(&'a self, id: OpenLoopId) -> OpenLoopStoreFuture<'a, Option<OpenLoop>> {
        Box::pin(async move { Ok(self.loops.iter().find(|item| item.id() == id).cloned()) })
    }

    fn list<'a>(
        &'a self,
        owner: &'a Owner,
        _limit: usize,
    ) -> OpenLoopStoreFuture<'a, Vec<OpenLoop>> {
        Box::pin(async move {
            Ok(self
                .loops
                .iter()
                .filter(|open_loop| open_loop.owner() == *owner)
                .cloned()
                .collect())
        })
    }

    fn claim_due(
        &self,
        _now: DateTime<Utc>,
        _limit: usize,
    ) -> OpenLoopStoreFuture<'_, Vec<OpenLoop>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn defer(
        &self,
        id: OpenLoopId,
        _due_at: Option<DateTime<Utc>>,
        _now: DateTime<Utc>,
    ) -> OpenLoopStoreFuture<'_, OpenLoop> {
        Box::pin(async move { self.find(id) })
    }

    fn resolve(&self, id: OpenLoopId, _now: DateTime<Utc>) -> OpenLoopStoreFuture<'_, OpenLoop> {
        Box::pin(async move { self.find(id) })
    }

    fn cancel(&self, id: OpenLoopId, _now: DateTime<Utc>) -> OpenLoopStoreFuture<'_, OpenLoop> {
        Box::pin(async move { self.find(id) })
    }

    fn recover_stale_triggered(
        &self,
        _now: DateTime<Utc>,
        _limit: usize,
    ) -> OpenLoopStoreFuture<'_, usize> {
        Box::pin(async { Ok(0) })
    }
}

/// 只是让 `CoreServices` 有一个模型端口。真正被调用的规划器在 `with_planner`
/// 那一侧（见 [`TickRecordingModel`]）。
struct UnusedModel;

impl ModelBackend for UnusedModel {}

/// 记下**模型到底有没有被叫醒**，以及每一次它看到的规划输入。
///
/// 这是"表达提案有没有进入模型复核"的证据面：普通的 Speak/Wait/Silence 都
/// 应带着同一份提案进入；只有 Core 的硬拒绝会在模型调用之前返回。
#[derive(Default, Clone)]
struct TickRecordingModel {
    calls: Arc<AtomicUsize>,
    inputs: Arc<Mutex<Vec<PlannerInput>>>,
}

impl TickRecordingModel {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// 最近一次进规划时的表达约束（`None` = 模型没被叫醒，或那一轮没带提案）。
    fn last_expression(&self) -> Option<ExpressionBrief> {
        self.inputs
            .lock()
            .expect("planner input lock")
            .last()
            .and_then(|input| {
                input
                    .expression_proposal
                    .as_ref()
                    .map(|proposal| proposal.brief().clone())
            })
    }
}

impl ModelBackend for TickRecordingModel {
    fn plan<'a>(&'a self, input: &'a PlannerInput) -> ModelBackendFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inputs
            .lock()
            .expect("planner input lock")
            .push(input.clone());
        Box::pin(async move {
            // 这条链只关心自主回合；其余事件一律沉默。
            let WorldEventKind::AutonomousConversationTick(_) = input.event.kind() else {
                return Ok(DecisionPlan::silent());
            };
            // 落点由 Core 判定给出、由事件作用域带着走，措辞由模型给。
            let Some(conversation_id) = input.event.scope().conversation_id() else {
                return Ok(DecisionPlan::silent());
            };
            Ok(DecisionPlan {
                disposition: DecisionDisposition::Reply,
                intents: vec![CognitiveIntent::reply(
                    conversation_id,
                    MessageContent::text("刚才那件事，我一直替你记着"),
                )],
                state_updates: Vec::new(),
                expectations: Vec::new(),
                goal: None,
            })
        })
    }
}

/// 真的把话投出去，并带回来一个 `MessageId`。
///
/// `MessageSent` 与 `ActionSucceeded` 两个事件都只从这个返回值派生（见
/// `yunxi-core` 的 `message_sent_event`），所以它同时是"她真的开口了"与
/// "宿主账本上记了一笔"的唯一生产者。
#[derive(Default)]
struct DeliveryRecordingPort {
    deliveries: Mutex<Vec<(String, MessageId)>>,
}

impl DeliveryRecordingPort {
    fn delivered(&self) -> Vec<(String, MessageId)> {
        self.deliveries
            .lock()
            .expect("delivery recorder lock")
            .clone()
    }
}

impl ActionPort for DeliveryRecordingPort {
    fn execute_expression<'a>(&'a self, speak: &'a SpeakAction) -> ExpressionPortFuture<'a> {
        Box::pin(async move {
            let message_id = MessageId::new();
            self.deliveries
                .lock()
                .expect("delivery recorder lock")
                .push((speak.content.as_text().to_owned(), message_id));
            Ok(PortAnswer::Outcome(ExpressionOutcome::Delivered {
                external_reference: Some("e2e-delivery".to_owned()),
                message_id: Some(message_id),
                conversation_id: speak.conversation_id(),
            }))
        })
    }
}

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

/// 一条安静的入站消息：它让这一拍认得"这一摊事是谁的"，也把会话建进工作状态。
/// `addressed_to_agent: false` 是刻意的——这一条链路里没有"谁在跟她说话"。
fn ambient_inbound(conversation_id: ConversationId, sender: PersonId) -> WorldEvent {
    WorldEvent::message_received(
        EventPriority::High,
        MessageReceivedEvent {
            message_id: MessageId::new(),
            conversation_id,
            sender,
            content: MessageContent::text("在吗"),
            reply_to: None,
            timestamp: Utc::now(),
            conversation_kind: ConversationKind::Direct,
            addressed_to_agent: false,
            replies_to_agent: false,
            continuation_to_agent: false,
            stop_requested: false,
            explicit_request: false,
            visible_reply_allowed: true,
        },
    )
}

/// 一个 Core 运行时：一件到点且没做完的事，加上可观察的模型与读库端口。
fn core_runtime(
    config: RuntimeConfig,
    conversation_id: ConversationId,
    now: DateTime<Utc>,
) -> (CognitiveRuntime, RuntimeIngress, TickRecordingModel) {
    let draft = OpenLoopDraft::new(
        Owner::Conversation(conversation_id),
        OpenLoopKind::FollowUp,
        "他说过今晚告诉我面试结果",
    )
    .expect("valid open-loop draft")
    .with_salience(100)
    .expect("valid salience")
    .with_due_at(Some(now - Duration::hours(1)));
    let open_loop = OpenLoop::from_draft(OpenLoopId::new(), &draft, now - Duration::hours(2))
        .expect("valid open loop");
    let services = CoreServices::new(Arc::new(UnusedModel))
        .with_memory(Arc::new(RecallOnceMemoryStore))
        .with_open_loops(Arc::new(DueOpenLoopStore {
            loops: vec![open_loop],
        }));
    let (handle, runtime) =
        CognitiveRuntime::new_with_services(config, services).expect("runtime builds");
    let model = TickRecordingModel::default();
    let runtime = runtime.with_planner(Planner::from_model(model.clone()));
    (runtime, handle, model)
}

/// 一次 tick 回合的完整结果。
struct TickTurn {
    event_id: yunxi_core::EventId,
    admission: Option<Admission>,
    outcome: PlannedProcessingOutcome,
}

/// 一个能力齐全、且声明了执行计时器的仲裁者：与生产宿主同一份声明口径。
fn arbiter() -> ActionArbiter {
    ActionArbiter::new(
        ActionArbiterConfig::default()
            .with_capabilities(EnvironmentCapabilities::all())
            .with_execution_timer(ExecutionTimer::Declared),
    )
}

/// 她这一轮想开口的理由（"有一条到点还没做完的跟进"）。
fn grounded_readings(person_id: PersonId) -> AutonomousTickReadings {
    AutonomousTickReadings {
        context: Some(ProactiveContext::new(100, 0, 0).expect("valid context")),
        candidate: Some(
            ProactiveCandidate::new(Some(person_id), 70, 60, 80, 40, 26)
                .expect("valid candidate")
                .with_prospective_signal(Some(
                    ProspectiveSignal::new(OpenLoopId::new(), 90, true).expect("valid signal"),
                )),
        ),
        tuning: Some(ProactiveTuning::default()),
        activity: None,
    }
}

/// 把一件 tick 事件交给 Core：生产路径是"先 submit 拿接纳结果，再由驱动消费它"。
async fn run_tick(
    handle: &RuntimeIngress,
    runtime: &mut CognitiveRuntime,
    event: WorldEvent,
    port: &dyn ActionPort,
) -> TickTurn {
    let event_id = event.id();
    // 生产入口 `CoreBridge::submit_autonomous_conversation_tick` 做的就是这一步。
    let admission = handle
        .submit(event)
        .await
        .expect("tick must be a valid event");
    let (processed, outcome) = runtime
        .process_next_with_planner_and_actions_with_event(&arbiter(), port)
        .await
        .expect("the queued tick must be consumed");
    assert_eq!(processed.id(), event_id, "消费到的必须是刚提交的那一件");
    TickTurn {
        event_id,
        admission: Some(admission),
        outcome: outcome.expect("a tick turn must not fail planning here"),
    }
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

/// **① 离线念头 → ② 唤醒请求 → ③ 宿主调度 → ④ tick → ⑤ 接纳 → ⑥ 闸门/规划/动作
/// → ⑦ 反馈 → ⑧ 下一轮读到反馈并闭嘴。**
///
/// 逐步断言，每一步都用生产那个函数；最后一步刻意用**同一批读数**再走一次，
/// 好让"她这次没开口"只可能是她自己的反馈造成的。
// 这把锁是**跨测试串行化**用的（调度器注册表是进程级全局），整个用例期间必须持有；
// 用例内的任务不会去拿同一把锁，所以不存在"等自己"的死锁。
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_thought_wake_walks_the_whole_loop_and_closes_on_its_own_delivery() {
    let _guard = autonomous::REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_registry();

    let now = Utc::now();
    let conversation_id = ConversationId::new();
    let person_id = PersonId::new();
    let config = ProactiveConfig::default();
    let port = DeliveryRecordingPort::default();

    let (mut runtime, handle, model) = core_runtime(RuntimeConfig::default(), conversation_id, now);
    let _observed = runtime.process_event(ambient_inbound(conversation_id, person_id));

    // 登记这一步在生产里发生在**入站消息到达时**，而不是调度这一拍。
    //
    // 顺序不能反：`observe_inbound_from_person` 会取消该归属下**待处理**的唤醒
    // （"她刚说话了，之前那点想说的先作废"），所以生产里也必须是入站先到、
    // 唤醒后到——这正是 `run_wake_requests` 在每拍开头才 drain 的原因。
    autonomous::observe_inbound_from_person(
        conversation_id,
        ConversationKind::Direct,
        now,
        true,
        person_id,
    );

    // ①② 复盘节拍想出来的离线念头，把它自己折成一条宿主的唤醒请求。
    let reports = runtime.run_due_ticks(now + Duration::hours(7)).await;
    let reflection = reports
        .iter()
        .find(|report| report.kind() == TickKind::Reflection)
        .expect("这一拍必须跑到复盘");
    assert_eq!(
        reflection.wake_requests().len(),
        1,
        "高压力念头该恰好折出一条唤醒请求：{:?}",
        reflection.lines()
    );
    let mut drained = handle.drain_wake_requests();
    assert_eq!(drained.len(), 1, "Core 队列里该有那条请求");
    let wake = drained.pop().expect("one wake request");
    assert_eq!(wake.owner, Owner::Conversation(conversation_id));
    assert!(
        matches!(
            wake.reason,
            yunxi_core::WakeReason::ThoughtPressure {
                source: yunxi_core::ThoughtSource::OpenLoop
            }
        ),
        "唤醒的理由该是那件到点的事：{:?}",
        wake.reason
    );

    // ③ 宿主调度器：入队（同一条只进一次）→ 取出到期项 → 认领会话。
    assert!(autonomous::enqueue_wake_request(wake.clone()));
    assert!(
        !autonomous::enqueue_wake_request(wake.clone()),
        "同一去重键不该在宿主队列里排两次"
    );
    let due = autonomous::take_due_wake_requests(Utc::now(), 4);
    assert_eq!(due.len(), 1, "刚入队的唤醒在这一拍就该到期");
    let claim = autonomous::claim_wake_with_context(due[0].owner, &config, Utc::now())
        .expect("登记过的会话必须认领得到，否则这条唤醒就白想了");
    assert_eq!(claim.conversation_id, conversation_id);
    assert_eq!(claim.conversation_kind, ConversationKind::Direct);
    assert_eq!(claim.person_id, Some(person_id));

    // ④⑤ 带上宿主读数提交 tick，并在 Core 接纳的这一刻确认唤醒。
    let tick = bridge::autonomous_tick_event(
        claim.conversation_id,
        claim.conversation_kind,
        claim.person_id,
        claim.token,
        grounded_readings(person_id),
    );
    let first = run_tick(&handle, &mut runtime, tick, &port).await;
    assert_eq!(
        first.admission,
        Some(Admission::Accepted),
        "Core 的队列该接纳这件低优先级 tick"
    );
    // 宿主在这一刻确认 Core 的唤醒请求——确认本身的可观察后果（去重解锁）由
    // 第二条用例单独钉，这里只走生产的顺序。
    handle.acknowledge_wake_request(&wake.dedupe_key);

    // ⑥ 表达提案进入复核 + 规划器被叫醒，而且带着"为什么找这个人"的约束。
    assert_eq!(model.calls(), 1, "有据可依的一轮就该真的想一想");
    let brief = model
        .last_expression()
        .expect("进入复核的那一轮必须带着表达提案进规划");
    assert_eq!(brief.motive(), ExpressionMotive::FollowUp);
    assert_eq!(brief.target(), SpeakTarget::Conversation(conversation_id));

    // ⑦ 动作真的过了 ActionPort，并回灌成 MessageSent / ActionSucceeded。
    let PlannedProcessingOutcome::Planned {
        plan,
        actions,
        feedback,
        ..
    } = &first.outcome
    else {
        panic!("这一轮必须正常规划：{:?}", first.outcome);
    };
    assert_eq!(plan.disposition, DecisionDisposition::Reply);
    assert!(!actions.is_empty(), "计划里的回复该变成一次动作");
    assert!(
        feedback
            .iter()
            .any(|item| item.event_type == EventType::MessageSent),
        "投递成真该回灌一条 MessageSent：{feedback:?}"
    );
    assert!(
        feedback
            .iter()
            .any(|item| item.event_type == EventType::ActionSucceeded),
        "投递成真该回灌一条 ActionSucceeded：{feedback:?}"
    );
    let delivered = port.delivered();
    assert_eq!(delivered.len(), 1, "她这一轮只说了一句");
    assert_eq!(delivered[0].0, "刚才那件事，我一直替你记着");

    // 反馈确实落进了工作状态：下一轮读到的是"她刚在这个会话里说过话"。
    let snapshot = runtime
        .state()
        .conversation(conversation_id)
        .expect("这一轮之后会话还在工作状态里");
    assert_eq!(snapshot.last_message_id, Some(delivered[0].1));
    assert!(
        snapshot.last_bot_action_at.is_some(),
        "投递成真该在会话状态上留下她自己的动作时刻"
    );

    // ⑦′ 宿主按 Core 的结束语给会话续上下一拍（`finish_claim_token`）。
    autonomous::finish_claim_token(
        claim.conversation_id,
        claim.token,
        Utc::now(),
        true,
        ConversationTurnDirective::Wait,
        &config,
    );

    // ⑧ 下一轮**又是一次自思考**：复盘节拍再把那件事想一遍，于是又来一条唤醒。
    //
    // 这条刻意走完整的宿主调度（入队 → 到期取出 → 认领），而不是直接造一件 tick：
    // 要证的就是"自唤醒再来一次也一样"——唤醒请求可以再来，**开口与否仍由闸门判**。
    let second_reports = runtime.run_due_ticks(now + Duration::hours(13)).await;
    let second_reflection = second_reports
        .iter()
        .find(|report| report.kind() == TickKind::Reflection)
        .expect("第二拍复盘");
    assert_eq!(
        second_reflection.wake_requests().len(),
        1,
        "同一件没做完的事该再唤醒一次：{:?}",
        second_reflection.lines()
    );
    let second_wake = handle.drain_wake_requests().pop().expect("第二条唤醒请求");
    assert_eq!(
        second_wake.dedupe_key, wake.dedupe_key,
        "还是那件事，不是新冒出来的一件"
    );
    assert!(autonomous::enqueue_wake_request(second_wake.clone()));
    let second_due = autonomous::take_due_wake_requests(Utc::now(), 4);
    assert_eq!(second_due.len(), 1);
    let second_claim =
        autonomous::claim_wake_with_context(second_due[0].owner, &config, Utc::now())
            .expect("第二拍应当还能认领这段会话");
    assert_ne!(
        second_claim.token, claim.token,
        "新的一拍必须是新租约，否则旧结果能放掉新认领"
    );

    let second_calls = model.calls();
    let second = run_tick(
        &handle,
        &mut runtime,
        bridge::autonomous_tick_event(
            second_claim.conversation_id,
            second_claim.conversation_kind,
            second_claim.person_id,
            second_claim.token,
            grounded_readings(person_id),
        ),
        &port,
    )
    .await;
    assert_eq!(
        second.admission,
        Some(Admission::Accepted),
        "闸门判沉默不等于事件被拒：这一拍照常被接纳"
    );
    handle.acknowledge_wake_request(&second_wake.dedupe_key);

    let PlannedProcessingOutcome::Planned {
        plan: second_plan,
        actions: second_actions,
        feedback: second_feedback,
        ..
    } = &second.outcome
    else {
        panic!("判沉默的一轮仍然是一个正常回合：{:?}", second.outcome);
    };
    assert_eq!(
        second_plan.disposition,
        DecisionDisposition::Silent,
        "**她这次不会被叫醒**：上一轮投递产生的 `ActionSucceeded` 已经在她 Executive \
         名下记了一笔开口，冷却因此生效——唤醒请求从来没有强制开口的权力"
    );
    assert!(second_actions.is_empty(), "她这一轮不该产出任何动作");
    assert!(second_feedback.is_empty(), "没有动作就没有反馈事件");
    assert_eq!(
        model.calls(),
        second_calls,
        "闸门该在这一轮把她自己拦在门外——一次模型调用都不花"
    );
    assert_eq!(port.delivered().len(), 1, "她这一轮不该再说第二句话");

    // 而且拦下她的理由是**她自己上一轮开的口**，不是别的什么闸门。
    let decision = runtime
        .executive()
        .snapshot()
        .recent_decisions
        .into_iter()
        .find(|record| record.event_id == second.event_id)
        .expect("判了沉默的回合必须在决策账本里留下理由");
    assert_eq!(decision.disposition, DecisionDisposition::Silent);
    assert!(
        decision
            .reason_tags
            .contains(&ExecutiveReasonTag::ExpressionCooldown),
        "理由该是「她刚开过口」，实际是：{:?}",
        decision.reason_tags
    );

    clear_registry();
}

/// **群聊动静自己换来的一次开口，真的会走到 Core 的回合里——而且她没有先回过谁。**
///
/// # 这条补的是哪条缝
///
/// `e82b560e` 让"一波群聊动静"能给一次自主开口的机会，`c9c1f483` 修掉它的节流粒度。
/// 两条都只在**会话生命周期**那一层有网（`crates/yunxi-core` 的 conversation 用例）。
/// 而从"生命周期说 due"到"Core 真的收到一件 tick 并处理它"这一段**没有网**：
/// 把 `observe_group_activity` 接错、把 tick 的会话种类写成 Direct、或者让
/// `claim_due_with_context` 对没有 outbound 的会话认领不到，那两条用例都照样全绿。
///
/// # 与上一条用例的关键差别
///
/// 上一条走的是"离线念头 → 唤醒请求"；这一条里**没有任何唤醒请求**，Core 那边
/// 也没有她想做的事——她收到的只有"这个群刚有人说过话"这个事实。所以这里要证的
/// 是：**宿主的群聊活动登记足够把一件 tick 送到 Core 面前**，而不是靠别的东西。
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_seeded_group_activity_burst_reaches_core_without_any_prior_reply() {
    let _guard = autonomous::REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_registry();

    let now = Utc::now();
    let conversation_id = ConversationId::new();
    let config = ProactiveConfig::default();

    let (mut runtime, handle, _model) =
        core_runtime(RuntimeConfig::default(), conversation_id, now);

    // ① 群聊活动登记。**刻意不调用 `observe_inbound_from_person`**：
    //    "她先跟谁说过话"正是这条链路以前的前置条件，这一条要证的就是它不再必要。
    autonomous::observe_group_activity(conversation_id, now - Duration::minutes(5));

    // ② 宿主调度器认出这段会话到期，且**认领得到**（没有 outbound 也要能认领，
    //    否则群聊自主开口在真实调度器上永远拿不到租约）。
    let claim = autonomous::claim_due_with_context(&config, now)
        .expect("群聊活动登记之后，调度器必须认领得到这段会话");
    assert_eq!(claim.conversation_id, conversation_id);
    assert_eq!(
        claim.conversation_kind,
        ConversationKind::Group,
        "登记成群的会话不能被当成私聊提交——那会绕开群聊那一侧的判定"
    );

    // ③ tick 进 Core：生产构造点，不是测试里手搭的事件。
    let turn = run_tick(
        &handle,
        &mut runtime,
        bridge::autonomous_tick_event(
            claim.conversation_id,
            claim.conversation_kind,
            claim.person_id,
            claim.token,
            AutonomousTickReadings::default(),
        ),
        &DeliveryRecordingPort::default(),
    )
    .await;
    assert_eq!(
        turn.admission,
        Some(Admission::Accepted),
        "没有读数不等于事件被拒：这一拍照常该被 Core 接纳"
    );

    // ④ 这一轮**确实真的走到 Core 并正常规划完**——这就是这条用例要接上的缝：
    //    在此之前只有"生命周期说 due"这一层有网，从 due 到 Core 真的处理掉这件
    //    tick 之间没有。
    //
    // **这里刻意不断言 `disposition == Silent`，也不断言 `state_updates` 里有指令。**
    // 两个都是实测出来的、与直觉相反的事实：
    //
    // 1. tick 不带读数时（`AutonomousTickReadings::default()`），
    //    `initiative_expression_gate` 按设计直接返回 `None`（"没有可判的依据，
    //    表达闸门不参与"，见该函数文档），于是这一轮**绕过表达闸门**、只由注意
    //    闸门放行——模型想说什么就说什么。判据不在 Core 这一侧；
    // 2. 会话指令只在**沉默**那一支写（`autonomous_or_silent_plan`），而这里的
    //    记录用模型对任何 tick 都回 `Reply`，所以 `state_updates` 本来就是空的。
    //
    // 把任何一条写成断言，都是在假装存在一道并不存在的闸——那比没有网更坏。
    // 真正决定"这一波要不要再开一次口"的回写发生在宿主那一侧的
    // `finish_claim_token`（见第 ⑤ 步），所以下面验的是它。
    assert!(
        matches!(turn.outcome, PlannedProcessingOutcome::Planned { .. }),
        "这是一件正常回合：{:?}",
        turn.outcome
    );

    // ⑤ 回写之后，宿主按同一份生命周期收尾：**这一波机会用掉，同一波不再重开。**
    //    这是"她自己在判断"与"每条群消息都想一次"的分界，所以在端到端这条路上
    //    也要真的走一遍收尾，而不是只信生命周期那层单测。
    autonomous::finish_claim_token(
        claim.conversation_id,
        claim.token,
        Utc::now(),
        false,
        ConversationTurnDirective::Wait,
        &config,
    );
    assert!(
        autonomous::claim_due_with_context(&config, Utc::now() + Duration::seconds(30)).is_none(),
        "同一波动静评估过之后不该再认领一次——否则线上就是每条群消息都想一次"
    );

    clear_registry();
}

/// **唤醒请求在 tick 被宿主接纳时确认；此后的失败只重试宿主自己的 claim。**
///
/// 这条钉的是一个语义边界，而不是实现细节：确认之后 Core 那一侧就再没有
/// "这一条唤醒"了。模型/规划器再失败多少次，走的都是
/// `retry_claim_token`（宿主会话生命周期上带退避的有限重试），**不会**把同一个
/// `WakeRequest` 放回 Core 队列——否则一次上游故障会让同一件事在 Core 里
/// 反复"想"出来，而宿主那边的重试预算形同虚设。
///
/// "确认"这件事在这里靠**它自己的可观察后果**来验，不靠"再 drain 一次是空的"：
/// 队列 `drain` 本来就取空 `pending`，所以"再取一次是空的"在 `acknowledge` 被
/// 改成空操作时也照样成立（这一条是实测出来的：那样写等于没写）。真正读
/// `acknowledge` 的是**去重**——确认之前同一条去重键再也进不了队列，确认之后才行。
// 同一条用例：跨测试串行化的锁，见上一条用例的说明。
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn an_admitted_wake_is_acknowledged_and_a_later_failure_retries_the_host_claim_only() {
    let _guard = autonomous::REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_registry();

    let now = Utc::now();
    let conversation_id = ConversationId::new();
    let person_id = PersonId::new();
    let config = ProactiveConfig::default();

    // 这条用例要在一个**唤醒请求自己的寿命**（`expires_at = created_at + 1h`）
    // 之内做完"确认之前 / 确认之后"的对比，所以复盘节拍调成 10 分钟一拍；
    // 按默认的 6 小时，第一条请求早就自然过期了，那样的对比什么都证明不了。
    let fast_ticks = RuntimeConfig {
        ticks: TickTuning {
            reflection_interval: Duration::minutes(10),
            ..TickTuning::default()
        },
        ..RuntimeConfig::default()
    };
    let (mut runtime, handle, _model) = core_runtime(fast_ticks, conversation_id, now);
    let _observed = runtime.process_event(ambient_inbound(conversation_id, person_id));
    autonomous::observe_inbound_from_person(
        conversation_id,
        ConversationKind::Direct,
        now,
        true,
        person_id,
    );

    // 第一拍：Core 想出那件到点的事，宿主把它认领下来。
    let reports = runtime.run_due_ticks(now + Duration::hours(1)).await;
    let first = reports
        .iter()
        .find(|report| report.kind() == TickKind::Reflection)
        .expect("这一拍必须跑到复盘");
    assert_eq!(first.wake_requests().len(), 1, "这一拍该想出一件到点的事");
    let wake = handle
        .drain_wake_requests()
        .pop()
        .expect("Core 队列里该有唤醒请求");
    assert!(autonomous::enqueue_wake_request(wake.clone()));
    let due = autonomous::take_due_wake_requests(Utc::now(), 4);
    assert_eq!(due.len(), 1);
    let claim = autonomous::claim_wake_with_context(due[0].owner, &config, Utc::now())
        .expect("登记过的会话该认领得到");
    assert!(
        autonomous::claim_is_current(claim.conversation_id, claim.token),
        "认领之后租约该是当前的"
    );

    // tick 提交给 Core，并拿到接纳结果——**这就是"被宿主接纳"的那一刻**。
    let tick = bridge::autonomous_tick_event(
        claim.conversation_id,
        claim.conversation_kind,
        claim.person_id,
        claim.token,
        grounded_readings(person_id),
    );
    let tick_id = tick.id();
    let admission = handle.submit(tick).await.expect("tick must be valid");
    assert_eq!(admission, Admission::Accepted);

    // 确认**之前**：下一拍复盘想出的还是同一件事（同一条去重键），它进不了队列。
    let before = runtime
        .run_due_ticks(now + Duration::hours(1) + Duration::minutes(10))
        .await;
    let before_reflection = before
        .iter()
        .find(|report| report.kind() == TickKind::Reflection)
        .expect("第二拍复盘");
    assert!(
        before_reflection.wake_requests().is_empty(),
        "还没确认的同一条唤醒不该被重复消费：{:?}",
        before_reflection.wake_requests()
    );
    assert!(
        handle.drain_wake_requests().is_empty(),
        "确认之前 Core 队列里不该多出第二条"
    );

    // —— 生产代码在 `run_wake_requests` 的 `Admission::Accepted` 分支做的正是这一步。
    handle.acknowledge_wake_request(&wake.dedupe_key);

    // 确认**之后**：同一条去重键重新进得来。这一条就是 `acknowledge` 的可观察后果。
    let after = runtime
        .run_due_ticks(now + Duration::hours(1) + Duration::minutes(20))
        .await;
    let after_reflection = after
        .iter()
        .find(|report| report.kind() == TickKind::Reflection)
        .expect("第三拍复盘");
    assert_eq!(
        after_reflection.wake_requests().len(),
        1,
        "确认之后同一件事该能再唤醒一次：{:?}",
        after_reflection.wake_requests()
    );
    let repeated = handle
        .drain_wake_requests()
        .pop()
        .expect("确认之后 Core 队列里该有那条请求");
    assert_eq!(
        repeated.dedupe_key, wake.dedupe_key,
        "来的该是同一件事，而不是另一件"
    );
    // 宿主没有顺着它再走一遍（这条用例接下来只验"接纳之后失败怎么办"）。
    handle.acknowledge_wake_request(&repeated.dedupe_key);

    // 这一轮在 Core 侧彻底失败：模型说不出来。生产里这正是
    // `KoviCoreObserver::on_planner_error` 的分支——它调的就是下面这个函数。
    let failing_port = DeliveryRecordingPort::default();
    let mut failing_runtime = runtime;
    failing_runtime = failing_runtime.with_planner(Planner::from_model(FailingModel));
    let (processed, outcome) = failing_runtime
        .process_next_with_planner_and_actions_with_event(
            &arbiter(),
            &failing_port as &dyn ActionPort,
        )
        .await
        .expect("the queued tick must still be consumed");
    assert_eq!(processed.id(), tick_id);
    assert!(outcome.is_err(), "模型失败该如实报回规划错误");
    assert!(
        failing_port.delivered().is_empty(),
        "失败的这一轮一个字都不该说出去"
    );

    autonomous::retry_claim_token(claim.conversation_id, claim.token);

    // 租约被释放（这一轮结束了），而且**不是**立刻就能重来——退避真的挂上了。
    assert!(
        !autonomous::claim_is_current(claim.conversation_id, claim.token),
        "重试路径该先把旧租约放掉"
    );
    assert!(
        autonomous::claim_wake_with_context(
            Owner::Conversation(claim.conversation_id),
            &config,
            Utc::now(),
        )
        .is_none(),
        "重试必须带退避，否则 3 秒一拍的调度会变成热循环"
    );

    // 关键断言：**Core 那一侧没有多出任何东西。**
    assert!(
        handle.drain_wake_requests().is_empty(),
        "失败重试走的是宿主 claim，绝不能把同一个 WakeRequest 放回 Core 队列"
    );

    // 退避过去之后，重新认领的是**同一段会话的新一拍**（新的 token），
    // 而不是 Core 又"想"了一次。
    make_retry_due_for_test(claim.conversation_id);
    let retried = autonomous::claim_wake_with_context(
        Owner::Conversation(claim.conversation_id),
        &config,
        Utc::now(),
    )
    .expect("退避过去之后该能重新认领");
    assert_eq!(retried.conversation_id, claim.conversation_id);
    assert_ne!(
        retried.token, claim.token,
        "重试是新的一拍，必须换租约 token"
    );
    assert!(
        handle.drain_wake_requests().is_empty(),
        "重新认领时 Core 也不该凭空多出一条唤醒请求"
    );

    clear_registry();
}

/// 一个只会失败的模型：用来把"投递之后的上游故障"钉在这里。
struct FailingModel;

impl ModelBackend for FailingModel {
    fn plan<'a>(&'a self, _input: &'a PlannerInput) -> ModelBackendFuture<'a> {
        Box::pin(async {
            Err(yunxi_core::ModelBackendError::failed(
                "e2e upstream is down",
                true,
            ))
        })
    }
}
