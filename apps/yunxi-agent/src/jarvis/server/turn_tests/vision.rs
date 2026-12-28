// SPDX-License-Identifier: GPL-3.0-only
//! 用回环端点控制视觉请求与插话的顺序，同时检查模型实际收到的图文和平台回执。
use super::*;
use crate::jarvis::multimodal::VisionEndpointConfig;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(8);
const ROOM: &str = "qq:private:711";

pub(super) async fn fixture() -> Fixture {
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
    f
}

pub(super) async fn picture(s: &JarvisAppState, caption: &str, tag: &str, sync: bool) -> Value {
    let inbound = parse_platform_webhook("onebot", &dm(711, caption, sync)).unwrap();
    let attachment = MediaAttachment {
        kind: "image".into(),
        media_url: None,
        mime_type: "image/jpeg".into(),
        summary: "图".into(),
        width: None,
        height: None,
    };
    s.ingest_with_media(
        inbound,
        if sync { -1 } else { 0 },
        Some(InputMedia::Image(
            attachment,
            format!("data:image/jpeg;base64,{tag}"),
        )),
    )
    .await
}

async fn in_flight(f: &Fixture) -> tokio::task::JoinHandle<Value> {
    f.model.pause.store(1, Ordering::Relaxed);
    let s = f.state.clone();
    let job = tokio::spawn(async move { picture(&s, "[图片]", "PHOTO_START", true).await });
    timeout(WAIT, f.model.started.notified()).await.unwrap();
    job
}

#[tokio::test]
async fn follow_up_during_vision_keeps_the_unread_image_and_only_one_reply() {
    let f = fixture().await;
    let s = &f.state;
    let job = in_flight(&f).await;
    let follow_up = submit(s, dm(711, "这是什么节目", true)).await;
    assert_eq!(follow_up["queued"], true);
    {
        let g = s.inner.lock().await;
        let snapshot = g.snapshot_with_expired_media(g.clock(now_epoch_ms()));
        let lines = &snapshot.spaces[&SpaceId(ROOM.into())].recent_lines;
        assert!(lines[0].text.starts_with(turns::EXPIRED_IMAGE));
        assert_eq!(lines[1].text, "这是什么节目");
        assert!(
            !serde_json::to_string(&snapshot)
                .unwrap()
                .contains("PHOTO_START")
        );
    }
    f.model.release.notify_one();
    let stale = timeout(WAIT, job).await.unwrap().unwrap();
    assert_eq!(stale["cancelled"], true);
    assert!(delivery::claim(s, headers(), "qq", "905").await.is_none());
    s.dispatch_due().await;
    timeout(WAIT, s.wait_for_workers()).await.unwrap();
    {
        let requests = f.model.requests.lock().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["model"], "vision");
        assert!(!requests[0]["messages"].to_string().contains("这是什么节目"));
        assert_eq!(requests[1]["model"], "vision");
        let wire = requests[1]["messages"].to_string();
        assert_eq!(wire.matches("PHOTO_START").count(), 1);
        assert_eq!(wire.matches("这是什么节目").count(), 1);
        assert!(requests[1].get("tools").is_none());
    }
    delivery::acknowledge(s, headers(), "qq").await;
    {
        let g = s.inner.lock().await;
        assert_eq!(
            g.room_messages[ROOM]
                .iter()
                .filter(|r| r.role == "yunxi")
                .count(),
            1
        );
        assert!(!g.pending_media.contains_key(ROOM));
    }
    send(s, dm(711, "好啦，我们换个话题吧。", true)).await;
    let requests = f.model.requests.lock().await;
    assert_eq!(requests[2]["model"], "synthetic");
    assert!(!requests[2].to_string().contains("PHOTO_START"));
}

#[tokio::test]
async fn image_timeout_releases_only_the_claimed_batch() {
    let mut f = fixture().await;
    f.state.turn_timeout = Duration::from_secs(2);
    let s = &f.state;
    let job = in_flight(&f).await;
    assert_eq!(
        picture(s, "新的这张呢？", "PHOTO_NEXT", true).await["queued"],
        true
    );
    let stale = timeout(WAIT, job).await.unwrap().unwrap();
    assert_eq!(stale["timed_out"], true);
    {
        let g = s.inner.lock().await;
        let snap = g.snapshot_with_expired_media(g.clock(now_epoch_ms()));
        let lines = &snap.spaces[&SpaceId(ROOM.into())].recent_lines;
        assert_eq!(lines[0].text, "[图片]");
        assert!(lines[1].text.starts_with(turns::EXPIRED_IMAGE));
    }
    f.model.release.notify_one();
    s.dispatch_due().await;
    timeout(WAIT, s.wait_for_workers()).await.unwrap();
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["model"], "vision");
    let wire = requests[1]["messages"].to_string();
    assert!(!wire.contains("PHOTO_START"));
    assert_eq!(wire.matches("PHOTO_NEXT").count(), 1);
    assert!(!s.inner.lock().await.pending_media.contains_key(ROOM));
}

