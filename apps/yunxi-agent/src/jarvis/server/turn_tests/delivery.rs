// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use yunxi_contracts::delivery::{
    DELIVERY_PROTOCOL, Delivery, DeliveryReport, DeliveryState as Status,
};

pub(super) async fn claim(
    state: &JarvisAppState,
    h: HeaderMap,
    channel: &str,
    account: &str,
) -> Option<Delivery> {
    outbox::claim(
        State(state.clone()),
        h,
        Json(outbox::Claim {
            protocol: DELIVERY_PROTOCOL,
            channel: channel.into(),
            account: account.into(),
            owner_ready: true,
        }),
    )
    .await
    .unwrap()
    .0
}
pub(super) async fn report(
    state: &JarvisAppState,
    h: HeaderMap,
    a: &Delivery,
    status: Status,
    mid: Option<i32>,
) -> Result<Json<Value>, StatusCode> {
    outbox::report(
        State(state.clone()),
        h,
        Json(DeliveryReport {
            id: a.id.clone(),
            attempt: a.attempt,
            status,
            platform_message_id: mid,
            detail: "fixture".into(),
        }),
    )
    .await
}
pub(in crate::jarvis::server) async fn acknowledge(
    state: &JarvisAppState,
    h: HeaderMap,
    channel: &str,
) {
    for mid in 1..=32 {
        let Some(a) = claim(state, h.clone(), channel, "905").await else {
            return;
        };
        // 点赞回执必须绑定原消息。新发文本才会得到新的平台消息 ID。
        let receipt = if a.kind == "react" && a.room_id.starts_with("qq:group:") {
            a.target_message_id.expect("群表情缺少原消息 ID")
        } else {
            mid
        };
        let _ = report(state, h.clone(), &a, Status::Confirmed, Some(receipt))
            .await
            .unwrap();
    }
    panic!("unexpected unbounded delivery loop");
}

pub(super) async fn items(state: &JarvisAppState) -> Value {
    outbox::list(State(state.clone()), headers())
        .await
        .unwrap()
        .0["items"]
        .clone()
}

#[tokio::test]
async fn delivery_survives_disconnect_and_unknown_is_never_resent() {
    let rid = "qq:private:404";
    let f = Fixture::with_training(Some(all_permissions(rid))).await;
    let mut input = dm(404, "bluebird 你喜欢这个名字吗？", true);
    input["message_id"] = json!(83);
    input["self_id"] = json!(905);
    let result = submit(&f.state, input).await;
    assert_eq!(result["delivery_pending"], true);
    {
        let g = f.state.inner.lock().await;
        assert_eq!(g.agent.metrics.external_speaks, 0);
        assert!(g.neural_suite.pref_buffer.records.is_empty());
        assert!(g.agent.distillation.latest_by_space.is_empty());
        assert!(g.history.iter().all(|m| m.role != "yunxi"));
    }
    let state = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    assert!(claim(&state, headers(), "qq", "another").await.is_none());
    let (a, b) = tokio::join!(
        claim(&state, headers(), "qq", "905"),
        claim(&state, headers(), "qq", "905")
    );
    assert_ne!(a.is_some(), b.is_some());
    let action = a.or(b).unwrap();
    assert_eq!(action.id, result["reply_id"]);
    let state = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    assert_eq!(items(&state).await[0]["status"], "unknown");
    assert!(claim(&state, headers(), "qq", "905").await.is_none());
    let mut wrong = action.clone();
    wrong.attempt += 1;
    assert_eq!(
        report(&state, headers(), &wrong, Status::Confirmed, Some(901))
            .await
            .unwrap_err(),
        StatusCode::CONFLICT
    );
    assert!(
        report(&state, headers(), &action, Status::Confirmed, None)
            .await
            .is_err()
    );
    let mut events = state.sse_tx.subscribe();
    for _ in 0..2 {
        let _ = report(&state, headers(), &action, Status::Confirmed, Some(901))
            .await
            .unwrap();
    }
    assert!(
        report(&state, headers(), &action, Status::Failed, None)
            .await
            .is_err()
    );
    let mut replies = 0;
    while let Ok(raw) = events.try_recv() {
        let ev: Value = serde_json::from_str(&raw).unwrap();
        if ev["kind"] == "reply" {
            replies += 1;
        }
    }
    assert_eq!(replies, 1);
    let g = state.inner.lock().await;
    assert_eq!(g.agent.metrics.external_speaks, 1);
    assert_eq!(g.room_messages[rid].len(), 1);
    assert_eq!(g.room_messages[rid][0].id, action.id);
    assert_eq!(g.neural_suite.pref_buffer.records.len(), 1);
    assert_eq!(g.neural_suite.pref_buffer.records[0].kind, "observed");
    assert_eq!(g.neural_suite.pref_buffer.records[0].reward, 0.0);
    assert!(g.neural_suite.pref_buffer.kto_samples.is_empty());
    assert_eq!(g.agent.distillation.latest_by_space.len(), 1);
    drop(g);
    let state = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    assert!(claim(&state, headers(), "qq", "905").await.is_none());
    assert_eq!(items(&state).await[0]["platform_message_id"], 901);
    let g = state.inner.lock().await;
    assert_eq!(g.neural_suite.pref_buffer.records.len(), 1);
    assert_eq!(g.neural_suite.pref_buffer.records[0].kind, "observed");
    assert_eq!(g.neural_suite.pref_buffer.records[0].reward, 0.0);
    assert!(g.neural_suite.pref_buffer.kto_samples.is_empty());
}

