use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;

use chrono::{Duration, Utc};
use yunxi_cli::{
    CliCoreState, CliError, CliHost, CliJournal, ContinueAfterReplyModel, FakeEnvironment,
    FakeModel, HostResponse, JournalRecord, MAX_CLI_OPEN_LOOPS_PER_OWNER, MAX_JOURNAL_INPUT_BYTES,
};
use yunxi_core::{
    ActOutcome, ActionPort, AutonomyPolicy, ChannelAdapter, ConversationId, ConversationKind,
    ConversationTurnDirective, DecisionDisposition, DecisionPlan, DeliveryResolutionError,
    DeliveryResolver, ExpressionOutcome, MessageContent, ModelBackend as CoreModelBackend,
    OpenLoopDraft, OpenLoopKind, OpenLoopStore, Owner, PersonId, PlannerInput, ProposedAction,
    WorldEventKind,
};

#[derive(Debug, Clone, Copy)]
struct TwoMessageModel;

impl CoreModelBackend for TwoMessageModel {
    fn plan<'a>(&'a self, input: &'a PlannerInput) -> yunxi_core::ModelBackendFuture<'a> {
        Box::pin(async move {
            let WorldEventKind::MessageReceived(message) = input.event.kind() else {
                return Ok(DecisionPlan::silent());
            };
            if message.content.as_text() != "给我发两条消息" {
                return Ok(DecisionPlan::silent());
            }
            Ok(DecisionPlan {
                disposition: DecisionDisposition::Reply,
                intents: vec![
                    yunxi_core::CognitiveIntent::reply(
                        message.conversation_id,
                        MessageContent::text("第一条"),
                    ),
                    yunxi_core::CognitiveIntent::reply(
                        message.conversation_id,
                        MessageContent::text("第二条"),
                    ),
                ],
                state_updates: Vec::new(),
                expectations: Vec::new(),

                goal: None,
            })
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct SilentAutonomousModel;

impl CoreModelBackend for SilentAutonomousModel {
    fn plan<'a>(&'a self, input: &'a PlannerInput) -> yunxi_core::ModelBackendFuture<'a> {
        Box::pin(async move {
            if matches!(
                input.event.kind(),
                WorldEventKind::AutonomousConversationTick(_)
            ) {
                return Ok(DecisionPlan::silent());
            }
            let WorldEventKind::MessageReceived(message) = input.event.kind() else {
                return Ok(DecisionPlan::silent());
            };
            Ok(DecisionPlan {
                disposition: DecisionDisposition::Reply,
                intents: vec![yunxi_core::CognitiveIntent::reply(
                    message.conversation_id,
                    MessageContent::text("初始回复"),
                )],
                // 显式要一轮续聊：这条用例要验的是"自主回合里模型选择沉默时
                // 宿主不会热循环"，前提是**先有一个**自主回合——而缺 directive
                // 的回复按 core 契约是 `Wait`，不会排自主回合。
                state_updates: vec![yunxi_core::StateUpdateProposal::ConversationDirective {
                    conversation_id: message.conversation_id,
                    directive: ConversationTurnDirective::Continue,
                }],
                expectations: Vec::new(),

                goal: None,
            })
        })
    }
}

#[test]
fn fake_model_and_environment_complete_a_core_action() {
    let environment = FakeEnvironment::default();
    let host = CliHost::new(FakeModel, environment, ConversationId::new());

    let response = host
        .process_line("hello from the standalone host")
        .expect("response");
    assert_eq!(
        response,
        HostResponse::Delivered {
            message: "Yunxi heard: hello from the standalone host [context: 0 memories, 0 open loops, familiarity 0.02, energy 1.00]".to_owned(),
            external_reference: Some("fake-delivery-1".to_owned()),
        }
    );

    let deliveries = host.environment().deliveries();
    assert_eq!(deliveries.len(), 1);
    let ProposedAction::Speak(action) = &deliveries[0] else {
        panic!("fake environment should receive a speak action");
    };
    assert_eq!(action.conversation_id(), Some(host.conversation_id()));
    assert_eq!(
        action.content.as_text(),
        "Yunxi heard: hello from the standalone host [context: 0 memories, 0 open loops, familiarity 0.02, energy 1.00]"
    );
}

#[test]
fn cli_delivers_each_message_in_a_multi_action_plan() {
    let environment = FakeEnvironment::default();
    let host = CliHost::new(TwoMessageModel, environment, ConversationId::new());

    let response = host
        .process_line("给我发两条消息")
        .expect("response should be delivered");
    assert!(matches!(
        response,
        HostResponse::Delivered { ref message, .. } if message == "第一条"
    ));

    let deliveries = host.environment().deliveries();
    assert_eq!(deliveries.len(), 2);
    let actions = deliveries
        .iter()
        .map(|delivery| match delivery {
            ProposedAction::Speak(action) => action,
            other => panic!("expected speak action, got {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(actions[0].content.as_text(), "第一条");
    assert_eq!(actions[1].content.as_text(), "第二条");
    assert_ne!(actions[0].idempotency_key(), actions[1].idempotency_key());
}

#[test]
fn noop_decision_does_not_call_the_environment() {
    let environment = FakeEnvironment::default();
    let host = CliHost::new(FakeModel, environment, ConversationId::new());

    assert_eq!(
        host.process_line("/noop").expect("response"),
        HostResponse::Noop
    );
    assert!(host.environment().deliveries().is_empty());
}

#[test]
fn a_reply_without_a_directive_waits_instead_of_starting_an_autonomous_loop() {
    let start = Utc::now();
    let policy = AutonomyPolicy {
        direct_idle: Duration::seconds(1),
        direct_cooldown: Duration::seconds(1),
        group_idle: Duration::seconds(1),
        group_cooldown: Duration::seconds(1),
        ..AutonomyPolicy::default()
    };
    let host = CliHost::new(FakeModel, FakeEnvironment::default(), ConversationId::new())
        .try_with_autonomy_policy(policy)
        .expect("test policy should be valid");

    assert!(matches!(
        host.process_line_at("hello", start).expect("initial reply"),
        HostResponse::Delivered { .. }
    ));
    // Core's contract: a plan without a `ConversationDirective` is a decision to
    // `Wait`, not an undecided state. The host used to substitute `Continue`
    // here, which scheduled an autonomous turn after *every* visible reply —
    // the hot loop core's own documentation warns about.
    let lifecycle = host.lifecycle().expect("lifecycle snapshot");
    assert_eq!(lifecycle.directive(), ConversationTurnDirective::Wait);
    assert_eq!(lifecycle.autonomous_turns(), 0);

    assert!(
        host.process_autonomous_tick_at(start + Duration::hours(1))
            .expect("tick after a directive-less reply")
            .is_none(),
        "a reply that did not ask to continue must not earn an autonomous turn"
    );
}

#[test]
fn an_explicit_continue_schedules_the_autonomous_turn() {
    let start = Utc::now();
    let policy = AutonomyPolicy {
        direct_idle: Duration::seconds(1),
        direct_cooldown: Duration::seconds(1),
        group_idle: Duration::seconds(1),
        group_cooldown: Duration::seconds(1),
        ..AutonomyPolicy::default()
    };
    let host = CliHost::new(
        ContinueAfterReplyModel,
        FakeEnvironment::default(),
        ConversationId::new(),
    )
    .try_with_autonomy_policy(policy)
    .expect("test policy should be valid");

    assert!(matches!(
        host.process_line_at("hello", start).expect("initial reply"),
        HostResponse::Delivered { .. }
    ));
    let lifecycle = host.lifecycle().expect("lifecycle snapshot");
    assert_eq!(lifecycle.directive(), ConversationTurnDirective::Continue);
    assert_eq!(lifecycle.autonomous_turns(), 0);

    assert!(
        host.process_autonomous_tick_at(start + Duration::milliseconds(500))
            .expect("early tick")
            .is_none()
    );
    let autonomous = host
        .process_autonomous_tick_at(start + Duration::seconds(2))
        .expect("autonomous tick")
        .expect("tick should be due");
    assert!(
        matches!(autonomous, HostResponse::Delivered { ref message, .. } if message.contains("kept thinking"))
    );
    let lifecycle = host.lifecycle().expect("lifecycle snapshot");
    assert_eq!(lifecycle.autonomous_turns(), 1);
    assert!(!lifecycle.is_in_flight());

    assert!(
        host.process_autonomous_tick_at(start + Duration::milliseconds(2_500))
            .expect("cooldown tick")
            .is_none()
    );
    let second = host
        .process_autonomous_tick_at(start + Duration::seconds(4))
        .expect("second autonomous tick")
        .expect("second tick should be due");
    assert!(
        matches!(second, HostResponse::Delivered { ref message, .. } if message.contains("pause here"))
    );
    assert_eq!(
        host.lifecycle()
            .expect("lifecycle snapshot")
            .autonomous_turns(),
        2
    );
    assert_eq!(
        host.lifecycle().expect("lifecycle snapshot").directive(),
        ConversationTurnDirective::End
    );
    assert!(
        host.process_autonomous_tick_at(start + Duration::hours(1))
            .expect("tick after autonomous end")
            .is_none()
    );
}

#[test]
fn autonomous_failures_obey_core_and_close_each_journal_entry() {
    #[derive(Clone, Copy)]
    enum Fault {
        Permanent,
        Transient,
        Deferred,
    }
    struct FailAfterReply(FakeEnvironment, Fault);
    impl ActionPort for FailAfterReply {
        fn execute_expression<'a>(
            &'a self,
            action: &'a yunxi_core::SpeakAction,
        ) -> yunxi_core::ExpressionPortFuture<'a> {
            if self.0.deliveries().is_empty() {
                return self.0.execute_expression(action);
            }
            Box::pin(async move {
                match self.1 {
                    Fault::Deferred => Ok(yunxi_core::PortAnswer::Deferred {
                        reason: "try later".into(),
                    }),
                    fault => Err(yunxi_core::ActionPortError::new(
                        "port failure",
                        matches!(fault, Fault::Transient),
                    )),
                }
            })
        }
    }
    for fault in [Fault::Permanent, Fault::Transient, Fault::Deferred] {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(CliJournal::open(dir.path().join("journal")).unwrap());
        let host = CliHost::new(
            ContinueAfterReplyModel,
            FailAfterReply(FakeEnvironment::default(), fault),
            ConversationId::new(),
        )
        .with_journal(journal.clone());
        let start = Utc::now();
        host.process_line_at("hello", start).unwrap();
        let tick = start + Duration::minutes(1);
        let outcome = host.process_autonomous_tick_at(tick);
        let records = journal.records().unwrap();
        assert_eq!(records.len(), 4);
        assert!(matches!(
            records[2],
            JournalRecord::TurnStarted { sequence: 2, .. }
        ));
        match fault {
            Fault::Deferred => {
                assert!(matches!(outcome, Ok(Some(HostResponse::Deferred { .. }))));
                assert!(matches!(
                    records[3],
                    JournalRecord::TurnCompleted {
                        sequence: 2,
                        response: HostResponse::Deferred { .. },
                        ..
                    }
                ));
            }
            Fault::Permanent | Fault::Transient => {
                assert!(matches!(outcome, Err(CliError::Port(_))));
                assert!(matches!(
                    records[3],
                    JournalRecord::TurnFailed { sequence: 2, .. }
                ));
            }
        }
        let lifecycle = host.lifecycle().unwrap();
        assert!(!lifecycle.is_in_flight());
        assert_eq!(
            lifecycle.autonomous_turns(),
            u64::from(matches!(fault, Fault::Permanent))
        );
        assert!(
            host.process_autonomous_tick_at(tick + Duration::milliseconds(500))
                .unwrap()
                .is_none()
        );
        let next = host.process_autonomous_tick_at(tick + Duration::seconds(2));
        match fault {
            Fault::Permanent => assert!(matches!(next, Ok(None))),
            Fault::Transient => assert!(matches!(next, Err(CliError::Port(_)))),
            Fault::Deferred => assert!(matches!(next, Ok(Some(HostResponse::Deferred { .. })))),
        }
    }
}

#[test]
fn a_silent_autonomous_turn_pauses_instead_of_hot_looping() {
    let start = Utc::now();
    let policy = AutonomyPolicy {
        direct_idle: Duration::seconds(1),
        direct_cooldown: Duration::seconds(1),
        ..AutonomyPolicy::default()
    };
    let host = CliHost::new(
        SilentAutonomousModel,
        FakeEnvironment::default(),
        ConversationId::new(),
    )
    .try_with_autonomy_policy(policy)
    .expect("test policy should be valid");
    assert!(matches!(
        host.process_line_at("hello", start).expect("initial reply"),
        HostResponse::Delivered { .. }
    ));
    assert!(matches!(
        host.process_autonomous_tick_at(start + Duration::seconds(2))
            .expect("silent autonomous tick"),
        Some(HostResponse::Noop)
    ));
    assert_eq!(
        host.lifecycle().expect("lifecycle snapshot").directive(),
        ConversationTurnDirective::Wait
    );
    assert!(
        host.process_autonomous_tick_at(start + Duration::hours(1))
            .expect("tick after pause")
            .is_none()
    );
}

#[test]
fn a_new_inbound_turn_resets_autonomous_due_state() {
    let start = Utc::now();
    let policy = AutonomyPolicy {
        direct_idle: Duration::seconds(1),
        direct_cooldown: Duration::seconds(1),
        ..AutonomyPolicy::default()
    };
    let host = CliHost::new(
        ContinueAfterReplyModel,
        FakeEnvironment::default(),
        ConversationId::new(),
    )
    .try_with_autonomy_policy(policy)
    .expect("test policy should be valid");
    host.process_line_at("first", start).expect("first reply");
    host.process_autonomous_tick_at(start + Duration::seconds(2))
        .expect("autonomous turn")
        .expect("autonomous turn should be due");

    host.process_line_at(
        "new inbound",
        start + Duration::seconds(2) + Duration::milliseconds(100),
    )
    .expect("new reply");
    assert!(
        host.process_autonomous_tick_at(start + Duration::seconds(2) + Duration::milliseconds(200))
            .expect("tick after inbound")
            .is_none()
    );
    // A fresh inbound starts a new autonomous chain, so the previous burst
    // counter is reset rather than accumulated.
    assert_eq!(
        host.lifecycle()
            .expect("lifecycle snapshot")
            .autonomous_turns(),
        0
    );
}

#[test]
fn a_silent_reactive_turn_does_not_start_an_autonomous_loop() {
    let start = Utc::now();
    let policy = AutonomyPolicy {
        direct_idle: Duration::seconds(1),
        direct_cooldown: Duration::seconds(1),
        ..AutonomyPolicy::default()
    };
    let host = CliHost::new(FakeModel, FakeEnvironment::default(), ConversationId::new())
        .try_with_autonomy_policy(policy)
        .expect("test policy should be valid");
    assert_eq!(
        host.process_line_at("/noop", start).expect("noop"),
        HostResponse::Noop
    );
    assert!(
        host.process_autonomous_tick_at(start + Duration::hours(1))
            .expect("tick after noop")
            .is_none()
    );
}

#[test]
fn empty_input_is_ignored() {
    let environment = FakeEnvironment::default();
    let host = CliHost::new(FakeModel, environment, ConversationId::new());

    assert_eq!(
        host.process_line("  \t").expect("response"),
        HostResponse::Empty
    );
    assert!(host.environment().deliveries().is_empty());
}

#[test]
fn journal_persists_started_and_completed_turns_across_reopen() {
    let path = unique_journal_path("persist");
    let conversation_id = ConversationId::new();
    let journal = Arc::new(CliJournal::open(&path).expect("open journal"));
    let environment = FakeEnvironment::default();
    let host = CliHost::new(FakeModel, environment, conversation_id).with_journal(journal.clone());

    let response = host.process_line("durable hello").expect("response");
    assert!(matches!(response, HostResponse::Delivered { .. }));
    let records = journal.records().expect("read journal");
    assert_eq!(records.len(), 2);
    assert!(matches!(
        &records[0],
        JournalRecord::TurnStarted {
            sequence: 1,
            conversation_id: recorded_conversation,
            input,
            ..
        } if *recorded_conversation == conversation_id && input == "durable hello"
    ));
    assert!(matches!(
        &records[1],
        JournalRecord::TurnCompleted {
            sequence: 1,
            response: HostResponse::Delivered { .. },
            ..
        }
    ));

    drop(host);
    drop(journal);
    let reopened = CliJournal::open(&path).expect("reopen journal");
    assert_eq!(
        reopened
            .start(conversation_id, "second turn")
            .expect("start"),
        2
    );
    let records = reopened.records().expect("read reopened journal");
    assert_eq!(records.len(), 3);
    remove_journal(&path);
}

#[test]
fn journal_ignores_only_a_crash_truncated_tail() {
    let path = unique_journal_path("tail");
    let conversation_id = ConversationId::new();
    let journal = CliJournal::open(&path).expect("open journal");
    journal.start(conversation_id, "complete").expect("start");
    drop(journal);

    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("append truncated tail");
    file.write_all(br#"{"type":"turn_started""#)
        .expect("write truncated tail");
    drop(file);

    let reopened = CliJournal::open(&path).expect("reopen journal");
    assert_eq!(reopened.records().expect("read records").len(), 1);
    remove_journal(&path);
}

#[test]
fn journal_rejects_oversized_input_before_core_runs() {
    let path = unique_journal_path("limit");
    let journal = Arc::new(CliJournal::open(&path).expect("open journal"));
    let environment = FakeEnvironment::default();
    let host = CliHost::new(FakeModel, environment, ConversationId::new()).with_journal(journal);
    let input = "x".repeat(MAX_JOURNAL_INPUT_BYTES + 1);

    let error = host
        .process_line(&input)
        .expect_err("oversized input should fail");
    assert!(error.to_string().contains("journal input"));
    assert!(host.environment().deliveries().is_empty());
    remove_journal(&path);
}

#[test]
fn bare_state_filename_survives_restart_and_backup_recovery() {
    use std::process::{Command, Stdio};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    for turn in ["first", "second", "third"] {
        if turn == "third" {
            std::fs::rename(&path, dir.path().join(".state.json.backup")).unwrap();
        }
        let mut cli = Command::new(env!("CARGO_BIN_EXE_yunxi-cli"))
            .current_dir(dir.path())
            .env("YUNXI_CLI_STATE", "state.json")
            .env("YUNXI_CLI_AUTONOMY", "0")
            .env_remove("YUNXI_CLI_JOURNAL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(cli.stdin.take().unwrap(), "{turn}\n/quit").unwrap();
        let result = cli.wait_with_output().unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stdout).contains(&format!("Yunxi heard: {turn}")));
    }
    assert_eq!(
        CliCoreState::open(&path).unwrap().stats().unwrap().memories,
        3
    );
}

#[test]
fn persistent_core_state_restores_model_context_and_open_loops() {
    let path = unique_state_path("context");
    let state = Arc::new(CliCoreState::open(&path).expect("open state"));
    let person_id = state.person_id();
    let conversation_id = state.conversation_id();
    let host = CliHost::new(FakeModel, FakeEnvironment::default(), ConversationId::new())
        .with_core_state(state.clone());

    assert_eq!(host.person_id(), person_id);
    assert_eq!(host.conversation_id(), conversation_id);
    assert_eq!(
        host.lifecycle()
            .expect("lifecycle snapshot")
            .conversation_id(),
        conversation_id
    );
    assert_eq!(
        host.process_line("first persistent turn")
            .expect("first turn"),
        HostResponse::Delivered {
            message: "Yunxi heard: first persistent turn [context: 0 memories, 0 open loops, familiarity 0.02, energy 1.00]".to_owned(),
            external_reference: Some("fake-delivery-1".to_owned()),
        }
    );
    let todo = host
        .process_line("/todo inspect persisted context")
        .expect("create open loop");
    assert!(matches!(
        todo,
        HostResponse::Delivered { ref message, .. }
            if message.contains("Yunxi noted: inspect persisted context")
    ));
    let stats = state.stats().expect("state stats");
    assert_eq!(stats.memories, 2);
    assert_eq!(stats.open_loops, 1);
    assert_eq!(stats.affects, 1);
    assert_eq!(stats.relations, 1);
    drop(host);
    drop(state);

    let reopened = Arc::new(CliCoreState::open(&path).expect("reopen state"));
    assert_eq!(reopened.person_id(), person_id);
    assert_eq!(reopened.conversation_id(), conversation_id);
    let host = CliHost::new(FakeModel, FakeEnvironment::default(), ConversationId::new())
        .with_core_state(reopened);
    let response = host.process_line("after restart").expect("restored turn");
    assert!(matches!(
        response,
        HostResponse::Delivered { ref message, .. }
            if message.contains("2 memories")
                && message.contains("1 open loops")
                && message.contains("familiarity 0.05")
    ));
    let closed = host.process_line("/done").expect("resolve open loop");
    assert!(matches!(
        closed,
        HostResponse::Delivered { ref message, .. }
            if message.contains("closed the next open item")
    ));
    let after_close = host
        .process_line("after close")
        .expect("turn after resolve");
    assert!(matches!(
        after_close,
        HostResponse::Delivered { ref message, .. }
            if message.contains("0 open loops")
    ));
    assert!(
        std::fs::metadata(&path).expect("state metadata").len()
            <= yunxi_cli::MAX_CLI_STATE_BYTES as u64
    );
    remove_journal(&path);
}

#[test]
fn secondary_open_loop_failure_is_not_reported_as_delivered() {
    let state = Arc::new(CliCoreState::in_memory_for(
        yunxi_core::PersonId::new(),
        ConversationId::new(),
    ));
    let owner = Owner::Conversation(state.conversation_id());
    for index in 0..MAX_CLI_OPEN_LOOPS_PER_OWNER {
        let draft = OpenLoopDraft::new(
            owner,
            OpenLoopKind::FollowUp,
            format!("existing item {index}"),
        )
        .expect("draft");
        block_on(state.create(&draft)).expect("fill open-loop capacity");
    }
    let host = CliHost::new(FakeModel, FakeEnvironment::default(), ConversationId::new())
        .with_core_state(state.clone());

    let error = host
        .process_line("/todo one item too many")
        .expect_err("secondary create failure must be surfaced");
    // 承诺现在由 Core 在**状态更新**阶段写，所以这个失败是那里报出来的，
    // 而不是宿主动作端口失败（以前是 `CliError::Port`）。这条断言仍然守着同一件
    // 事：建不出来就必须报出来，不能记成"说过了"。
    //
    // 这里只能按字符串判，是因为 CLI 的 turn observer 早就把 planner 错误压成
    // 字符串了（`PlannerError` 不是 `Clone`），不是这一步引入的。
    assert!(
        matches!(&error, CliError::Runtime(message)
            if message.contains("create_open_loop") && message.contains("capacity")),
        "unexpected error: {error:?}"
    );
    // **这一步的对外行为变化**：状态更新在动作分发**之前**执行（这是既有的
    // 回合秩序，不是这一步引入的），所以承诺写失败时这一轮在回复发出前就结束了。
    // 以前承诺是动作、排在回复**之后**，于是"记下了"这句话会先发出去、再报失败。
    // 新的行为与通道一致（`Affect` / `Relation` / `ResolveOpenLoop` 一直是这样），
    // 也更诚实：没记下就不说"记下了"。
    assert_eq!(
        host.environment().deliveries().len(),
        0,
        "承诺写失败时这一轮不该报出任何投递"
    );
    assert_eq!(
        state.stats().expect("stats").open_loops,
        MAX_CLI_OPEN_LOOPS_PER_OWNER,
        "容量没被撑破"
    );
}

fn unique_journal_path(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "yunxi-cli-{label}-{}-{nanos}.jsonl",
        std::process::id()
    ))
}

fn unique_state_path(label: &str) -> std::path::PathBuf {
    let mut path = unique_journal_path(label);
    path.set_extension("json");
    path
}

fn remove_journal(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
}

fn block_on<F>(future: F) -> F::Output
where
    F: Future,
{
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    let mut future = Box::pin(future);
    loop {
        match Pin::new(&mut future).poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => thread::yield_now(),
        }
    }
}

/// A model whose first turn asks for a tool and whose second turn answers from
/// the tool result. It can only reach that second turn if the host runs Core's
/// cycle instead of a single step.
#[derive(Debug, Clone, Copy)]
struct ToolThenReplyModel;

impl CoreModelBackend for ToolThenReplyModel {
    fn plan<'a>(&'a self, input: &'a PlannerInput) -> yunxi_core::ModelBackendFuture<'a> {
        Box::pin(async move {
            let intent = match input.event.kind() {
                WorldEventKind::MessageReceived(message) => yunxi_core::CognitiveIntent::Act {
                    tool_name: "cli.lookup".to_owned(),
                    input: "{}".to_owned(),
                    scope: yunxi_core::ActionScope::Conversation(message.conversation_id),
                    notification_policy: yunxi_core::ToolNotificationPolicy::Final,
                },
                WorldEventKind::ToolCompleted(tool) if tool.requires_follow_up => {
                    // The follow-up round may only answer from the result if
                    // it also knows what it already tried; Core is the only
                    // party that can tell it, so its absence is a real defect
                    // rather than a missing nicety.
                    let tried: Vec<&str> = input
                        .working_memory
                        .attempts()
                        .map(yunxi_core::WorkingAttempt::tool)
                        .collect();
                    assert_eq!(
                        tried,
                        vec!["cli.lookup"],
                        "the follow-up round must see the attempt that produced this result"
                    );
                    yunxi_core::CognitiveIntent::reply(
                        input
                            .event
                            .scope()
                            .conversation_id()
                            .expect("tool follow-up keeps its conversation"),
                        MessageContent::text(format!("工具结果：{}", tool.output)),
                    )
                }
                _ => return Ok(DecisionPlan::silent()),
            };
            Ok(DecisionPlan {
                disposition: DecisionDisposition::Reply,
                intents: vec![intent],
                state_updates: Vec::new(),
                expectations: Vec::new(),

                goal: None,
            })
        })
    }
}

/// Completes tools instead of delivering them, which is what makes Core queue a
/// follow-up event and re-enter the loop with the result.
#[derive(Debug, Default)]
struct ToolEnvironment {
    executions: Mutex<Vec<String>>,
}

impl ActionPort for ToolEnvironment {
    fn execute_expression<'a>(
        &'a self,
        speak: &'a yunxi_core::SpeakAction,
    ) -> yunxi_core::ExpressionPortFuture<'a> {
        Box::pin(async move {
            Ok(yunxi_core::PortAnswer::Outcome(
                ExpressionOutcome::Delivered {
                    external_reference: Some("tool-env-delivery".to_owned()),
                    message_id: Some(yunxi_core::MessageId::new()),
                    conversation_id: speak.conversation_id(),
                },
            ))
        })
    }

