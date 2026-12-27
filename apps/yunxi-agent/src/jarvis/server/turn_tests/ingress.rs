// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use crate::jarvis::server::ingress::Origin;
use std::fs;

#[tokio::test]
async fn retransmission_cannot_cancel_the_only_reply() {
    let f = Fixture::new().await;
    let mut input = dm(402, "帮忙停在这里，今天开心吗？", true);
    input["is_owner"] = json!(true);
    input["message_id"] = json!(123);
    let state = f.state.clone();
    let original = input.clone();
    let first = tokio::spawn(async move { send(&state, original).await });
    tokio::time::timeout(Duration::from_secs(12), f.model.started.notified())
        .await
        .unwrap();
    input["settle"] = json!(false);
    input["message_id"] = json!("123");
    let retry = send(&f.state, input).await;
    f.model.release.notify_one();
    let result = first.await.unwrap();
    let g = f.state.inner.lock().await;
    assert_eq!(retry["duplicate"], true);
    assert!(result["reply"].is_string());
    assert_eq!(g.cancel_seq("qq:private:402"), 1);
    assert_eq!(g.agent.metrics.dedup_dropped, 1);
    assert_eq!(
        g.room_messages["qq:private:402"]
            .iter()
            .filter(|m| m.role != "yunxi")
            .count(),
        1
    );
}

#[tokio::test]
async fn stable_ids_override_text_and_survive_the_checkpoint() {
    let f = Fixture::new().await;
    let mut packet = dm(91, "同一句", false);
    for (account, id, room) in [(4, 77, 91), (4, 78, 91), (5, 78, 91), (5, 78, 92)] {
        packet["user_id"] = json!(room);
        packet["message_id"] = json!(id);
        packet["self_id"] = json!(account);
        assert_eq!(send(&f.state, packet.clone()).await["queued"], true);
    }
    let room = "qq:private:91";
    {
        let g = f.state.inner.lock().await;
        assert_eq!(g.room_messages[room].len(), 3);
        assert_eq!(g.agent.spaces[&SpaceId(room.into())].recent_lines.len(), 3);
        assert_eq!(
            g.agent.spaces[&SpaceId("qq:private:92".into())]
                .recent_lines
                .len(),
            1
        );
        f.state.persist_for_api(&g, now_epoch_ms()).unwrap();
    }
    let state = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    packet["plain"] = json!("重放时正文变化");
    assert_eq!(send(&state, packet).await["duplicate"], true);
}

#[tokio::test]
async fn different_images_keep_their_event_order_and_caption() {
    use crate::jarvis::multimodal::VisionEndpointConfig;
    let mut f = Fixture::new().await;
    f.state.multimodal_cfg = Arc::new(MultimodalConfig {
        vision: Some(VisionEndpointConfig {
            chat_url: f.state.llm_cfg.chat_url.clone().unwrap(),
            model_name: "vision".into(),
            api_key: "fixture".into(),
            source: "test".into(),
            timeout_secs: 10,
        }),
        ..Default::default()
    });
    let inbound = parse_platform_webhook("onebot", &dm(555, "看看这一张？", false)).unwrap();
    for (url, settle) in [("PHOTO_A", 0), ("PHOTO_B", -1)] {
        let att = MediaAttachment {
            kind: "image".into(),
            media_url: None,
            mime_type: "image/jpeg".into(),
            summary: "图".into(),
            width: None,
            height: None,
        };
        let _ = f
            .state
            .ingest_with_media(
                inbound.clone(),
                settle,
                Some(InputMedia::Image(
                    att,
                    format!("data:image/jpeg;base64,{url}"),
                )),
            )
            .await;
    }
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 1);
    let photos: Vec<_> = requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .filter(|v| v.iter().any(|p| p["type"] == "image_url"))
        .collect();
    assert_eq!(photos.len(), 2);
    for (i, tag) in ["PHOTO_A", "PHOTO_B"].into_iter().enumerate() {
        assert_eq!(photos[i].len(), 2);
        assert!(
            photos[i][1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .ends_with(tag)
        );
    }
}

