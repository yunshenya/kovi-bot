// SPDX-License-Identifier: GPL-3.0-only
use super::*;

#[tokio::test]
async fn correction_requires_a_unique_accepted_reply_once() {
    let room = "qq:private:601";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let out = send(&f.state, dm(601, "bluebird 是哪种颜色？", true)).await;
    let id = out["reply_id"].as_str().unwrap();
    let other = send(&f.state, dm(602, "第二个问题？", true)).await;
    let wrong = other["reply_id"].as_str().unwrap();
    assert_ne!(wrong, id);
    for (target, matched, count) in [
        (None, false, 1),
        (Some(wrong), false, 1),
        (Some(id), true, 2),
        (Some(id), false, 2),
    ] {
        let out = api_owner_correction(
            State(f.state.clone()),
            headers(),
            Json(CorrectionRequest {
                room_id: Some(room.into()),
                reply_id: target.map(str::to_owned),
                reason: Some("只纠正第一句".into()),
            }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(out["matched"], matched);
        let g = f.state.inner.lock().await;
        assert_eq!(g.neural_suite.pref_buffer.records.len(), count);
    }
}

#[tokio::test]
async fn room_erasure_covers_snapshots_samples_history_media_and_peers() {
    let room = "qq:private:930";
    let other = "qq:private:931";
    let f = Fixture::with_training(Some(all_permissions(room))).await;
    let secret = "bluebird-room930-marker";
    let pic = f.state.media_store.save_jpeg("chat", 5, b"aa").unwrap();
    let other_pic = f.state.media_store.save_jpeg("chat", 5, b"bb").unwrap();
    assert_ne!(pic, other_pic);
    let _ = send(&f.state, dm(930, secret, true)).await;
    let _ = send(&f.state, dm(931, "独立保留", false)).await;
    {
        let mut g = f.state.inner.lock().await;
        assert!(!g.neural_suite.pref_buffer.kto_samples.is_empty());
        let mut event = g.room_messages[room][0].clone();
        event.attachments.push(MediaAttachment {
            kind: "image".into(),
            media_url: Some(format!("/api/jarvis/media/{pic}")),
            mime_type: "image/jpeg".into(),
            summary: secret.into(),
            width: None,
            height: None,
        });
        g.record_room_message(event);
        g.neural_suite.hopfield.store_memory(
            format!("room:{room}:sibling:tag"),
            "不应被误删",
            &[0.; 16],
            1.,
            now_epoch_ms(),
        );
        f.state.persist_for_api(&g, now_epoch_ms()).unwrap();
    }
    let out = api_purge_room_memory(State(f.state.clone()), headers(), AxumPath(room.into()))
        .await
        .unwrap()
        .0;
    assert_eq!(out["purged_media"], 1);
    assert!(f.state.media_store.read_safe(&pic).is_err());
    assert_eq!(f.state.media_store.read_safe(&other_pic).unwrap(), b"bb");
    let g = f.state.inner.lock().await;
    assert!(g.history.iter().all(|m| m.room_id != room));
    assert!(!g.room_messages.contains_key(room));
    assert!(g.room_messages.contains_key(other));
    assert!(g.brain_log.iter().all(|m| m.room_id != room));
    assert!(
        g.neural_suite
            .hopfield
            .traces
            .iter()
            .any(|t| t.key_tag.ends_with("sibling:tag"))
    );
    for name in ["jarvis-snapshot.json", "neural-suite.json"] {
        let raw = std::fs::read_to_string(f.state.state_dir.join(name)).unwrap();
        assert!(!raw.contains(secret), "残留正文 {name}");
    }
    let s = JarvisAppState::initialize(&config(&f.state.state_dir)).unwrap();
    let recovered = s.inner.lock().await;
    assert!(!recovered.agent.spaces.contains_key(&SpaceId(room.into())));
    assert!(recovered.agent.spaces.contains_key(&SpaceId(other.into())));
    assert!(recovered.neural_suite.pref_buffer.kto_samples.is_empty());
    assert!(recovered.agent.distillation.samples.is_empty());
    assert!(recovered.neural_suite.turn_eou.speaker_profiles.is_empty());
    assert!(recovered.neural_suite.turn_eou.replay_buffer.is_empty());
}

#[tokio::test]
async fn interrupted_room_erasure_finishes_before_serving() {
    let f = Fixture::new().await;
    let room = "qq:private:940";
    let _ = send(&f.state, dm(940, "crash-recovery", false)).await;
    let dir = &f.state.state_dir;
    f.state
        .persist_for_api(&*f.state.inner.lock().await, now_epoch_ms())
        .unwrap();
    let blocked = dir.join("jarvis-snapshot.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let failed = api_purge_room_memory(State(f.state.clone()), headers(), AxumPath(room.into()))
        .await
        .unwrap_err();
    assert_eq!(failed, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(dir.join("jarvis-erasure.pending").exists());
    std::fs::remove_dir(&blocked).unwrap();
    let reloaded = JarvisAppState::initialize(&config(dir)).unwrap();
    assert!(
        !reloaded
            .inner
            .lock()
            .await
            .agent
            .spaces
            .contains_key(&SpaceId(room.into()))
    );
    assert!(!dir.join("jarvis-erasure.pending").exists());
    assert!(
        !std::fs::read_to_string(dir.join("jarvis-snapshot.json"))
            .unwrap()
            .contains("crash-recovery")
    );
}