    fn execute_act<'a>(&'a self, tool: &'a yunxi_core::ActAction) -> yunxi_core::ActPortFuture<'a> {
        Box::pin(async move {
            self.executions
                .lock()
                .expect("tool environment lock poisoned")
                .push(tool.tool_name.clone());
            Ok(yunxi_core::PortAnswer::Outcome(ActOutcome::ToolCompleted {
                operation: tool.tool_name.clone(),
                output: "晴，24 度".to_owned(),
            }))
        })
    }
}

#[test]
fn cli_drives_a_tool_follow_up_through_the_core_cycle() {
    let environment = ToolEnvironment::default();
    let host = CliHost::new(ToolThenReplyModel, environment, ConversationId::new())
        // Core refuses an undeclared tool, so the host has to say what it
        // exposes and how far that reaches.
        .with_tool("cli.lookup", yunxi_core::EffectScope::read(), false);

    let response = host.process_line("今天天气怎么样").expect("response");
    assert_eq!(
        response,
        HostResponse::Delivered {
            message: "工具结果：晴，24 度".to_owned(),
            external_reference: Some("tool-env-delivery".to_owned()),
        }
    );
    assert_eq!(
        host.environment().executions.lock().expect("lock").clone(),
        vec!["cli.lookup".to_owned()]
    );
}

