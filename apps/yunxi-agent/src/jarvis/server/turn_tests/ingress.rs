// SPDX-License-Identifier: GPL-3.0-only
use super::*;
use crate::jarvis::server::ingress::Origin;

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
