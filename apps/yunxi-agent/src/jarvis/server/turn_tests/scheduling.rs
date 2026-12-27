// SPDX-License-Identifier: GPL-3.0-only
//! 使用真实入站、派工、事件流、出站及重启路径。回环模型按通知停住，避免用固定睡眠推断并发。
use super::*;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(6);

async fn load(s: &JarvisAppState) -> Value {
    let q = TokenQuery {
        token: None,
        room_id: None,
        after: None,
    };
    api_status(State(s.clone()), headers(), Query(q))
        .await
        .unwrap()
        .0["runtime_load"]
        .take()
}

async fn room_state(s: &JarvisAppState, rid: &str) -> Value {
    let q = TokenQuery {
        token: None,
        room_id: Some(rid.into()),
        after: None,
    };
    let body = api_list_rooms(State(s.clone()), headers(), Query(q))
        .await
        .unwrap()
        .0;
    let rooms = body["rooms"].as_array().unwrap();
    assert!(
        rooms
            .iter()
            .filter(|r| r["meta"]["id"] != rid)
            .all(|r| r.get("turn_state").is_none())
    );
    rooms.iter().find(|r| r["meta"]["id"] == rid).unwrap()["turn_state"].clone()
}

pub(super) async fn held(f: &Fixture, uid: u64) -> tokio::task::JoinHandle<Value> {
    f.model.pause.fetch_add(1, Ordering::Relaxed);
    let s = f.state.clone();
    let handle = tokio::spawn(async move {
        submit(
            &s,
            dm(uid, &format!("你喜欢 bluebird{uid} 这个名字吗？"), true),
        )
        .await
    });
    timeout(WAIT, f.model.started.notified())
        .await
        .expect("没有发起独立推理");
    handle
}

async fn event(rx: &mut broadcast::Receiver<String>, room: &str, kind: &str) -> Value {
    timeout(WAIT, async {
        loop {
            let val: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            if val["room_id"] == room && val["kind"] == kind {
                return val;
            }
        }
    })
    .await
    .expect("未收到指定房间事件")
}

#[tokio::test]
async fn same_room_coalesces_while_other_rooms_reply_and_client_disconnects() {
    let f = Fixture::new().await;
    let s = &f.state;
    let slow = held(&f, 411).await;
    assert_eq!(room_state(s, "qq:private:411").await, "running");
    let mut rx = s.sse_tx.subscribe();
    // 客户端断开不能先释放工单，更不能创建第二个同房 worker。
    slow.abort();
    assert!(slow.await.unwrap_err().is_cancelled());
    assert_eq!(load(s).await["active"], 1);
    for text in ["再说一件事", "你觉得怎么样？"] {
        let queued = timeout(WAIT, submit(s, dm(411, text, true))).await.unwrap();
        assert_eq!(queued["queued"], true);
        assert_eq!(queued["scheduled"], true);
        assert_eq!(queued["stayed_silent"], false);
        assert!(queued["reply"].is_null());
    }
    s.dispatch_due().await;
    assert_eq!(f.model.requests.lock().await.len(), 1);
    let fast = timeout(WAIT, send(s, dm(412, "你觉得 yellowdog 好听吗？", true)))
        .await
        .unwrap();
    assert_eq!(fast["reply"], "这是二号的回应。");
    let stats = load(s).await;
    assert_eq!(stats["peak_active"], 2);
    assert_eq!(stats["pending_rooms"], 1);
    assert_eq!(room_state(s, "qq:private:411").await, "queued");
    assert_eq!(room_state(s, "qq:private:412").await, "idle");
    assert_eq!(stats["deferred_sync"], 2);
    assert_eq!(stats["first_reply"]["count"], 1);
    assert!(stats["lock_wait"]["count"].as_u64().unwrap() > 1);

    let bg = s.clone();
    let pump = tokio::spawn(async move { bg.pump().await });
    f.model.release.notify_one();
    event(&mut rx, "qq:private:411", "delivery_ready").await;
    let done = event(&mut rx, "qq:private:411", "turn_settled").await;
    assert_eq!(done["signal_kind"], "refresh");
    assert_eq!(room_state(s, "qq:private:411").await, "idle");
    delivery::acknowledge(s, headers(), "qq").await;
    assert_eq!(
        event(&mut rx, "qq:private:411", "reply").await["text"],
        "这是一号的回应。"
    );
    pump.abort();
    let _ = pump.await;
    s.wait_for_workers().await;
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 3);
    let merged = requests[2]["messages"].to_string();
    assert!(merged.contains("再说一件事") && merged.contains("你觉得怎么样？"));
    let g = s.inner.lock().await;
    assert!(
        g.agent.spaces[&SpaceId("qq:private:411".into())]
            .unread_lines()
            .is_empty()
    );
    assert_eq!(
        g.room_messages["qq:private:411"]
            .iter()
            .filter(|l| l.role == "yunxi")
            .count(),
        1
    );
}