/// 一个"第一轮要工具、第二轮拿**失败结果**回话"的模型。
///
/// 失败那一支在 Core 里是另一条路（`tool_failure_follow_up_event` +
/// `aggregate_tool_follow_up_events`），不能靠"成功那一支过了"推断。2026-09-16
/// 生产上正是这一支：她调了 `call.start`，桥受理了但 AVSDK 没给回执，随后她一句
/// 话都没说——所以这里必须有它自己的端到端用例。
#[derive(Debug, Clone, Copy)]
struct ToolFailureThenReplyModel;

impl CoreModelBackend for ToolFailureThenReplyModel {
    fn plan<'a>(&'a self, input: &'a PlannerInput) -> yunxi_core::ModelBackendFuture<'a> {
        Box::pin(async move {
            let intent = match input.event.kind() {
                WorldEventKind::MessageReceived(message) => yunxi_core::CognitiveIntent::Act {
                    tool_name: "cli.dial".to_owned(),
                    input: "{}".to_owned(),
                    scope: yunxi_core::ActionScope::Conversation(message.conversation_id),
                    notification_policy: yunxi_core::ToolNotificationPolicy::Final,
                },
                WorldEventKind::ToolFailed(tool) if tool.requires_follow_up => {
                    yunxi_core::CognitiveIntent::reply(
                        input
                            .event
                            .scope()
                            .conversation_id()
                            .expect("tool follow-up keeps its conversation"),
                        MessageContent::text(format!("没办成：{}", tool.error_category)),
                    )
                }
                _ => return Ok(DecisionPlan::silent()),
            };
            Ok(DecisionPlan {
                disposition: DecisionDisposition::Reply,
                intents: vec![intent],
                state_updates: Vec::new(),
                expectations: Vec::new(),

                goal: None,
            })
        })
    }
}

