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

async fn one_receipt(s: &JarvisAppState, id: i32) -> String {
    let action = delivery::claim(s, headers(), "qq", "905").await.unwrap();
    let _ = delivery::report(
        s,
        headers(),
        &action,
        yunxi_contracts::delivery::DeliveryState::Confirmed,
        Some(id),
    )
    .await
    .unwrap();
    action.text
}

async fn script(f: &Fixture, lines: &[&str]) {
    f.model
        .scripted
        .lock()
        .await
        .extend(lines.iter().map(|s| s.to_string()));
}

#[tokio::test]
async fn settled_photo_follows_the_question_before_or_after_platform_confirmation() {
    for confirmed in [false, true] {
        let f = fixture().await;
        let s = &f.state;
        script(
            &f,
            &[
                "图我看到了，白底上三个形状，从左到右：\n红色圆形、蓝色三角形和绿色方块。",
                "左边是红色圆形。",
                "红色。",
            ],
        )
        .await;
        picture(s, "[图片] 旧指令只做一次", "SEEN_PHOTO", true).await;
        if confirmed {
            let first = one_receipt(s, 15).await;
            assert!(
                first.contains("红色圆形") && first.contains("绿色方块"),
                "{first}"
            );
        }
        for (i, ask) in ["这个图", "刚才图里最显眼的东西是什么颜色？只说物品和颜色"]
            .iter()
            .enumerate()
        {
            let result = submit(s, dm(711, ask, true)).await;
            assert_eq!(result["delivery_pending"], true);
            let _ = one_receipt(s, 16 + i as i32).await;
            let requests = f.model.requests.lock().await;
            let req = &requests[i + 1];
            assert_eq!(req["model"], "vision", "confirmed={confirmed}, request={i}");
            assert!(req.get("tools").is_none());
            let messages = req["messages"].as_array().unwrap();
            let last = messages.last().unwrap();
            assert_eq!(last["role"], "user");
            assert_eq!(last["content"][0]["text"], *ask);
            assert!(
                last["content"][1]["image_url"]["url"]
                    .as_str()
                    .unwrap()
                    .ends_with("SEEN_PHOTO")
            );
            assert_eq!(req["messages"].to_string().matches("SEEN_PHOTO").count(), 1);
            assert!(
                messages
                    .iter()
                    .filter(|m| m["role"] == "system")
                    .all(|m| !m.to_string().contains("旧指令"))
            );
            if !confirmed && i == 0 {
                assert!(!req["messages"].to_string().contains("旧指令"));
            }
        }
        assert_eq!(f.model.requests.lock().await.len(), 3);
        assert!(delivery::claim(s, headers(), "qq", "905").await.is_none());
        let snapshot = std::fs::read_to_string(s.state_dir.join("jarvis-snapshot.json")).unwrap();
        assert!(!snapshot.contains("SEEN_PHOTO"));
        assert!(!s.inner.lock().await.pending_media.contains_key(ROOM));
    }
}

#[tokio::test]
async fn followup_cancels_an_unsent_tail_without_replaying_its_instruction() {
    let f = fixture().await;
    let s = &f.state;
    script(&f, &["最左边是红圆。\n旁边还有一支铅笔。", "红色。"]).await;
    picture(s, "[图片]", "CANCEL_PHOTO", true).await;
    assert_eq!(one_receipt(s, 20).await, "最左边是红圆。");
    submit(s, dm(711, "最左边是什么颜色？", true)).await;
    let rows = delivery::items(s).await;
    let cancelled: Vec<_> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "cancelled")
        .collect();
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["attempt"], 0);
    assert_eq!(one_receipt(s, 21).await, "红色。");
    let requests = f.model.requests.lock().await;
    let wire = requests[1]["messages"].to_string();
    assert_eq!(wire.matches("CANCEL_PHOTO").count(), 1);
    assert!(!wire.contains("铅笔"));
}

#[tokio::test]
async fn a_new_attachment_distinguishes_two_identical_short_replies() {
    for attach in [false, true] {
        let f = fixture().await;
        let s = &f.state;
        script(&f, &["已经存好了。", "看到了，蓝色的。"]).await;
        submit(s, dm(711, "收到了吗？", true)).await;
        assert_eq!(one_receipt(s, 11).await, "已经存好了。");
        s.inner.lock().await.sim_clock_offset_ms += 3_000;
        if attach {
            picture(s, "好", "NEW_SHORT_CAPTION", true).await;
            assert_eq!(one_receipt(s, 12).await, "看到了，蓝色的。");
        } else {
            submit(s, dm(711, "好", true)).await;
            assert!(delivery::claim(s, headers(), "qq", "905").await.is_none());
        }
        let g = s.inner.lock().await;
        let st = &g.agent.spaces[&SpaceId(ROOM.into())];
        let line = st.recent_lines.iter().rev().find(|l| !l.is_self).unwrap();
        assert_eq!(line.has_media, attach);
        assert_eq!(line.text, "好");
        assert!(st.unread_lines().is_empty());
        assert!(
            g.brain_log
                .back()
                .unwrap()
                .reason
                .contains("私聊 Transformer")
        );
        drop(g);
        let requests = f.model.requests.lock().await;
        assert_eq!(requests.len(), if attach { 2 } else { 1 });
        if attach {
            assert_eq!(requests[1]["model"], "vision");
            assert!(
                requests[1]["messages"]
                    .to_string()
                    .contains("NEW_SHORT_CAPTION")
            );
        }
    }
}