#[tokio::test]
async fn ordered_preprocessing_does_not_block_other_rooms_or_resurrect_cancelled_input() {
    let f = Fixture::new().await;
    let a = parse_platform_webhook("onebot", &dm(91, "first", false)).unwrap();
    let b = parse_platform_webhook("onebot", &dm(91, "second", false)).unwrap();
    let first = f
        .state
        .reserve_input(&a, Origin::default(), "")
        .await
        .unwrap();
    let mut second = Box::pin(f.state.reserve_input(&b, Origin::default(), ""));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut second)
            .await
            .is_err()
    );
    assert_eq!(send(&f.state, dm(92, "other", false)).await["queued"], true);
    f.state.inner.lock().await.cancel_turn(&a.room_id);
    let r = f.state.ingest_reserved(a, 0, None, first).await;
    assert_eq!(r["cancelled"], true);
    assert!(second.await.is_err());
    let g = f.state.inner.lock().await;
    assert!(!g.room_messages.contains_key(&b.room_id));
    assert_eq!(g.room_messages["qq:private:92"].len(), 1);
}

#[tokio::test]
async fn cold_start_and_rhythm_do_not_invent_or_mix_evidence() {
    let rooms = ["qq:group:910", "qq:group:911"];
    let f = Fixture::with_training(Some(
        json!({"allowed_online_spaces":rooms,"allowed_content_spaces":rooms}),
    ))
    .await;
    for (room, text) in [(910, "群一片段"), (911, "群二片段")] {
        let v = json!({"user_id":66,"message_type":"group","group_id":room,"plain":text,"settle":false});
        assert_eq!(
            parse_platform_webhook("onebot", &v).unwrap().sender_role,
            "peer"
        );
        assert_eq!(send(&f.state, v).await["queued"], true);
    }
    let g = f.state.inner.lock().await;
    let p = &g.neural_suite.turn_eou.speaker_profiles;
    assert_eq!(p.len(), 2);
    for (room, text) in rooms.into_iter().zip(["群一片段", "群二片段"]) {
        let profile = &p[&turns::rhythm_key(room, "qq:66")];
        assert_eq!(profile.burst_chunks.len(), 1);
        assert_eq!(profile.burst_chunks[0].0, text);
    }
    let observed = g
        .agent
        .relationships
        .get(&PrincipalId("p:qq:66".into()))
        .map_or(0., |r| r.exchanges_decayed);
    assert!(observed <= 2.);
}