/// 会失败的工具：端口回 `ToolFailed`，也就是"这一轮没办成"。
#[derive(Debug, Default)]
struct FailingToolEnvironment {
    executions: Mutex<Vec<String>>,
}

impl ActionPort for FailingToolEnvironment {
    fn execute_expression<'a>(
        &'a self,
        speak: &'a yunxi_core::SpeakAction,
    ) -> yunxi_core::ExpressionPortFuture<'a> {
        Box::pin(async move {
            Ok(yunxi_core::PortAnswer::Outcome(
                ExpressionOutcome::Delivered {
                    external_reference: Some("tool-env-delivery".to_owned()),
                    message_id: Some(yunxi_core::MessageId::new()),
                    conversation_id: speak.conversation_id(),
                },
            ))
        })
    }

    fn execute_act<'a>(&'a self, tool: &'a yunxi_core::ActAction) -> yunxi_core::ActPortFuture<'a> {
        Box::pin(async move {
            self.executions
                .lock()
                .expect("tool environment lock poisoned")
                .push(tool.tool_name.clone());
            Ok(yunxi_core::PortAnswer::Outcome(ActOutcome::ToolFailed {
                operation: tool.tool_name.clone(),
                error_category: "no_receipt".to_owned(),
                detail: "桥受理了拨号，但没等到 AVSDK 回执".to_owned(),
            }))
        })
    }
}