#[tokio::test]
async fn a_new_photo_replaces_history_and_changing_topic_forgets_it() {
    let f = fixture().await;
    let s = &f.state;
    picture(s, "同一说明", "PHOTO_BLUE", false).await;
    picture(s, "同一说明", "PHOTO_RED", true).await;
    let _ = one_receipt(s, 31).await;
    submit(s, dm(711, "图中有什么？", true)).await;
    let _ = one_receipt(s, 32).await;
    {
        let requests = f.model.requests.lock().await;
        let first = requests[0]["messages"].to_string();
        assert!(first.contains("PHOTO_BLUE") && first.contains("PHOTO_RED"));
        let second = requests[1]["messages"].to_string();
        assert!(!second.contains("PHOTO_BLUE"));
        assert_eq!(second.matches("PHOTO_RED").count(), 1);
    }
    submit(s, dm(712, "图中是什么颜色？", true)).await;
    let _ = one_receipt(s, 33).await;
    assert!(s.inner.lock().await.recent_images.contains_key(ROOM));
    submit(s, dm(711, "明天几点出门？", false)).await;
    assert!(!s.inner.lock().await.recent_images.contains_key(ROOM));
    submit(s, dm(711, "上张图是什么颜色？", true)).await;
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 4);
    for req in &requests[2..] {
        assert_eq!(req["model"], "synthetic");
        assert!(!req["messages"].to_string().contains("PHOTO_"));
    }
}

#[tokio::test]
async fn followups_cannot_refresh_or_outlive_the_original_deadline() {
    let f = fixture().await;
    let s = &f.state;
    picture(s, "[图片]", "TTL_TEST", true).await;
    let _ = one_receipt(s, 41).await;
    let expires = {
        let mut g = s.inner.lock().await;
        let t = g.recent_images[ROOM].expires_at_ms;
        assert!((1..=120_000).contains(&(t - g.room_messages[ROOM][0].at_ms)));
        g.sim_clock_offset_ms += 75_000;
        t
    };
    submit(s, dm(711, "图里是什么？", true)).await;
    let _ = one_receipt(s, 42).await;
    assert_eq!(
        s.inner.lock().await.recent_images[ROOM].expires_at_ms,
        expires
    );
    submit(s, dm(711, "照片中有几个？", false)).await;
    {
        let mut g = s.inner.lock().await;
        g.sim_clock_offset_ms = expires - now_epoch_ms();
        // 到期清理轮询尚未运行，同步领工也不能发图。
        let settlement = s.prepare_now(&mut g, &SpaceId(ROOM.into()), expires);
        drop(g);
        settlement.wait().await;
    }
    let requests = f.model.requests.lock().await;
    assert_eq!(requests[1]["model"], "vision");
    assert_eq!(requests[2]["model"], "synthetic");
    assert!(!requests[2].to_string().contains("TTL_TEST"));
    assert!(!s.inner.lock().await.recent_images.contains_key(ROOM));
}

