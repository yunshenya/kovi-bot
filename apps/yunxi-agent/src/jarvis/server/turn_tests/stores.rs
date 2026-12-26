// SPDX-License-Identifier: GPL-3.0-only
use super::*;

async fn ticket(s: &JarvisAppState, tool: &str, args: Value) -> String {
    let call = ToolCallRequest {
        tool: tool.into(),
        args,
    };
    let r = s
        .execute_tool_call_with_taint(&call, CONSOLE_SPACE_ID, &["search_web".into()], true)
        .await;
    assert_eq!(r.status, "pending_approval", "{r:?}");
    let g = s.inner.lock().await;
    let t = g.approvals.tickets.last().unwrap();
    assert_eq!(t.tool, tool);
    t.id.clone()
}

#[tokio::test]
async fn damaged_auxiliary_files_are_never_overwritten() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    for name in [
        "approvals.json",
        "reminders.json",
        "notes.json",
        "persona.json",
        "url-watches.json",
        "jepa-weights.json",
    ] {
        let path = dir.join(name);
        let before = std::fs::read(&path).ok();
        std::fs::write(&path, b"{broken").unwrap();
        assert!(
            JarvisAppState::initialize(&config(dir)).is_err(),
            "{name} corrupt"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
        match before {
            Some(b) => std::fs::write(&path, b).unwrap(),
            None => std::fs::remove_file(path).unwrap(),
        }
    }
}

#[tokio::test]
async fn disk_failure_neither_acknowledges_nor_installs_partial_state() {
    let f = Fixture::new().await;
    let s = &f.state;
    for file in ["reminders", "notes", "persona", "approvals", "url-watches"] {
        std::fs::create_dir(s.state_dir.join(format!("{file}.json.tmp"))).unwrap();
    }
    let res = api_add_reminder(
        State(s.clone()),
        headers(),
        Json(AddReminderRequest {
            title: "不会落盘".into(),
            in_seconds: Some(50),
            due_at_ms: None,
        }),
    )
    .await;
    assert_eq!(res.unwrap_err(), StatusCode::INTERNAL_SERVER_ERROR);
    let persona = PersonaConfig {
        display_name: "uncommitted".into(),
        ..Default::default()
    };
    assert!(
        api_set_persona(State(s.clone()), headers(), Json(persona))
            .await
            .is_err()
    );
    for (tool, args) in [
        ("save_note", json!({"key":"failure","content":"test"})),
        ("add_url_watch", json!({"url":"https://example.org"})),
        ("schedule_self", json!({"topic":"test"})),
        ("create_reminder", json!({"title":"test"})),
        ("restart_service", json!({"unit":"bogus.service"})),
    ] {
        let rec = s
            .execute_tool_call(
                &ToolCallRequest {
                    tool: tool.into(),
                    args,
                },
                CONSOLE_SPACE_ID,
            )
            .await;
        assert_eq!(rec.status, "error", "{rec:?}");
    }
    let g = s.inner.lock().await;
    assert!(g.reminders.items.is_empty());
    assert!(g.notes.notes.is_empty());
    assert!(g.approvals.tickets.is_empty());
    assert!(g.dynamic_urls.is_empty());
    assert_ne!(g.persona.display_name, "uncommitted");
    assert!(
        !g.neural_suite
            .hopfield
            .traces
            .iter()
            .any(|t| t.key_tag == "failure")
    );
}

#[tokio::test]
async fn approval_writes_the_validated_operation_exactly_once() {
    let f = Fixture::new().await;
    let s = &f.state;
    let id = ticket(
        s,
        "create_reminder",
        json!({"title":"实测提醒","in_seconds":30}),
    )
    .await;
    let approve = |id: String| storage::approve(State(s.clone()), headers(), AxumPath(id));
    let (a, b) = tokio::join!(approve(id.clone()), approve(id.clone()));
    let (a, b) = if a.is_ok() { (a, b) } else { (b, a) };
    let result = a.unwrap().0;
    assert_eq!(result["ok"], true);
    assert!(result["ticket"]["execution_id"].is_string());
    assert_eq!(b.unwrap_err().0, StatusCode::CONFLICT);
    let item = {
        let g = s.inner.lock().await;
        assert_eq!(g.reminders.items.len(), 1);
        g.reminders.items[0].clone()
    };
    for (op, args) in [
        ("delete_reminder", json!({"id":item.id})),
        ("schedule_self", json!({"topic":"复查"})),
        ("add_url_watch", json!({"url":"https://example.org/probe"})),
        ("save_note", json!({"key":"verified","content":"一次"})),
    ] {
        let id = ticket(s, op, args).await;
        assert_eq!(
            approve(id).await.unwrap().0["ticket"]["status"],
            "executed",
            "{op}"
        );
    }
    let bad = ticket(s, "save_note", json!({"content":" "})).await;
    let failed = approve(bad).await.unwrap().0;
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["ticket"]["status"], "failed");
    let state = JarvisAppState::initialize(&config(&s.state_dir)).unwrap();
    let g = state.inner.lock().await;
    assert_eq!(g.notes.notes["verified"].content, "一次");
    assert_eq!(g.reminders.items.len(), 1);
    assert_eq!(g.reminders.items[0].review, Some(true));
    assert!(g.watch_urls.contains(&"https://example.org/probe".into()));
    assert!(g.approvals.tickets.iter().all(|t| t.execution_id.is_some()));
}