/// 工具失败之后，Core 必须照样给她一轮，让她把"没办成"说出来。
///
/// 少了这一轮，用户看到的就是"让她打个电话，她一声不吭"——工具失败本身不可怕，
/// 可怕的是失败没有任何人告诉用户。
#[test]
fn cli_drives_a_failed_tool_follow_up_through_the_core_cycle() {
    let environment = FailingToolEnvironment::default();
    let host = CliHost::new(
        ToolFailureThenReplyModel,
        environment,
        ConversationId::new(),
    )
    .with_tool("cli.dial", yunxi_core::EffectScope::outward(), false);

    let response = host.process_line("给我打电话").expect("response");
    assert_eq!(
        response,
        HostResponse::Delivered {
            message: "没办成：no_receipt".to_owned(),
            external_reference: Some("tool-env-delivery".to_owned()),
        },
        "工具失败之后必须有一轮可见回复，而不是沉默"
    );
    assert_eq!(
        host.environment().executions.lock().expect("lock").clone(),
        vec!["cli.dial".to_owned()]
    );
}

/// 这个宿主真的走 `ChannelAdapter`/`CoreHost` 接缝：Core 通过**适配器自己的**
/// `ActionPort` 投递（计数与投递数一致），构造时读过适配器的能力声明，投递落点
/// 由适配器自己的 `DeliveryResolver` 回答。
///
/// 断言的是"接缝上的东西真的被调用"，不是"类型存在"。
#[test]
fn core_reaches_this_host_through_its_channel_adapter() {
    let host = CliHost::new(FakeModel, FakeEnvironment::default(), ConversationId::new());
    assert_eq!(host.adapter().platform_id().as_str(), "cli");
    assert!(
        host.adapter().capability_reads() >= 1,
        "`CoreHost::new` must read the adapter's capability declaration"
    );

    let response = host
        .process_line("hello through the adapter")
        .expect("response");
    assert!(matches!(response, HostResponse::Delivered { .. }));
    assert_eq!(
        host.adapter().expression_calls(),
        1,
        "Core must dispatch the visible reply through the adapter's action port"
    );
    assert_eq!(host.environment().deliveries().len(), 1);
    assert_eq!(
        host.adapter().resolution_calls(),
        0,
        "a conversation reply needs no person resolution"
    );
}