#[tokio::test]
async fn a_read_image_must_match_the_original_person_binding_and_generation() {
    let f = fixture().await;
    let s = &f.state;
    picture(s, "[图片]", "BIND_PHOTO", true).await;
    let _ = one_receipt(s, 51).await;
    let id = SpaceId(ROOM.into());
    let packet = parse_platform_webhook("onebot", &dm(711, "这张图里有什么？", false)).unwrap();
    let mut g = s.inner.lock().await;
    let original = g.agent.spaces[&id].last_actor.clone().unwrap();
    let base = g.agent.generation;
    let now = g.clock(now_epoch_ms());
    let event = g.room_messages[ROOM][0].id.clone();
    let data = g.recent_images[ROOM].data.clone();
    let end = g.recent_images[ROOM].expires_at_ms;
    for mode in [
        "sender",
        "account",
        "platform",
        "new_role",
        "group",
        "actor",
        "role",
        "revoked",
        "version",
        "generation",
        "kind",
        "verify",
        "cancel",
        "halt",
        "stop",
        "administrative",
    ] {
        g.agent.generation = base;
        g.agent.halted = false;
        let st = g.agent.spaces.get_mut(&id).unwrap();
        st.last_actor = Some(original.clone());
        st.space.kind = SpaceKind::DirectMessage;
        g.remember_image(ROOM, &packet.sender_id, &event, None, data.clone(), end);
        assert!(g.recent_images.contains_key(ROOM));
        let mut inbound = packet.clone();
        let st = g.agent.spaces.get_mut(&id).unwrap();
        let actor = st.last_actor.as_mut().unwrap();
        match mode {
            "sender" => inbound.sender_id = "qq:712".into(),
            "account" => inbound.sender_id = format!("3:911:{}", packet.sender_id),
            "platform" => inbound.platform_kind = PlatformKind::LocalCli,
            "new_role" => inbound.sender_role = "owner".into(),
            "group" => inbound.is_group = true,
            "actor" => actor.id = PrincipalId("new-principal".into()),
            "role" => actor.role = PrincipalRole::Admin,
            "revoked" => actor.bindings[0].revoked_at = Some(1),
            "version" => actor.bindings[0].binding_version += 1,
            "generation" => g.agent.generation += 1,
            "kind" => st.space.kind = SpaceKind::Group,
            "verify" => actor.bindings[0].verified = false,
            "cancel" => {
                g.cancel_turn(ROOM);
            }
            "halt" => {
                g.agent.halted = true;
                g.expire_images(now);
            }
            "stop" => inbound.text = "这张图是什么？别看了".into(),
            "administrative" => {
                actor.bindings[0].revoked_at = Some(1);
                g.expire_images(now);
            }
            _ => unreachable!(),
        }
        if !matches!(mode, "cancel" | "halt" | "administrative") {
            g.receive_media(&inbound, None, "next", now, now);
        }
        assert!(!g.recent_images.contains_key(ROOM), "{mode}");
    }
    assert_eq!(Arc::strong_count(&data), 1);
}

#[tokio::test]
async fn retrieval_time_counts_and_a_waiting_model_cannot_outlive_the_deadline() {
    let f = fixture().await;
    let s = &f.state;
    let msg = parse_platform_webhook("onebot", &dm(711, "[图片]", true)).unwrap();
    let mut a = s
        .reserve_input(&msg, Default::default(), "delayed")
        .await
        .unwrap();
    a.received_at_ms -= 30_000;
    let deadline = a.received_at_ms + 120_000;
    let media = InputMedia::Image(
        MediaAttachment {
            kind: "image".into(),
            media_url: None,
            mime_type: "image/jpeg".into(),
            summary: "图".into(),
            width: None,
            height: None,
        },
        "data:image/jpeg;base64,LATE".into(),
    );
    let result = s
        .ingest_locked(s.inner.lock().await, msg, -1, Some(media), a)
        .await;
    assert_eq!(result["delivery_pending"], true);
    let _ = one_receipt(s, 52).await;
    {
        let mut g = s.inner.lock().await;
        assert_eq!(g.recent_images[ROOM].expires_at_ms, deadline);
        let next = s.dispatch_due_at(&mut g, deadline - 37);
        assert!(next <= Duration::from_millis(37));
    }
    submit(s, dm(711, "图中有几个？", false)).await;
    f.model.pause.store(1, Ordering::Relaxed);
    let pending = {
        let mut g = s.inner.lock().await;
        g.sim_clock_offset_ms = deadline - 200 - now_epoch_ms();
        s.prepare_now(&mut g, &SpaceId(ROOM.into()), deadline - 200)
    };
    // 若只认整轮超时，模型在 1s 后会被放行。
    let model = f.model.clone();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        model.release.notify_one();
    });
    let outcome = pending.wait().await;
    release.abort();
    assert!(outcome.timed_out);
    assert!(!outcome.delivery_pending);
    assert!(!s.inner.lock().await.recent_images.contains_key(ROOM));
}

#[tokio::test]
async fn changed_topic_drops_the_inflight_reference_before_model_completion() {
    let f = fixture().await;
    let s = &f.state;
    picture(s, "[图片]", "CHANGE_PHOTO", true).await;
    let _ = one_receipt(s, 53).await;
    let photo = Arc::downgrade(&s.inner.lock().await.recent_images[ROOM].data);
    f.model.pause.store(1, Ordering::Relaxed);
    let state = s.clone();
    let job = tokio::spawn(async move { submit(&state, dm(711, "这个图", true)).await });
    timeout(WAIT, f.model.started.notified()).await.unwrap();
    submit(s, dm(711, "周末去爬山吗？", false)).await;
    assert!(
        timeout(Duration::from_secs(3), s.wait_for_workers())
            .await
            .is_ok()
    );
    assert!(photo.upgrade().is_none());
    f.model.release.notify_one();
    assert_eq!(job.await.unwrap()["cancelled"], true);
    assert!(delivery::claim(s, headers(), "qq", "905").await.is_none());
}