#[tokio::test]
async fn failed_claim_retry_revocation_and_erasure_do_not_leak() {
    let rid = "qq:private:405";
    let f = Fixture::with_training(Some(all_permissions(rid))).await;
    let _ = submit(&f.state, dm(405, "bluebird 你觉得呢？", true)).await;
    let tmp = f.state.state_dir.join("jarvis-snapshot.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    let req = outbox::Claim {
        protocol: DELIVERY_PROTOCOL,
        channel: "qq".into(),
        account: "905".into(),
        owner_ready: true,
    };
    assert_eq!(
        outbox::claim(State(f.state.clone()), headers(), Json(req))
            .await
            .unwrap_err(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    std::fs::remove_dir(tmp).unwrap();
    let a = claim(&f.state, headers(), "qq", "905").await.unwrap();
    let _ = report(&f.state, headers(), &a, Status::Unknown, None)
        .await
        .unwrap();
    assert!(claim(&f.state, headers(), "qq", "905").await.is_none());
    {
        let mut g = f.state.inner.lock().await;
        g.agent.cfg.distillation_consent = Default::default();
    }
    let _ = report(&f.state, headers(), &a, Status::Confirmed, Some(11))
        .await
        .unwrap();
    {
        let g = f.state.inner.lock().await;
        assert!(g.neural_suite.pref_buffer.records.is_empty());
        assert!(g.agent.distillation.latest_by_space.is_empty());
    }
    let _ = submit(&f.state, dm(405, "yellowdog 你喜欢吗？", true)).await;
    let late = claim(&f.state, headers(), "qq", "905").await.unwrap();
    let _ = api_purge_room_memory(State(f.state.clone()), headers(), AxumPath(rid.into()))
        .await
        .unwrap();
    assert_eq!(
        report(&f.state, headers(), &late, Status::Confirmed, Some(12))
            .await
            .unwrap_err(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(items(&f.state).await, json!([]));
    let state = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    assert_eq!(items(&state).await, json!([]));
}

fn example_reaction(sid: &SpaceId) -> LoopTraceEntry {
    use yunxi_runtime::continuous::{DecisionLayer, DispatchOutcome, ReactKind};
    LoopTraceEntry {
        space_id: sid.clone(),
        at_ms: now_epoch_ms(),
        decision_layer: DecisionLayer::Layer1Habit,
        trigger: TriggerReason::GlanceEngaged("test".into()),
        card_chars: 0,
        card_preview: String::new(),
        reflex_latency_ms: None,
        evidence_used: vec![],
        outcome: DispatchOutcome {
            rejection: None,
            accepted_internal: vec![],
            dropped_internal_count: 0,
            accepted_external: ExternalAction::React {
                space_id: sid.clone(),
                kind: ReactKind::Sticker,
                detail: "🎉".into(),
            },
        },
    }
}

#[tokio::test]
async fn planned_reaction_has_immutable_target_and_cancel_blocks_trailing_bubbles() {
    let f = Fixture::new().await;
    let room = "qq:group:303";
    let input = json!({"message_type":"group","self_id":905,"group_id":303,"message_id":171,"user_id":3,"plain":"考试通过了！","settle":false});
    let _ = submit(&f.state, input.clone()).await;
    let sid = SpaceId(room.into());
    let mut entry = example_reaction(&sid);
    {
        let mut g = f.state.inner.lock().await;
        f.state
            .publish_entry(&mut g, &mut Receipt::default(), &entry);
    }
    let mut next = input;
    next["message_id"] = json!(172);
    next["user_id"] = json!(4);
    let _ = submit(&f.state, next).await;
    let a = claim(&f.state, headers(), "qq", "905").await.unwrap();
    assert_eq!(a.target_message_id, Some(171));
    assert_eq!(
        report(&f.state, headers(), &a, Status::Confirmed, Some(172))
            .await
            .unwrap_err(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        report(&f.state, headers(), &a, Status::Failed, Some(171))
            .await
            .unwrap_err(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(items(&f.state).await[0]["status"], "submitted");
    let _ = report(&f.state, headers(), &a, Status::Failed, None)
        .await
        .unwrap();
    {
        let mut g = f.state.inner.lock().await;
        assert_eq!(g.agent.metrics.external_reacts, 0);
        let mut r = Receipt::default();
        r.extras.push("第二条".into());
        entry.outcome.accepted_external = ExternalAction::Say {
            space_id: sid,
            text: "第一条".into(),
            reply_to: None,
        };
        f.state.publish_entry(&mut g, &mut r, &entry);
    }
    let first = claim(&f.state, headers(), "qq", "905").await.unwrap();
    assert_eq!(first.text, "第一条");
    assert!(claim(&f.state, headers(), "qq", "905").await.is_none());
    cancel(&f.state, room).await;
    let _ = report(&f.state, headers(), &first, Status::Confirmed, Some(12))
        .await
        .unwrap();
    assert_eq!(items(&f.state).await[0]["status"], "cancelled");
}

#[tokio::test]
async fn reminder_preserves_user_text_and_requires_owner_receipt() {
    let f = Fixture::new().await;
    let title = "  [自主复查] **确认** 2*3*4=24  ";
    let now = now_epoch_ms();
    let item = api_add_reminder(
        State(f.state.clone()),
        headers(),
        Json(AddReminderRequest {
            title: title.into(),
            due_at_ms: Some(now),
            in_seconds: None,
        }),
    )
    .await
    .unwrap()
    .0;
    {
        let mut g = f.state.inner.lock().await;
        let r = g.reminders.add("[自主复查] 自主观察".into(), now, now);
        g.reminders.items.last_mut().unwrap().review = Some(true);
        let due = f.state.enqueue_due(&mut g, now);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].summary, r.title);
        let _ = f.state.enqueue_due(&mut g, now);
        assert!(!g.reminders.items[0].fired);
    }
    assert_eq!(items(&f.state).await.as_array().unwrap().len(), 1);
    let without_owner = outbox::Claim {
        protocol: DELIVERY_PROTOCOL,
        channel: "qq".into(),
        account: "905".into(),
        owner_ready: false,
    };
    assert!(
        outbox::claim(State(f.state.clone()), headers(), Json(without_owner))
            .await
            .unwrap()
            .0
            .is_none()
    );
    assert_eq!(items(&f.state).await[0]["attempt"], 0);
    let a = claim(&f.state, headers(), "qq", "905").await.unwrap();
    assert_eq!(a.text, title);
    assert_eq!(a.signal_kind, "reminder");
    assert_eq!(a.room_id, CONSOLE_SPACE_ID);
    let _ = report(&f.state, headers(), &a, Status::Unknown, None)
        .await
        .unwrap();
    assert!(!f.state.inner.lock().await.reminders.items[0].fired);
    let old = std::fs::read(f.state.state_dir.join("reminders.json")).unwrap();
    let _ = report(&f.state, headers(), &a, Status::Confirmed, Some(93))
        .await
        .unwrap();
    assert!(f.state.inner.lock().await.reminders.items[0].fired);
    // 模拟发件箱落盘后、独立提醒文件改名前进程退出。
    std::fs::write(f.state.state_dir.join("reminders.json"), old).unwrap();
    let state = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    let g = state.inner.lock().await;
    assert!(g.reminders.items.iter().any(|i| i.id == item.id && i.fired));
    drop(g);
    assert!(claim(&state, headers(), "qq", "905").await.is_none());
}

#[tokio::test]
async fn late_unknown_receipt_cannot_steal_newer_learning_or_correction() {
    let room = "qq:private:802";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let s = &f.state;
    let _ = submit(s, dm(802, "bluebird 怎么样？", true)).await;
    let earlier = claim(s, headers(), "qq", "905").await.unwrap();
    let _ = report(s, headers(), &earlier, Status::Unknown, None)
        .await
        .unwrap();
    let _ = submit(s, dm(802, "换成 yellowdog 呢？", true)).await;
    let later = claim(s, headers(), "qq", "905").await.unwrap();
    let _ = report(s, headers(), &later, Status::Confirmed, Some(802))
        .await
        .unwrap();
    let old = s.inner.lock().await.inbox.feedback[room].clone();
    assert_eq!(old.id, later.id);
    let _ = report(s, headers(), &earlier, Status::Confirmed, Some(801))
        .await
        .unwrap();
    let q = TokenQuery {
        token: None,
        room_id: Some(room.into()),
        after: None,
    };
    let list = api_list_rooms(State(s.clone()), headers(), Query(q))
        .await
        .unwrap()
        .0;
    let row = list["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["meta"]["id"] == room)
        .unwrap();
    assert_eq!(row["feedback_id"], later.id);
    let g = s.inner.lock().await;
    assert_eq!(g.agent.metrics.external_speaks, 2);
    assert_eq!(g.neural_suite.pref_buffer.records.len(), 1);
    assert_eq!(g.inbox.feedback[room].sample, old.sample);
    assert_eq!(
        g.room_messages[room].back().unwrap().layer.as_deref(),
        Some("LateReceipt")
    );
}

#[tokio::test]
async fn revoked_pending_learning_is_removed_from_checkpoint_before_reconciliation() {
    let room = "qq:private:806";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let s = &f.state;
    let _ = submit(s, dm(806, "bluebird 怎么样？", true)).await;
    let action = claim(s, headers(), "qq", "905").await.unwrap();
    let dir = s.state_dir.as_ref();
    let pending = || {
        serde_json::from_slice::<Value>(&std::fs::read(dir.join("jarvis-snapshot.json")).unwrap())
            .unwrap()["outbox"]["rows"][0]["pending"]
            .clone()
    };
    assert!(pending()["feedback"].is_object() && pending()["evidence"]["sample"].is_object());
    std::fs::write(dir.join("jarvis-training.json"), b"{}").unwrap();
    let reloaded = JarvisAppState::initialize(&config(dir)).unwrap();
    assert!(
        pending()["feedback"].is_null()
            && pending()["episode"].is_null()
            && pending()["evidence"]["sample"].is_null()
    );
    let q = TokenQuery {
        token: None,
        room_id: None,
        after: None,
    };
    let unknown = api_status(State(reloaded.clone()), headers(), Query(q))
        .await
        .unwrap()
        .0["unknown_deliveries"]
        .clone();
    assert_eq!(unknown[0]["id"], action.id);
    assert!(unknown[0].get("text").is_none());
    let _ = report(&reloaded, headers(), &action, Status::Confirmed, Some(33))
        .await
        .unwrap();
    assert!(
        reloaded
            .inner
            .lock()
            .await
            .neural_suite
            .pref_buffer
            .records
            .is_empty()
    );
}

#[tokio::test]
async fn failed_reminder_is_not_reissued_after_recovery_or_history_eviction() {
    let f = Fixture::new().await;
    let s = &f.state;
    let now = now_epoch_ms();
    let item = api_add_reminder(
        State(s.clone()),
        headers(),
        Json(AddReminderRequest {
            title: "到期不自动重发".into(),
            due_at_ms: Some(now),
            in_seconds: None,
        }),
    )
    .await
    .unwrap()
    .0;
    s.enqueue_due(&mut *s.inner.lock().await, now);
    let action = claim(s, headers(), "qq", "905").await.unwrap();
    let before = std::fs::read(s.state_dir.join("reminders.json")).unwrap();
    let _ = report(s, headers(), &action, Status::Failed, None)
        .await
        .unwrap();
    std::fs::write(s.state_dir.join("reminders.json"), before).unwrap();
    let recovered = JarvisAppState::initialize(&config(&s.state_dir)).unwrap();
    let mut g = recovered.inner.lock().await;
    let saved = g.reminders.items.iter().find(|r| r.id == item.id).unwrap();
    assert!(!saved.fired && saved.delivery_failed_at_ms.is_some());
    g.outbox = Default::default();
    recovered.enqueue_due(&mut g, now);
    drop(g);
    assert!(claim(&recovered, headers(), "qq", "905").await.is_none());
}

#[tokio::test]
async fn bridge_challenge_needs_current_pair_and_live_subscriber() {
    use yunxi_contracts::delivery::BridgeProbe;
    let f = Fixture::with_training(None).await;
    let s = &f.state;
    let mut probe = BridgeProbe {
        nonce: "010abcdef".into(),
        protocol: DELIVERY_PROTOCOL,
        revision: s.revision.to_string(),
    };
    let send = |h, p: &BridgeProbe| bridge_probe(State(s.clone()), h, Json(p.clone()));
    assert_eq!(
        send(HeaderMap::new(), &probe).await.unwrap_err(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(headers(), &probe).await.unwrap_err(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let mut rx = s.sse_tx.subscribe();
    probe.protocol += 1;
    assert_eq!(
        send(headers(), &probe).await.unwrap_err(),
        StatusCode::CONFLICT
    );
    probe.protocol -= 1;
    probe.revision.push('x');
    assert_eq!(
        send(headers(), &probe).await.unwrap_err(),
        StatusCode::CONFLICT
    );
    probe.revision.pop();
    probe.nonce.push('g');
    assert_eq!(
        send(headers(), &probe).await.unwrap_err(),
        StatusCode::BAD_REQUEST
    );
    probe.nonce.pop();
    assert!(rx.try_recv().is_err());
    assert_eq!(send(headers(), &probe).await.unwrap().0.nonce, probe.nonce);
    let event: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(event["kind"], "bridge_probe");
    assert_eq!(event["signal_kind"], probe.nonce);
    assert!(items(s).await.as_array().unwrap().is_empty());
    s.snapshot_write_failed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        send(headers(), &probe).await.unwrap_err(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn late_receipt_cannot_hide_a_queued_question_or_append_a_second_copy() {
    let f = Fixture::new().await;
    let s = &f.state;
    let room = SpaceId("qq:private:831".into());
    let _ = submit(s, dm(831, "bluebird 今天怎么样？", true)).await;
    let earlier = claim(s, headers(), "qq", "905").await.unwrap();
    let question = "小狐狸最近开心吗？";
    assert_eq!(submit(s, dm(831, question, false)).await["queued"], true);
    let _ = report(s, headers(), &earlier, Status::Confirmed, Some(8311))
        .await
        .unwrap();
    {
        let mut g = s.inner.lock().await;
        assert_eq!(
            g.room_messages[&room.0].back().unwrap().layer.as_deref(),
            Some("LateReceipt")
        );
        assert_eq!(
            g.agent.spaces[&room].pending_message().0,
            question,
            "旧回执截断等待派工的输入"
        );
        let now = g.clock(now_epoch_ms());
        g.close_debounce(&room, now);
    }
    s.dispatch_due().await;
    s.wait_for_workers().await;
    acknowledge(s, headers(), "qq").await;
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].as_str().unwrap().matches(question).count())
            .sum::<usize>(),
        1,
        "连续 user 合并后的内嵌问题和单独追加的问题必须合计一次"
    );
    assert!(
        messages.iter().all(|m| m["role"] != "assistant"),
        "不能把历史回执伪装成新发言"
    );
    assert_eq!(messages.last().unwrap()["content"], question);
    drop(requests);
    let g = s.inner.lock().await;
    assert_eq!(g.agent.metrics.external_speaks, 2);
    assert!(
        g.brain_log
            .iter()
            .any(|entry| entry.room_id == room.0 && entry.trigger_summary == question)
    );
}

#[tokio::test]
async fn late_group_reaction_and_trailing_bubble_are_history_only() {
    let f = Fixture::new().await;
    let s = &f.state;
    for (id, bubble) in [(330, false), (331, true)] {
        let room = SpaceId(format!("qq:group:{id}"));
        let input = |mid, text| {
            json!({"message_type":"group","self_id":905,"group_id":id,
            "message_id":mid,"user_id":3,"plain":text,"settle":false})
        };
        let _ = submit(s, input(1701, "考试通过了！")).await;
        {
            let mut g = s.inner.lock().await;
            let st = g.agent.spaces.get_mut(&room).unwrap();
            st.advance_watermark();
            st.pending_due_at_ms = None;
            let mut entry = example_reaction(&room);
            let mut receipt = Receipt::default();
            if bubble {
                entry.outcome.accepted_external = ExternalAction::Say {
                    space_id: room.clone(),
                    text: "开头".into(),
                    reply_to: None,
                };
                receipt.pace_ms = Some(250);
                receipt.extras.push("结尾".into());
            }
            s.publish_entry(&mut g, &mut receipt, &entry);
        }
        let mut action = claim(s, headers(), "qq", "905").await.unwrap();
        if bubble {
            let _ = report(s, headers(), &action, Status::Confirmed, Some(71))
                .await
                .unwrap();
            action = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(a) = claim(s, headers(), "qq", "905").await {
                        break a;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(action.text, "结尾");
        }
        let question = "你今天怎么样？";
        let _ = submit(s, input(1702, question)).await;
        let _ = report(
            s,
            headers(),
            &action,
            Status::Confirmed,
            Some(if bubble { 72 } else { 1701 }),
        )
        .await
        .unwrap();
        let g = s.inner.lock().await;
        assert_eq!(
            g.room_messages[&room.0].back().unwrap().layer.as_deref(),
            Some("LateReceipt")
        );
        assert_eq!(g.agent.spaces[&room].pending_message().0, question);
    }
    let g = s.inner.lock().await;
    assert_eq!(g.agent.metrics.external_reacts, 1);
    assert_eq!(g.agent.metrics.external_speaks, 1);
}