#[tokio::test]
async fn long_burst_preserves_both_images_at_their_own_captions() {
    let f = fixture().await;
    let s = &f.state;
    for (caption, tag) in [
        ("淘汰", "OLD_PHOTO"),
        ("正面", "FRONT_PHOTO"),
        ("背面", "BACK_PHOTO"),
    ] {
        picture(s, caption, tag, false).await;
    }
    for i in 0..9 {
        submit(s, dm(711, &format!("第{i}个补充"), false)).await;
    }
    send(s, dm(711, "能看出有什么不同吗？", true)).await;
    let requests = f.model.requests.lock().await;
    let wire = requests[0]["messages"].as_array().unwrap();
    assert!(!requests[0].to_string().contains("OLD_PHOTO"));
    let actual: Vec<_> = wire
        .iter()
        .filter_map(|m| m["content"].as_array())
        .map(|p| {
            (
                p[0]["text"].as_str().unwrap(),
                p[1]["image_url"]["url"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("正面", "data:image/jpeg;base64,FRONT_PHOTO"),
            ("背面", "data:image/jpeg;base64,BACK_PHOTO")
        ]
    );
    assert!(wire.last().unwrap().to_string().contains("有什么不同"));
}

#[tokio::test]
async fn expired_or_revoked_images_never_enter_a_new_request() {
    for mode in [
        "expired",
        "revoked",
        "rebound",
        "role",
        "role_changed",
        "cancel",
    ] {
        let f = fixture().await;
        let s = &f.state;
        picture(s, "看下这张照片", "FIRST_PRIVATE", false).await;
        assert!(s.inner.lock().await.pending_media.contains_key(ROOM));
        let mut packet = dm(711, "帮我再看一眼好吗？", false);
        {
            let mut g = s.inner.lock().await;
            match mode {
                "expired" => g.sim_clock_offset_ms += 121_000,
                "revoked" | "rebound" | "role_changed" => {
                    let actor = g
                        .agent
                        .spaces
                        .get_mut(&SpaceId(ROOM.into()))
                        .unwrap()
                        .last_actor
                        .as_mut()
                        .unwrap();
                    match mode {
                        "revoked" => actor.bindings[0].revoked_at = Some(1),
                        "rebound" => actor.bindings[0].binding_version += 1,
                        _ => actor.role = PrincipalRole::Admin,
                    }
                }
                "role" => packet["is_owner"] = json!(true),
                "cancel" => {
                    g.cancel_turn(ROOM);
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(submit(s, packet).await["queued"], true);
        assert!(f.model.requests.lock().await.is_empty());
        {
            let mut g = s.inner.lock().await;
            // 入口必须立即释放已失权的图片，不能依赖稍后的领工校验兜底。
            if mode != "expired" {
                assert!(!g.pending_media.contains_key(ROOM), "{mode}");
            }
            g.sim_clock_offset_ms += 5_000;
        }
        s.dispatch_due().await;
        s.wait_for_workers().await;
        let requests = f.model.requests.lock().await;
        assert_eq!(requests[0]["model"], "synthetic", "{mode}");
        assert!(!requests[0].to_string().contains("FIRST_PRIVATE"), "{mode}");
        assert!(!s.inner.lock().await.pending_media.contains_key(ROOM));
    }
}

#[tokio::test]
async fn binding_revoked_mid_request_blocks_publish_and_releases_the_image() {
    let f = fixture().await;
    let s = &f.state;
    let job = in_flight(&f).await;
    {
        let mut g = s.inner.lock().await;
        assert!(g.pending_media.contains_key(ROOM));
        let space = g.agent.spaces.get_mut(&SpaceId(ROOM.into())).unwrap();
        space.last_actor.as_mut().unwrap().bindings[0].revoked_at = Some(1);
    }
    s.dispatch_due().await;
    assert!(!s.inner.lock().await.pending_media.contains_key(ROOM));
    f.model.release.notify_one();
    let result = timeout(WAIT, job).await.unwrap().unwrap();
    assert_eq!(result["cancelled"], true);
    assert!(delivery::claim(s, headers(), "qq", "905").await.is_none());
}