#[tokio::test]
async fn cancelled_vision_writes_no_file_or_memory() {
    use crate::jarvis::multimodal::VisionEndpointConfig;
    use base64::Engine;
    let mut f = Fixture::new().await;
    let room = "room:cancel-picture";
    f.state.multimodal_cfg = Arc::new(MultimodalConfig {
        vision: Some(VisionEndpointConfig {
            chat_url: f.state.llm_cfg.chat_url.clone().unwrap(),
            model_name: "vision".into(),
            api_key: "fixture".into(),
            source: "test".into(),
            timeout_secs: 10,
        }),
        ..Default::default()
    });
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(5, 6)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    let raw = base64::engine::general_purpose::STANDARD.encode(bytes.into_inner());
    let data = json!({"image_base64":raw,"caption":"停在这里","room_id":room,"message_id":"pic-1","settle":false});
    let job = tokio::spawn(api_multimodal_image(
        State(f.state.clone()),
        headers(),
        Json(serde_json::from_value(data).unwrap()),
    ));
    tokio::time::timeout(Duration::from_secs(8), f.model.started.notified())
        .await
        .unwrap();
    cancel(&f.state, room).await;
    f.model.release.notify_one();
    let out = job.await.unwrap().unwrap().0;
    assert_eq!(out["cancelled"], true);
    let g = f.state.inner.lock().await;
    assert!(!g.room_messages.contains_key(room));
    let evidence = f.state.usage.summary();
    let vision = &evidence["by_purpose"]["vision_describe"];
    assert_eq!(vision["attempts"], 1);
    assert_eq!(vision["missing_input"], 1);
    assert!(vision["input_tokens"].is_null());
    assert!(!g.room_multimodal_affect.contains_key(room));
    assert!(
        g.neural_suite
            .hopfield
            .traces
            .iter()
            .all(|t| !t.key_tag.contains(room))
    );
    assert_eq!(
        std::fs::read_dir(f.state.state_dir.join("media"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn audio_reply_and_stream_share_id_and_retries_do_no_work() {
    let f = Fixture::new().await;
    let mut stream = f.state.sse_tx.subscribe();
    let data =
        json!({"message_id":11,"room_id":"room:voice","transcript":"bluebird 你觉得怎么样？"});
    let mut first = String::new();
    for retry in [false, true] {
        let out = api_multimodal_audio(
            State(f.state.clone()),
            headers(),
            Json(serde_json::from_value(data.clone()).unwrap()),
        )
        .await
        .unwrap()
        .0;
        if retry {
            assert_eq!(out["duplicate"], true);
        } else {
            first = out["reply_id"].as_str().unwrap().into();
        }
    }
    let mut replies = Vec::new();
    while let Ok(raw) = stream.try_recv() {
        let p: Value = serde_json::from_str(&raw).unwrap();
        assert!(p["event_id"].is_string());
        if p["kind"] == "reply" {
            replies.push(p["event_id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(replies, vec![first]);
    assert_eq!(f.model.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn synchronous_settlement_keeps_other_deadlines_and_room_cursor() {
    let f = Fixture::new().await;
    let _ = submit(&f.state, dm(941, "bluebird 你觉得这个名字呢？", false)).await;
    let other = SpaceId("qq:private:941".into());
    let (due, offset) = {
        let mut g = f.state.inner.lock().await;
        let due = g.clock(now_epoch_ms()) + 2_500;
        g.agent.spaces.get_mut(&other).unwrap().pending_due_at_ms = Some(due);
        (due, g.sim_clock_offset_ms)
    };
    let mut msg = parse_platform_webhook("onebot", &dm(942, "yellowdog 怎么样？", true)).unwrap();
    msg.platform_kind = PlatformKind::Workshop;
    msg.room_id = "room:local".into();
    let out = f.state.ingest_normalized_message(msg, 9_000).await;
    assert!(out["reply"].is_string());
    {
        let g = f.state.inner.lock().await;
        assert_eq!(g.sim_clock_offset_ms, offset);
        assert_eq!(g.agent.spaces[&other].pending_due_at_ms, Some(due));
    }
    assert_eq!(f.model.requests.lock().await.len(), 1);
    let query = |after| TokenQuery {
        room_id: Some("room:local".into()),
        after,
        token: None,
    };
    let first = api_list_rooms(State(f.state.clone()), headers(), Query(query(None)))
        .await
        .unwrap()
        .0;
    let rooms = first["rooms"].as_array().unwrap();
    assert!(
        rooms
            .iter()
            .filter(|r| r["meta"]["id"] != "room:local")
            .all(|r| r.get("messages").is_none())
    );
    let msg = &rooms
        .iter()
        .find(|r| r["meta"]["id"] == "room:local")
        .unwrap()["messages"];
    assert_eq!(msg.as_array().unwrap().len(), 2);
    let second = api_list_rooms(
        State(f.state.clone()),
        headers(),
        Query(query(Some(msg[0]["id"].as_str().unwrap().into()))),
    )
    .await
    .unwrap()
    .0;
    let tail = second["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["meta"]["id"] == "room:local")
        .unwrap();
    assert_eq!(tail["messages"], json!([msg[1]]));
    assert_eq!(tail["reset"], false);
    let status = api_status(State(f.state.clone()), headers(), Query(query(None)))
        .await
        .unwrap()
        .0;
    assert_eq!(status["history"], *msg);
}

fn stable_dm(user: u64, id: i64, text: &str) -> Value {
    let mut v = dm(user, text, false);
    v["self_id"] = json!(55);
    v["message_id"] = json!(id);
    v["is_owner"] = json!(true);
    v
}

async fn reject_write(state: &JarvisAppState, packet: Value) {
    let err = api_platform_webhook(
        State(state.clone()),
        headers(),
        AxumPath("onebot".into()),
        Json(packet),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        state
            .snapshot_write_failed
            .load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[tokio::test]
async fn acknowledged_input_replays_once_across_both_commit_windows() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    let packet = stable_dm(601, 81, "想听听今天的状态？");
    assert_eq!(submit(&f.state, packet).await["queued"], true);
    let path = dir.join("jarvis-ingress.json");
    let journal = fs::read(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let id = SpaceId("qq:private:601".to_string());
    let replay = JarvisAppState::initialize(&config(dir)).unwrap();
    {
        let g = replay.inner.lock().await;
        let space = &g.agent.spaces[&id];
        assert_eq!(space.pending_message().0, "想听听今天的状态？");
        assert!(space.pending_due_at_ms.is_some());
        assert_eq!(g.room_messages[&id.0].len(), 1);
        assert_eq!(g.inbox.targets[&id.0].account, "55");
    }
    assert!(!path.exists());
    // 快照已经发布，日志尚未删除就退出。
    fs::write(&path, journal).unwrap();
    let again = JarvisAppState::initialize(&config(dir)).unwrap();
    assert!(!path.exists());
    assert_eq!(
        submit(&again, stable_dm(601, 81, "同一条重投，正文不同")).await["duplicate"],
        true
    );
    let g = again.inner.lock().await;
    assert!(!g.room_messages.contains_key(&id.0));
    assert_eq!(g.agent.spaces[&id].recent_lines.len(), 1);
}

#[tokio::test]
async fn journal_failure_does_not_consume_id_or_interrupt_old_turn() {
    let f = Fixture::new().await;
    let path = f.state.state_dir.join("jarvis-ingress.json.tmp");
    let original = owner_turn(&f, 602).await;
    let packet = stable_dm(602, 82, "等我再看看。");
    let mut rx = f.state.sse_tx.subscribe();
    fs::create_dir(&path).unwrap();
    reject_write(&f.state, packet.clone()).await;
    {
        let g = f.state.inner.lock().await;
        assert!(original.current(&g));
        assert_eq!(g.room_messages["qq:private:602"].len(), 1);
        assert!(rx.try_recv().is_err());
    }
    fs::remove_dir(&path).unwrap();
    assert_eq!(submit(&f.state, packet).await["queued"], true);
    assert!(!original.current(&*f.state.inner.lock().await));
}

#[tokio::test]
async fn invalid_input_journal_aborts_before_overwriting_evidence() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    let path = dir.join("jarvis-ingress.json");
    assert_eq!(
        submit(&f.state, stable_dm(603, 83, "未修改")).await["queued"],
        true
    );
    let data = fs::read_to_string(&path).unwrap();
    let broken = data.replace("未修改", "被改动");
    assert_ne!(data, broken);
    fs::write(&path, &broken).unwrap();
    assert!(JarvisAppState::initialize(&config(dir)).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), broken);
    fs::write(&path, data).unwrap();
    fs::write(dir.join("jarvis-ingress.json.tmp"), b"{").unwrap();
    let restored = JarvisAppState::initialize(&config(dir)).unwrap();
    assert!(!dir.join("jarvis-ingress.json.tmp").exists());
    assert_eq!(
        submit(&restored, stable_dm(603, 83, "重投")).await["duplicate"],
        true
    );
}

#[tokio::test]
async fn full_journal_keeps_the_old_batch_until_checkpoint_succeeds() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    let path = dir.join("jarvis-ingress.json");
    let blocker = dir.join("jarvis-snapshot.json.tmp");
    for id in 1..=64 {
        assert_eq!(
            submit(&f.state, stable_dm(604, id, &format!("消息 {id}"))).await["queued"],
            true
        );
    }
    let bytes = fs::read(&path).unwrap();
    fs::create_dir(&blocker).unwrap();
    let next = stable_dm(604, 65, "下一批");
    reject_write(&f.state, next.clone()).await;
    assert_eq!(fs::read(&path).unwrap(), bytes);
    fs::remove_dir(&blocker).unwrap();
    assert_eq!(submit(&f.state, next).await["queued"], true);
    let journal: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(journal["events"].as_array().unwrap().len(), 1);
    let restored = JarvisAppState::initialize(&config(dir)).unwrap();
    for id in [1, 64, 65] {
        assert_eq!(
            submit(&restored, stable_dm(604, id, "重试")).await["duplicate"],
            true
        );
    }
}

#[tokio::test]
async fn replay_obeys_a_pending_erasure_without_losing_neighbor_inputs() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    for (user, text) in [(605, "只清理此房间"), (606, "保留隔壁")] {
        assert_eq!(
            submit(&f.state, stable_dm(user, 10, text)).await["queued"],
            true
        );
    }
    let room = "qq:private:605";
    fs::write(
        dir.join("jarvis-erasure.pending"),
        json!({"room":room,"media":[]}).to_string(),
    )
    .unwrap();
    let restored = JarvisAppState::initialize(&config(dir)).unwrap();
    assert!(!dir.join("jarvis-ingress.json").exists());
    assert!(!dir.join("jarvis-erasure.pending").exists());
    let g = restored.inner.lock().await;
    assert!(!g.agent.spaces.contains_key(&SpaceId(room.to_owned())));
    assert!(!g.rooms.contains_key(room));
    assert_eq!(
        g.agent.spaces[&SpaceId("qq:private:606".to_owned())]
            .pending_message()
            .0,
        "保留隔壁"
    );
    assert!(
        !fs::read_to_string(dir.join("jarvis-snapshot.json"))
            .unwrap()
            .contains("只清理此房间")
    );
}

#[tokio::test]
async fn pending_tool_requires_a_checkpoint_before_its_first_write() {
    for checkpoint in [true, false] {
        let f = Fixture::new().await;
        let dir = &f.state.state_dir;
        assert_eq!(
            submit(&f.state, stable_dm(607, 41, "请记一下名字")).await["queued"],
            true
        );
        if checkpoint {
            let g = f.state.inner.lock().await;
            f.state.persist_for_api(&g, now_epoch_ms()).unwrap();
        }
        let fence = {
            let mut g = f.state.inner.lock().await;
            let now = g.clock(now_epoch_ms()) + 5000;
            let turn = f
                .state
                .prepare_batch(&mut g, now)
                .turns
                .into_iter()
                .find(|t| t.prep.space_id.0 == "qq:private:607")
                .unwrap();
            TurnFence::new(&turn.prep, turn.seq)
        };
        assert!(fence.allows_owner_tools());
        let save = invocation(
            "write-one",
            "save_note",
            json!({"key":"from-replay","content":"猫"}),
        );
        let blocker = dir.join("jarvis-snapshot.json.tmp");
        fs::create_dir(&blocker).unwrap();
        let mut receipt = Receipt::default();
        assert!(
            f.state
                .invoke(&fence, &save, &[], &mut receipt)
                .await
                .is_none()
        );
        assert!(
            !f.state
                .inner
                .lock()
                .await
                .notes
                .notes
                .contains_key("from-replay")
        );
        assert_eq!(dir.join("jarvis-ingress.json").exists(), !checkpoint);
        fs::remove_dir(&blocker).unwrap();
        assert_eq!(
            f.state
                .invoke(&fence, &save, &[], &mut receipt)
                .await
                .unwrap()
                .status,
            "ok"
        );
        assert!(!dir.join("jarvis-ingress.json").exists());
        let restored = JarvisAppState::initialize(&config(dir)).unwrap();
        let g = restored.inner.lock().await;
        assert!(g.notes.notes.contains_key("from-replay"));
        assert!(g.agent.spaces[&fence.space].pending_due_at_ms.is_none());
    }
}

#[tokio::test]
async fn recovery_marks_only_lost_images_and_never_keeps_raw_segments() {
    for checkpoint in [false, true] {
        let f = Fixture::new().await;
        let dir = &f.state.state_dir;
        let mut packet = stable_dm(608, 9, "");
        packet["message"] =
            json!([{"type":"image","data":{"url":"https://example.invalid/photo-private"}}]);
        packet["raw_message"] = json!("[CQ:image,url=https://example.invalid/photo-private]");
        let mut msg = parse_platform_webhook("onebot", &packet).unwrap();
        let origin = Origin::parse(&packet);
        origin.bind_sender(&mut msg);
        let id = SpaceId(msg.room_id.clone());
        assert_eq!(msg.text, "[图片]");
        let entry = f.state.reserve_input(&msg, origin, "").await.unwrap();
        let guard = f.state.inner.lock().await;
        f.state
            .journal_input(&guard, &msg, &entry, true, None)
            .unwrap();
        let media = InputMedia::Image(
            MediaAttachment {
                kind: "image".into(),
                media_url: None,
                mime_type: "image/jpeg".into(),
                summary: "图".into(),
                width: None,
                height: None,
            },
            "data:image/jpeg;base64,RAW_TEST_ONLY".into(),
        );
        assert_eq!(
            f.state
                .ingest_locked(guard, msg, 0, Some(media), entry)
                .await["queued"],
            true
        );
        assert_eq!(
            submit(&f.state, stable_dm(608, 10, "[图片]")).await["queued"],
            true
        );
        let private = |name: &str| {
            let file = fs::read_to_string(dir.join(name)).unwrap();
            assert!(!file.contains("RAW_TEST_ONLY") && !file.contains("photo-private"));
        };
        private("jarvis-ingress.json");
        if checkpoint {
            let guard = f.state.inner.lock().await;
            f.state.persist_for_api(&guard, now_epoch_ms()).unwrap();
            assert!(guard.pending_media.contains_key(&id.0));
            assert!(!dir.join("jarvis-ingress.json").exists());
            assert_eq!(guard.agent.spaces[&id].recent_lines[0].text, "[图片]");
        }
        let restored = JarvisAppState::initialize(&config(dir)).unwrap();
        let guard = restored.inner.lock().await;
        let lines = &guard.agent.spaces[&id].recent_lines;
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0].text,
            "[服务重启，原图已失效，无法识别画面]\n[图片]"
        );
        assert_eq!(lines[1].text, "[图片]");
        assert!(!guard.pending_media.contains_key(&id.0));
        private("jarvis-snapshot.json");
        private("neural-suite.json");
    }
}

#[tokio::test]
async fn oversized_input_cannot_replace_an_acknowledged_batch() {
    let f = Fixture::new().await;
    let dir = &f.state.state_dir;
    let path = dir.join("jarvis-ingress.json");
    assert_eq!(
        submit(&f.state, stable_dm(609, 13, "已确认的消息")).await["queued"],
        true
    );
    let original = fs::read(&path).unwrap();
    let mut next = stable_dm(609, 14, "超出上限的请求");
    next["message_id"] = json!("x".repeat(2 * 1024 * 1024));
    let err = api_platform_webhook(
        State(f.state.clone()),
        headers(),
        AxumPath("onebot".into()),
        Json(next),
    )
    .await
    .unwrap_err();
    assert_eq!(err.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        !f.state
            .snapshot_write_failed
            .load(std::sync::atomic::Ordering::Relaxed)
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    let restored = JarvisAppState::initialize(&config(dir)).unwrap();
    assert_eq!(
        submit(&restored, stable_dm(609, 13, "重试")).await["duplicate"],
        true
    );
}
