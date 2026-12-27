// SPDX-License-Identifier: GPL-3.0-only
//! 网页文字、视觉说明与语音转写共用稳定消息 ID 的断电保护。
use super::*;
use std::fs;

const AUDIO: &str = "dW5pcXVlLWF1ZGlvLWZpeHR1cmU=";

async fn web_input(state: &JarvisAppState, voice: bool) -> Result<Value, StatusCode> {
    if voice {
        let payload = json!({"room_id":"room:voice","message_id":"queued-audio","audio_base64":AUDIO,"transcript":"录音里说了什么？"});
        api_multimodal_audio(
            State(state.clone()),
            headers(),
            Json(serde_json::from_value(payload).unwrap()),
        )
        .await
        .map(|v| v.0)
    } else {
        let payload = json!({"message_id":"queued-web","is_group":false,"sender_name":"小明","text":"下一句会保留吗？"});
        api_room_message(
            State(state.clone()),
            headers(),
            AxumPath("room:web".into()),
            Json(serde_json::from_value(payload).unwrap()),
        )
        .await
        .map(|v| v.0)
    }
}

#[tokio::test]
async fn queued_web_and_voice_survive_restart_without_replaying_duplicates() {
    let f = Fixture::new().await;
    let s = &f.state;
    let mut holds = Vec::new();
    for uid in 580..584 {
        holds.push(scheduling::held(&f, uid).await);
    }
    for voice in [false, true] {
        let out = tokio::time::timeout(Duration::from_secs(6), web_input(s, voice))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out["queued"], true);
        assert_eq!(out["scheduled"], true);
    }
    assert_eq!(f.model.requests.lock().await.len(), 4);
    let path = s.state_dir.join("jarvis-ingress.json");
    let journal = std::fs::read_to_string(&path).unwrap();
    assert!(!journal.contains(AUDIO) && !journal.contains("audio_base64"));
    assert!(journal.contains("录音里说了什么？"));
    // 不给原进程任何停机保存机会，只用已经落盘的材料启动另一个实例。
    let recovered = JarvisAppState::initialize(&config(&s.state_dir)).unwrap();
    assert!(!path.exists());
    {
        let g = recovered.inner.lock().await;
        for (room, text) in [
            ("room:web", "下一句会保留吗？"),
            ("room:voice", "录音里说了什么？"),
        ] {
            let space = g
                .agent
                .spaces
                .get(&SpaceId(room.into()))
                .unwrap_or_else(|| panic!("已确认排队的 {room} 没有恢复"));
            assert!(space.pending_due_at_ms.is_some());
            assert_eq!(space.pending_message().0, text);
            assert_eq!(space.unread_lines().len(), 1);
        }
    }
    for voice in [false, true] {
        assert_eq!(
            web_input(&recovered, voice).await.unwrap()["duplicate"],
            true
        );
    }
    drop(recovered);
    for (uid, task) in (580..584).zip(holds) {
        cancel(s, &format!("qq:private:{uid}")).await;
        assert_eq!(task.await.unwrap()["cancelled"], true);
    }
}

async fn picture(s: &JarvisAppState, raw: &str) -> Result<Value, StatusCode> {
    let data = json!({"message_id":"photo-91","room_id":"room:web-photo","image_base64":raw,"caption":"看这张图片","settle":false});
    api_multimodal_image(
        State(s.clone()),
        headers(),
        Json(serde_json::from_value(data).unwrap()),
    )
    .await
    .map(|v| v.0)
}

fn png() -> String {
    use base64::Engine;
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(5, 6)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
}

#[tokio::test]
async fn journal_error_keeps_web_ids_retryable_and_cleans_up_unaccepted_media() {
    let f = Fixture::new().await;
    let s = &f.state;
    let tmp = s.state_dir.join("jarvis-ingress.json.tmp");
    fs::create_dir(&tmp).unwrap();
    let mut rx = s.sse_tx.subscribe();
    let raw = png();
    for input in [
        web_input(s, false).await,
        web_input(s, true).await,
        picture(s, &raw).await,
    ] {
        assert_eq!(input.unwrap_err(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    assert!(s.snapshot_write_failed.load(Ordering::Relaxed));
    assert!(rx.try_recv().is_err());
    assert!(f.model.requests.lock().await.is_empty());
    assert_eq!(fs::read_dir(s.state_dir.join("media")).unwrap().count(), 0);
    {
        let g = s.inner.lock().await;
        for room in ["room:web", "room:voice", "room:web-photo"] {
            assert!(!g.rooms.contains_key(room));
            assert!(!g.inbox.targets.contains_key(room));
            assert!(!g.room_multimodal_affect.contains_key(room));
            assert!(
                !g.neural_suite
                    .hopfield
                    .traces
                    .iter()
                    .any(|m| m.belongs_to_room(room))
            );
        }
    }
    fs::remove_dir(tmp).unwrap();
    assert_eq!(picture(s, &raw).await.unwrap()["queued"], true);
    for voice in [false, true] {
        let out = web_input(s, voice).await.unwrap();
        assert_eq!(out["ok"], true);
        assert_ne!(out["duplicate"], true);
    }
}

#[tokio::test]
async fn recovered_web_picture_keeps_only_caption_and_erasure_reference() {
    let f = Fixture::new().await;
    let s = &f.state;
    let raw = png();
    let out = picture(s, &raw).await.unwrap();
    assert_eq!(out["queued"], true);
    let room = "room:web-photo";
    let name = out["vision"]["media_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap();
    let media = s.state_dir.join("media").join(name);
    assert!(media.is_file());
    let journal = fs::read_to_string(s.state_dir.join("jarvis-ingress.json")).unwrap();
    assert!(journal.contains("看这张图片") && journal.contains("附图视觉信息"));
    assert!(
        !journal.contains(&raw) && !journal.contains("base64") && !journal.contains("data:image")
    );
    let recovered = JarvisAppState::initialize(&config(&s.state_dir)).unwrap();
    assert_eq!(picture(&recovered, &raw).await.unwrap()["duplicate"], true);
    let mut g = recovered.inner.lock().await;
    let (msg, n) = g.agent.spaces[&SpaceId(room.into())].pending_message();
    assert_eq!(n, 1);
    assert!(msg.starts_with(turns::EXPIRED_IMAGE) && msg.contains("看这张图片"));
    assert!(!g.pending_media.contains_key(room));
    assert_eq!(recovered.purge(&mut g, room).unwrap()["purged_media"], 1);
    assert!(!media.exists());
}