#[tokio::test]
async fn ticket_claim_blocks_races_and_survives_crash_as_unknown() {
    let f = Fixture::new().await;
    let s = &f.state;
    let id = ticket(s, "save_note", json!({"content":"test"})).await;
    {
        let mut g = s.inner.lock().await;
        let mut wrong = storage::claim_ticket(s, &mut g, &id).unwrap();
        assert!(storage::claim_ticket(s, &mut g, &id).is_err());
        wrong.execution_id = Some("stale-token".into());
        assert!(storage::finish_ticket(s, &mut g, &wrong, "executed", "bad".into()).is_err());
        let saved = ApprovalStore::load(&s.state_dir.join("approvals.json")).unwrap();
        assert_eq!(saved.tickets[0].status, "executing");
    }
    let state = JarvisAppState::initialize(&config(&s.state_dir)).unwrap();
    assert_eq!(
        state.inner.lock().await.approvals.tickets[0].status,
        "unknown"
    );
    assert_eq!(
        storage::approve(State(state.clone()), headers(), AxumPath(id))
            .await
            .unwrap_err()
            .0,
        StatusCode::CONFLICT
    );
    assert!(state.inner.lock().await.notes.notes.is_empty());
}

#[tokio::test]
async fn failed_claim_is_retryable_but_failed_final_write_needs_reconciliation() {
    let f = Fixture::new().await;
    let s = &f.state;
    let id = ticket(s, "save_note", json!({"content":"test"})).await;
    let tmp = s.state_dir.join("approvals.json.tmp");
    std::fs::create_dir(&tmp).unwrap();
    assert!(
        storage::approve(State(s.clone()), headers(), AxumPath(id.clone()))
            .await
            .is_err()
    );
    assert!(
        storage::reject(State(s.clone()), headers(), AxumPath(id.clone()))
            .await
            .is_err()
    );
    let mut g = s.inner.lock().await;
    assert_eq!(g.approvals.tickets[0].status, "pending");
    assert!(g.notes.notes.is_empty());
    std::fs::remove_dir(&tmp).unwrap();
    let claim = storage::claim_ticket(s, &mut g, &id).unwrap();
    std::fs::create_dir(&tmp).unwrap();
    assert!(storage::finish_ticket(s, &mut g, &claim, "executed", "test".into()).is_err());
    assert_eq!(g.approvals.tickets[0].status, "unknown");
    assert!(storage::claim_ticket(s, &mut g, &id).is_err());
}

#[test]
fn bounded_approval_history_never_evicts_unresolved_tickets() {
    let mut store = ApprovalStore::default();
    let create = |store: &mut ApprovalStore| {
        store.create("room", "save_note".into(), json!({}), "test".into(), 1000)
    };
    let mut ids = std::collections::BTreeSet::new();
    for _ in 0..80 {
        assert!(ids.insert(create(&mut store).unwrap().id));
    }
    assert!(create(&mut store).is_err());
    store.tickets[10].status = "executed".into();
    assert!(ids.insert(create(&mut store).unwrap().id));
    assert_eq!(store.tickets.len(), 80);
    assert_eq!(store.tickets[0].id, "apr-1000-1");
}

#[tokio::test]
async fn room_creation_requires_a_checkpoint_and_recovers_only_live_rooms() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    let create = || {
        api_create_room(
            State(f.state.clone()),
            headers(),
            Json(CreateRoomRequest {
                id: "recovered".into(),
                title: "自建房间".into(),
                member_count: Some(31),
            }),
        )
    };
    let blocked = dir.join("jarvis-snapshot.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(
        create().await.unwrap_err(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let id = "room:recovered";
    {
        let g = f.state.inner.lock().await;
        assert!(!g.rooms.contains_key(id));
        assert!(!g.agent.spaces.contains_key(&SpaceId(id.into())));
    }
    std::fs::remove_dir(blocked).unwrap();
    assert_eq!(create().await.unwrap().0["room_id"], id);
    let restored = JarvisAppState::initialize(&config(dir)).unwrap();
    let list = api_list_rooms(
        State(restored.clone()),
        headers(),
        Query(TokenQuery {
            room_id: Some(id.into()),
            after: Some("old-cursor".into()),
            token: None,
        }),
    )
    .await
    .unwrap()
    .0;
    let row = list["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["meta"]["id"] == id)
        .unwrap();
    assert_eq!(row["meta"]["title"], "自建房间");
    assert_eq!(row["meta"]["member_count"], 31);
    assert_eq!(row["messages"], json!([]));
    assert_eq!(row["reset"], true);
    let file = dir.join("jarvis-snapshot.json");
    let mut snapshot: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let index = snapshot
        .as_object_mut()
        .unwrap()
        .remove("room_index")
        .unwrap();
    assert!(index[id].get("messages").is_none());
    std::fs::write(&file, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let legacy = JarvisAppState::initialize(&config(dir)).unwrap();
    let g = legacy.inner.lock().await;
    assert_eq!(g.rooms[id].member_count, 31);
    assert_eq!(g.rooms[id].title, id);
    assert_eq!(g.rooms[id].platform, "web");
    drop(g);
    snapshot["room_index"] = index;
    snapshot["room_index"][id]["id"] = json!("room:wrong");
    std::fs::write(&file, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    assert!(JarvisAppState::initialize(&config(dir)).is_err());
}