/// 主动接触的落点由适配器回答，而且只回答它自己的那个人。
#[test]
fn the_cli_adapter_resolves_only_its_own_person() {
    let host = CliHost::new(FakeModel, FakeEnvironment::default(), ConversationId::new());
    let adapter = host.adapter();
    let route = block_on(DeliveryResolver::resolve(adapter, host.person_id())).expect("route");
    assert_eq!(route.conversation_id, host.conversation_id());
    assert_eq!(route.conversation_kind, ConversationKind::Direct);

    let stranger = PersonId::new();
    assert!(matches!(
        block_on(DeliveryResolver::resolve(adapter, stranger)),
        Err(DeliveryResolutionError::Unavailable { person_id }) if person_id == stranger
    ));
    assert_eq!(adapter.resolution_calls(), 2);
}

/// 一个永远不回答的表达端口：挂死的适配器。
#[derive(Debug, Default)]
struct HangingEnvironment;

impl ActionPort for HangingEnvironment {
    fn execute_expression<'a>(
        &'a self,
        _speak: &'a yunxi_core::SpeakAction,
    ) -> yunxi_core::ExpressionPortFuture<'a> {
        Box::pin(std::future::pending())
    }
}

/// Core 的执行预算在**这个宿主**上真的生效。
///
/// 旧实现按"宿主有没有 Tokio reactor"决定要不要设执行超时；CLI 当时用手搓的
/// 自旋执行器，于是预算被静默丢弃——挂死的适配器会让这一轮永久卡住（`turn_gate`
/// 与 core host 锁都被持有，整个宿主死掉），而调用方拿不到任何信号。
///
/// `start_paused` 让 Core 自己的 30s 预算在暂停时钟下立刻到期：只有预算真的被
/// 装上，`process_line_async` 才会带着 `delivery_indeterminate` 回来。外层
/// 40s 守门是给"预算没装上"的那种版本一个**变红**的失败，而不是永远挂住。
#[tokio::test(start_paused = true)]
async fn a_hanging_environment_cannot_outlast_the_core_action_budget() {
    let host = CliHost::new(FakeModel, HangingEnvironment, ConversationId::new());
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(40),
        host.process_line_async("hello"),
    )
    .await
    .expect("Core's execution budget must fire; without it the host hangs forever")
    .expect("host response");
    let HostResponse::Deferred { reason, .. } = response else {
        panic!("a timed-out delivery must be reported as indeterminate, got {response:?}");
    };
    assert!(reason.contains("delivery_indeterminate"), "{reason}");
    assert!(
        reason.contains("timed out after 30000ms"),
        "the timeout must be Core's own action budget, got {reason}"
    );
}