#[tokio::test]
async fn saturation_keeps_pending_inputs_and_reminders_until_capacity_returns() {
    let f = Fixture::new().await;
    let s = &f.state;
    let mut holds = Vec::new();
    for uid in 420..424 {
        holds.push(held(&f, uid).await);
    }
    let mut rx = s.sse_tx.subscribe();
    let fifth = timeout(WAIT, submit(s, dm(424, "yellowdog 还好吗？", true)))
        .await
        .unwrap();
    assert_eq!(fifth["queued"], true, "第五个请求必须交给后台");
    let console = timeout(
        WAIT,
        api_chat(
            State(s.clone()),
            headers(),
            Json(ChatRequest {
                message_id: Some(json!(20251)),
                text: "聊聊你喜欢的水果吧？".into(),
            }),
        ),
    )
    .await
    .unwrap()
    .unwrap()
    .0;
    assert_eq!(console["queued"], true);
    assert_eq!(console["traces"], 0);
    s.dispatch_due().await;
    assert_eq!(f.model.requests.lock().await.len(), 4);
    let now = now_epoch_ms();
    s.inner
        .lock()
        .await
        .reminders
        .add("准点提醒".into(), now, now);
    timeout(WAIT, s.poll_reminders()).await.unwrap();
    let stats = load(s).await;
    assert_eq!(stats["outbox"]["planned"], 1);
    assert_eq!(stats["active"], 4);
    assert_eq!(stats["due_rooms"], 2);
    assert_eq!(stats["schedule_lag"]["count"], 4);
    delivery::acknowledge(s, headers(), "qq").await;
    assert!(s.inner.lock().await.reminders.items[0].fired);
    let bg = s.clone();
    let pump = tokio::spawn(async move { bg.pump().await });
    cancel(s, "qq:private:420").await;
    let cancelled = timeout(WAIT, holds.remove(0)).await.unwrap().unwrap();
    assert_eq!(cancelled["cancelled"], true);
    event(&mut rx, "qq:private:424", "delivery_ready").await;
    timeout(WAIT, async {
        loop {
            if load(s).await["active"] == 3 && load(s).await["pending_rooms"] == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stats = load(s).await;
    assert_eq!(stats["peak_active"], 4);
    assert_eq!(stats["schedule_lag"]["count"], 6);
    assert_eq!(f.model.requests.lock().await.len(), 6);
    pump.abort();
    let _ = pump.await;
    f.model.release.notify_waiters();
    for h in holds {
        assert_eq!(h.await.unwrap()["delivery_pending"], true);
    }
    delivery::acknowledge(s, headers(), "qq").await;
    assert_eq!(load(s).await["active"], 0);
}

#[tokio::test]
async fn deadline_after_a_tool_preserves_the_claim_and_does_not_restart_the_turn() {
    let mut f = Fixture::new().await;
    f.state.turn_timeout = Duration::from_secs(2);
    let s = &f.state;
    let _ = submit(s, dm(440, "bluebird 你喜欢这个名字吗？", true)).await;
    let action = delivery::claim(s, headers(), "qq", "905").await.unwrap();
    let mut input = dm(441, "帮忙停在这里，超时后不要重做，可以记下来吗？", true);
    input["is_owner"] = json!(true);
    input["message_id"] = json!(4411);
    let mut rx = s.sse_tx.subscribe();
    let run = s.clone();
    let message = input.clone();
    let job = tokio::spawn(async move { submit(&run, message).await });
    timeout(WAIT, f.model.started.notified()).await.unwrap();
    f.model.release.notify_one();
    timeout(WAIT, f.model.started.notified())
        .await
        .expect("第二次生成前应已写完工具记录");
    let reply = timeout(WAIT, job).await.expect("没有整轮上限").unwrap();
    assert_eq!(reply["timed_out"], true);
    assert_eq!(reply["queued"], false);
    assert_eq!(reply["stayed_silent"], false);
    assert_eq!(reply["brain_decision"]["layer"], "Scheduler");
    let stop = event(&mut rx, "qq:private:441", "typing_stop").await;
    assert_eq!(stop["signal_kind"], "timeout");
    assert_eq!(room_state(s, "qq:private:441").await, "timeout");
    f.model.release.notify_one();
    s.dispatch_due().await;
    let stats = load(s).await;
    assert_eq!(stats["timeouts"], 1);
    assert_eq!(stats["active"], 0);
    assert_eq!(stats["outbox"]["submitted"], 1);
    assert_eq!(action.room_id, "qq:private:440");
    {
        let g = s.inner.lock().await;
        assert_eq!(
            g.tool_log
                .iter()
                .filter(|item| item.tool == "save_note")
                .count(),
            1
        );
        assert_eq!(g.notes.notes["mock"].content, "late-note");
        assert!(
            g.agent.spaces[&SpaceId("qq:private:441".into())]
                .unread_lines()
                .is_empty()
        );
    }
    assert_eq!(f.model.requests.lock().await.len(), 3);
    let recovered = JarvisAppState::initialize(&config(&s.state_dir)).unwrap();
    assert_eq!(submit(&recovered, input).await["duplicate"], true);
    recovered.dispatch_due().await;
    let stats = load(&recovered).await;
    assert_eq!(stats["pending_rooms"], 0);
    assert_eq!(stats["active"], 0);
    assert_eq!(stats["outbox"]["unknown"], 1);
    assert!(
        delivery::claim(&recovered, headers(), "qq", "905")
            .await
            .is_none()
    );
    let g = recovered.inner.lock().await;
    assert_eq!(g.notes.notes["mock"].content, "late-note");
    assert!(
        g.agent.spaces[&SpaceId("qq:private:441".into())]
            .unread_lines()
            .is_empty()
    );
}

#[tokio::test]
async fn deadline_leaves_newer_input_in_the_same_room_for_one_follow_up() {
    let mut f = Fixture::new().await;
    f.state.turn_timeout = Duration::from_secs(2);
    let s = &f.state;
    let stale = held(&f, 450).await;
    let res = submit(s, dm(450, "请只处理这一条新问题好吗？", true)).await;
    assert_eq!(res["queued"], true);
    let old = timeout(WAIT, stale).await.unwrap().unwrap();
    assert_eq!(old["timed_out"], true);
    assert_eq!(old["cancelled"], true);
    let room = SpaceId("qq:private:450".into());
    {
        let g = s.inner.lock().await;
        let space = &g.agent.spaces[&room];
        assert!(space.pending_due_at_ms.is_some());
        assert_eq!(space.pending_message().0, "请只处理这一条新问题好吗？");
    }
    s.dispatch_due().await;
    s.wait_for_workers().await;
    delivery::acknowledge(s, headers(), "qq").await;
    s.dispatch_due().await;
    {
        let requests = f.model.requests.lock().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1]["messages"].as_array().unwrap().last().unwrap()["content"],
            "请只处理这一条新问题好吗？"
        );
    }
    let g = s.inner.lock().await;
    assert_eq!(
        g.brain_log
            .iter()
            .find(|item| item.room_id == room.0)
            .unwrap()
            .trigger_summary,
        "请只处理这一条新问题好吗？"
    );
}

#[tokio::test]
async fn oldest_due_rooms_win_beyond_the_ready_window_without_claiming_other_inputs() {
    let f = Fixture::new().await;
    let s = &f.state;
    for uid in 500..520 {
        assert_eq!(
            submit(s, dm(uid, "最近过得怎么样？", false)).await["queued"],
            true
        );
        let mut g = s.inner.lock().await;
        let now = g.clock(now_epoch_ms());
        g.agent
            .spaces
            .get_mut(&SpaceId(format!("qq:private:{uid}")))
            .unwrap()
            .pending_due_at_ms = Some(now - (uid as i64 - 499) * 2_000);
    }
    // 一次派工只允许四个到期时间最早的房间进模型，后十六个仍能原样认领。
    f.model.pause.store(4, Ordering::Relaxed);
    s.dispatch_due().await;
    {
        let g = s.inner.lock().await;
        for uid in 500..520 {
            let space = &g.agent.spaces[&SpaceId(format!("qq:private:{uid}"))];
            assert_eq!(
                space.pending_due_at_ms.is_some(),
                uid < 516,
                "错误领取 {uid}"
            );
            if uid < 516 {
                assert!(space.pending_trigger.is_some());
            }
        }
    }
    let stats = load(s).await;
    assert_eq!(stats["ready_window"], 16);
    assert_eq!(stats["due_rooms"], 16);
    assert!(stats["schedule_lag"]["max_us"].as_u64().unwrap() >= 40_000_000);
    s.shutdown_tx.send_replace(true);
    timeout(WAIT, s.wait_for_workers()).await.unwrap();
    assert_eq!(load(s).await["active"], 0);
    assert_eq!(load(s).await["pending_rooms"], 16);
}

#[tokio::test]
async fn slow_sensor_cannot_postpone_a_due_message_or_owner_reminder() {
    let f = Fixture::new().await;
    let s = &f.state;
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    {
        let mut g = s.inner.lock().await;
        g.last_weather_fetch_ms = now_epoch_ms();
        g.watch_services.clear();
        g.watch_urls = vec![format!("http://{}/hold", sink.local_addr().unwrap())];
    }
    let supervisor = s.start_background(3600);
    let (_held, _) = timeout(WAIT, sink.accept())
        .await
        .expect("探测应立即启动")
        .unwrap();
    let mut rx = s.sse_tx.subscribe();
    assert_eq!(
        submit(s, dm(551, "yellowdog 说得对吗？", false)).await["queued"],
        true
    );
    {
        let mut g = s.inner.lock().await;
        let now = now_epoch_ms();
        g.reminders.add("独立的准点提醒".into(), now, now);
        g.agent
            .spaces
            .get_mut(&SpaceId("qq:private:551".into()))
            .unwrap()
            .pending_due_at_ms = Some(0);
    }
    // 观察真实 400 ms / 2 s 两个定时器，两个事件都必须出现在 5 s 探测超时之前。
    timeout(Duration::from_secs(4), async {
        let mut rooms = std::collections::BTreeSet::new();
        while rooms.len() < 2 {
            let ev: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            if ev["kind"] == "delivery_ready" {
                rooms.insert(ev["room_id"].as_str().unwrap().to_owned());
            }
        }
        assert!(rooms.contains(CONSOLE_SPACE_ID) && rooms.contains("qq:private:551"));
    })
    .await
    .expect("传感器占用了提醒或推理调度");
    assert!(s.inner.lock().await.url_statuses.is_empty());
    s.shutdown_tx.send_replace(true);
    timeout(WAIT, supervisor).await.unwrap().unwrap().unwrap();
    s.wait_for_workers().await;
    assert_eq!(load(s).await["outbox"]["planned"], 2);
}

#[tokio::test]
async fn a_tool_already_applied_is_not_part_of_the_queued_command() {
    let f = Fixture::new().await;
    let s = &f.state;
    let mut input = dm(557, "帮忙停在这里，超时后不要重做，记下来吗？", true);
    input["is_owner"] = json!(true);
    let worker = s.clone();
    let job = tokio::spawn(async move { submit(&worker, input).await });
    timeout(WAIT, f.model.started.notified()).await.unwrap();
    f.model.release.notify_one();
    timeout(WAIT, f.model.started.notified()).await.unwrap();
    let text = "你现在喜欢什么水果？";
    let mut next = dm(557, text, true);
    next["is_owner"] = json!(true);
    assert_eq!(submit(s, next).await["queued"], true);
    f.model.release.notify_one();
    let result = job.await.unwrap();
    assert!(result["reply"].is_null());
    assert_eq!(result["cancelled"], true);
    let g = s.inner.lock().await;
    assert_eq!(g.notes.notes["mock"].content, "late-note");
    assert_eq!(
        g.agent.spaces[&SpaceId("qq:private:557".into())]
            .pending_message()
            .0,
        text
    );
}

#[tokio::test]
async fn manual_initiative_reports_queued_until_a_worker_and_receipt_are_available() {
    let room = "room:yunshen-app:dm-77";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let s = &f.state;
    let mut holds = Vec::new();
    for uid in 590..594 {
        holds.push(held(&f, uid).await);
    }
    let context = json!({"tag":"post-101","text":"今晚发烧头晕还有明天的项目汇报，太累了",
        "salience":1.25,"warmth":0.5,"unfinished":true});
    let _ = api_room_observe_context(
        State(s.clone()),
        headers(),
        AxumPath(room.into()),
        Json(serde_json::from_value(context).unwrap()),
    )
    .await
    .unwrap();
    let check = api_room_initiative_check(
        State(s.clone()),
        headers(),
        AxumPath(room.into()),
        Some(Json(InitiativeCheckRequest {
            bypass_silence_gap: Some(true),
            sample_u: Some(0.05),
            dt_hours: Some(1.),
        })),
    );
    let out = timeout(WAIT, check).await.unwrap().unwrap().0;
    assert_eq!(out["triggered"], true, "{out}");
    assert_eq!(out["queued"], true);
    assert_eq!(out["timed_out"], false);
    assert_eq!(load(s).await["active"], 4);
    assert_eq!(f.model.requests.lock().await.len(), 4);
    let mut rx = s.sse_tx.subscribe();
    cancel(s, "qq:private:590").await;
    assert_eq!(holds.remove(0).await.unwrap()["cancelled"], true);
    s.dispatch_due().await;
    event(&mut rx, room, "delivery_ready").await;
    assert_eq!(
        s.inner
            .lock()
            .await
            .neural_suite
            .initiative
            .total_initiations,
        0
    );
    delivery::acknowledge(s, headers(), "yunshen-app").await;
    assert_eq!(
        s.inner
            .lock()
            .await
            .neural_suite
            .initiative
            .total_initiations,
        1
    );
    for (uid, task) in (591..594).zip(holds) {
        cancel(s, &format!("qq:private:{uid}")).await;
        assert_eq!(task.await.unwrap()["cancelled"], true);
    }
}

async fn queue_web(s: &JarvisAppState, room: &str) -> SpaceId {
    let data = json!({"role":"owner","sender_name":"主人","message_id":"owner-first",
        "is_group":false,"text":"你觉得 bluebird 好吗？","settle":false});
    let response = api_room_message(
        State(s.clone()),
        headers(),
        AxumPath(room.into()),
        Json(serde_json::from_value(data).unwrap()),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(response["scheduled"], true);
    SpaceId(room.into())
}

#[tokio::test]
async fn queued_owner_precedes_reviews_and_sensor_changes_without_losing_either() {
    let f = Fixture::new().await;
    let s = &f.state;
    let room = queue_web(s, CONSOLE_SPACE_ID).await;
    let now = now_epoch_ms();
    let due = {
        let mut g = s.inner.lock().await;
        g.reminders.add("检查订阅变化".into(), now, now);
        g.reminders.items.last_mut().unwrap().review = Some(true);
        let st = &g.agent.spaces[&room];
        assert!(
            st.pending_trigger
                .as_ref()
                .is_some_and(TriggerReason::is_direct_reflex)
        );
        st.pending_due_at_ms.unwrap()
    };
    s.poll_reminders().await;
    {
        let mut g = s.inner.lock().await;
        assert!(
            !g.reminders.items[0].fired,
            "主人排队期间不能提前消费自主复查"
        );
        let now = g.clock(now_epoch_ms());
        for summary in ["CPU 忙", "CPU 已恢复"] {
            s.prepare_signals(
                &mut g,
                &[WorldSignal {
                    kind: "host_cpu".into(),
                    summary: summary.into(),
                    urgent: true,
                    occurred_at_ms: now,
                }],
                now,
            );
        }
        let st = &g.agent.spaces[&room];
        assert!(
            st.pending_trigger
                .as_ref()
                .is_some_and(TriggerReason::is_direct_reflex)
        );
        assert_eq!(st.pending_due_at_ms, Some(due));
        assert_eq!(st.pending_message().0, "你觉得 bluebird 好吗？");
        g.close_debounce(&room, now);
    }
    f.model.pause.fetch_add(1, Ordering::Relaxed);
    s.dispatch_due().await;
    timeout(WAIT, f.model.started.notified()).await.unwrap();
    s.poll_reminders().await;
    assert!(
        !s.inner.lock().await.reminders.items[0].fired,
        "主人推理期间仍应保留自主复查"
    );
    f.model.release.notify_one();
    s.wait_for_workers().await;
    {
        let requests = f.model.requests.lock().await;
        assert_eq!(requests.len(), 1);
        let messages = requests[0]["messages"].to_string();
        assert!(messages.contains("bluebird") && !messages.contains("检查订阅变化"));
    }
    s.poll_reminders().await;
    let g = s.inner.lock().await;
    assert!(g.reminders.items[0].fired);
    let Some(TriggerReason::GoalDue(text)) = &g.agent.spaces[&room].pending_trigger else {
        panic!("空闲后应接回自主复查和传感器变化")
    };
    assert_eq!(text.matches("检查订阅变化").count(), 1);
    assert!(text.contains("CPU 已恢复") && !text.contains("CPU 忙"));
}

#[tokio::test]
async fn initiative_cannot_replace_a_queued_direct_message() {
    let rid = "room:yunshen-app:dm-77";
    let f = Fixture::with_training(Some(all_permissions(rid))).await;
    let s = &f.state;
    let room = queue_web(s, rid).await;
    let reports = s
        .run_spontaneous_initiative(Some(rid), true, Some(0.0), 1.)
        .await
        .unwrap();
    assert_eq!(reports[0]["triggered"], false);
    assert_eq!(reports[0]["deferred_reason"], "房间已有待处理的轮次");
    let g = s.inner.lock().await;
    assert!(
        g.agent.spaces[&room]
            .pending_trigger
            .as_ref()
            .is_some_and(TriggerReason::is_direct_reflex)
    );
    assert!(!g.initiative_plans.contains_key(rid));
}

#[tokio::test]
async fn reviews_wait_for_capacity_and_accept_only_the_observed_batch() {
    let f = Fixture::new().await;
    let s = &f.state;
    let mut holds = Vec::new();
    for id in 610..614 {
        holds.push(held(&f, id).await);
    }
    let scanned = now_epoch_ms() - 1_000;
    {
        let mut g = s.inner.lock().await;
        for (text, due) in [("首轮检查", scanned), ("稍后到期", scanned + 1)] {
            g.reminders.add(text.into(), due, scanned);
            g.reminders.items.last_mut().unwrap().review = Some(true);
        }
    }
    s.poll_reminders().await;
    assert!(
        s.inner
            .lock()
            .await
            .reminders
            .items
            .iter()
            .all(|r| !r.fired)
    );
    for (id, h) in (610..614).zip(holds) {
        cancel(s, &format!("qq:private:{id}")).await;
        assert_eq!(h.await.unwrap()["cancelled"], true);
    }
    let mut g = s.inner.lock().await;
    // 模拟上一次慢探测结束，发生时间比入锁时间早。两条都已到点，只有第一条进入了这批输入。
    let signals = s.enqueue_due(&mut g, scanned);
    assert_eq!(signals.len(), 1);
    let now = g.clock(now_epoch_ms());
    s.prepare_signals(&mut g, &signals, now);
    assert!(g.reminders.items[0].fired);
    assert!(!g.reminders.items[1].fired);
    assert!(
        matches!(&g.agent.spaces[&g.console_space.id].pending_trigger, Some(TriggerReason::GoalDue(summary)) if summary == "首轮检查")
    );
}