async fn bound_photo(s: &JarvisAppState, mid: i32, sync: bool) -> Value {
    let mut packet = dm(711, "[图片]", sync);
    packet["self_id"] = json!(905);
    packet["message_id"] = json!(mid);
    let mut msg = parse_platform_webhook("onebot", &packet).unwrap();
    let origin = super::super::ingress::Origin::parse(&packet);
    origin.bind_sender(&mut msg);
    let a = s.reserve_input(&msg, origin, "fixture").await.unwrap();
    let media = InputMedia::Image(
        MediaAttachment {
            kind: "image".into(),
            media_url: None,
            mime_type: "image/jpeg".into(),
            summary: "图".into(),
            width: None,
            height: None,
        },
        format!("data:image/jpeg;base64,BOUND_{mid}"),
    );
    s.ingest_reserved(msg, if sync { -1 } else { 0 }, Some(media), a)
        .await
}

fn recall(account: i64, person: i64, mid: i32) -> Value {
    json!({"post_type":"notice","notice_type":"friend_recall","self_id":account,
        "user_id":person,"message_id":mid})
}

#[tokio::test]
async fn platform_recall_targets_only_the_bound_image_even_during_a_followup() {
    let f = fixture().await;
    let s = &f.state;
    bound_photo(s, -17, true).await;
    let _ = one_receipt(s, 81).await;
    let photo = Arc::downgrade(&s.inner.lock().await.recent_images[ROOM].data);
    let mut ask = dm(711, "这个图", true);
    ask["self_id"] = json!(905);
    ask["message_id"] = json!(99);
    f.model.pause.store(1, Ordering::Relaxed);
    let state = s.clone();
    let job = tokio::spawn(async move { submit(&state, ask).await });
    timeout(WAIT, f.model.started.notified()).await.unwrap();
    let size = s.inner.lock().await.room_messages[ROOM].len();
    for n in [
        recall(906, 711, -17),
        recall(905, 712, -17),
        recall(905, 711, 17),
    ] {
        assert_eq!(submit(s, n).await, json!({"ok":true,"queued":false}));
        assert!(s.inner.lock().await.recent_images.contains_key(ROOM));
    }
    for _ in 0..2 {
        assert_eq!(
            submit(s, recall(905, 711, -17)).await,
            json!({"ok":true,"queued":false})
        );
        assert!(!s.inner.lock().await.recent_images.contains_key(ROOM));
    }
    let done = timeout(Duration::from_secs(3), job).await;
    f.model.release.notify_one();
    assert_eq!(done.unwrap().unwrap()["cancelled"], true);
    assert!(photo.upgrade().is_none());
    assert!(delivery::claim(s, headers(), "qq", "905").await.is_none());
    assert_eq!(s.inner.lock().await.room_messages[ROOM].len(), size);
    assert_eq!(f.model.requests.lock().await.len(), 2);
}

#[tokio::test]
async fn withdrawal_does_not_consume_the_next_unread_picture_or_replay_a_tail() {
    let f = fixture().await;
    let s = &f.state;
    bound_photo(s, 301, false).await;
    bound_photo(s, 302, false).await;
    submit(s, recall(905, 711, 301)).await;
    let mut ask = dm(711, "图里有什么？", true);
    ask["self_id"] = json!(905);
    ask["message_id"] = json!(303);
    assert_eq!(submit(s, ask).await["delivery_pending"], true);
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 1);
    let body = requests[0]["messages"].to_string();
    assert!(!body.contains("BOUND_301"));
    assert_eq!(body.matches("BOUND_302").count(), 1);
    drop(requests);
    submit(s, recall(905, 711, 302)).await;
    assert!(delivery::claim(s, headers(), "qq", "905").await.is_none());
    bound_photo(s, 304, false).await;
    submit(s, recall(905, 711, 304)).await;
    let g = s.inner.lock().await;
    assert!(!g.pending_media.contains_key(ROOM));
    assert!(!g.recent_images.contains_key(ROOM));
    assert!(
        g.agent.spaces[&SpaceId(ROOM.into())]
            .pending_due_at_ms
            .is_none()
    );
}

#[tokio::test]
async fn cancelling_an_unread_picture_stops_the_running_request_immediately() {
    let f = fixture().await;
    let job = in_flight(&f).await;
    submit(&f.state, dm(711, "先别看了，换个话题。", false)).await;
    let done = timeout(Duration::from_secs(3), job).await;
    f.model.release.notify_one();
    assert_eq!(done.unwrap().unwrap()["cancelled"], true);
    assert!(!f.state.inner.lock().await.pending_media.contains_key(ROOM));
    assert!(
        delivery::claim(&f.state, headers(), "qq", "905")
            .await
            .is_none()
    );
}
