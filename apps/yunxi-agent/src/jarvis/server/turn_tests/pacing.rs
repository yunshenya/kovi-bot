// SPDX-License-Identifier: GPL-3.0-only
//! 固定网络为“还没说完、等待 3200 ms”，对拍真实入口、时间线、排期和派工。
use super::*;

async fn slow() -> Fixture {
    let f = Fixture::new().await;
    {
        let mut g = f.state.inner.lock().await;
        let net = &mut g.neural_suite.turn_eou;
        net.w2.fill(0.);
        net.b2.copy_from_slice(&[-12., 12.]);
        // 只测本次话轮，避免把独立的未来事件信号当成话轮未完。
        let prospective = &mut g.neural_suite.prospective;
        prospective.w2.fill(0.);
        prospective.b2[0] = -12.;
    }
    f
}

fn wait(g: &JarvisInner, id: &str) -> Option<i64> {
    let st = &g.agent.spaces[&SpaceId(id.into())];
    st.pending_due_at_ms
        .map(|due| due - st.recent_lines.back().unwrap().occurred_at_ms)
}

#[tokio::test]
async fn complete_dm_caps_the_real_deadline_but_keeps_the_raw_prediction() {
    let f = slow().await;
    let s = &f.state;
    let mut msg = dm(781, "昨天编的故事里，那只猫在等谁？一句话就好。", false);
    msg["is_owner"] = json!(true);
    let response = submit(s, msg).await;
    assert_eq!(response["queued"], true);
    let status = api_neural_status(State(s.clone()), headers())
        .await
        .unwrap()
        .0;
    assert_eq!(status["last_turn_eou"]["predicted_wait_ms"], 3200);
    assert_eq!(status["last_turn_eou"]["likely_continuing"], true);
    assert_eq!(status["last_turn_pacing"]["complete_direct_message"], true);
    assert_eq!(status["last_turn_pacing"]["scheduled_wait_ms"], 700);
    let room = "qq:private:781";
    {
        let mut g = s.inner.lock().await;
        assert_eq!(wait(&g, room), Some(700));
        assert!(
            !g.neural_suite.initiative.rooms[room]
                .timeline
                .last()
                .unwrap()
                .unfinished
        );
        assert!(g.neural_suite.turn_eou.speaker_profiles.is_empty());
        let due = g.agent.spaces[&SpaceId(room.into())]
            .pending_due_at_ms
            .unwrap();
        assert_eq!(
            s.dispatch_due_at(&mut g, due - 127),
            Duration::from_millis(127)
        );
        assert_eq!(g.room_turn_state(room), "queued");
        s.dispatch_due_at(&mut g, due);
        assert_eq!(g.room_turn_state(room), "running");
    }
    s.wait_for_workers().await;
    assert_eq!(f.model.requests.lock().await.len(), 1);
    delivery::acknowledge(s, headers(), "qq").await;
}

#[tokio::test]
async fn a_follow_up_replaces_the_short_deadline_and_stop_never_reopens_it() {
    let f = slow().await;
    let s = &f.state;
    let room = "qq:private:782";
    let mut first = dm(782, "请帮我查一下明天的天气。", false);
    first["mentioned_self"] = json!(false);
    submit(s, first).await;
    let due = {
        let g = s.inner.lock().await;
        assert_eq!(wait(&g, room), Some(700));
        g.agent.spaces[&SpaceId(room.into())]
            .pending_due_at_ms
            .unwrap()
    };
    submit(s, dm(782, "再看看后天呢？", false)).await;
    {
        let mut g = s.inner.lock().await;
        assert_eq!(wait(&g, room), Some(3200));
        assert!(
            g.neural_suite.initiative.rooms[room]
                .timeline
                .last()
                .unwrap()
                .unfinished
        );
        s.dispatch_due_at(&mut g, due);
        assert_eq!(g.room_turn_state(room), "queued");
    }
    submit(s, dm(782, "不用回复。", false)).await;
    {
        let mut g = s.inner.lock().await;
        assert_eq!(wait(&g, room), None);
        s.dispatch_due_at(&mut g, due + 60_000);
    }
    assert!(f.model.requests.lock().await.is_empty());
}

#[tokio::test]
async fn fragments_group_questions_and_synchronous_settlement_keep_their_contract() {
    let f = slow().await;
    let s = &f.state;
    submit(s, dm(783, "我想说的是，", false)).await;
    let group = json!({"message_type":"group","user_id": 9,"group_id":784,"plain":"你能解释一下吗？","mentioned_self":true,"settle":false});
    submit(s, group).await;
    let reply = send(s, dm(785, "这是什么节目？", true)).await;
    assert!(reply["reply"].is_string());
    let status = api_neural_status(State(s.clone()), headers())
        .await
        .unwrap()
        .0;
    assert_eq!(status["last_turn_pacing"]["synchronous"], true);
    assert_eq!(status["last_turn_pacing"]["scheduled_wait_ms"], 0);
    let g = s.inner.lock().await;
    assert!(wait(&g, "qq:private:783").unwrap() >= 3200);
    assert_eq!(wait(&g, "qq:group:784"), Some(3200));
    assert_eq!(f.model.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn format_after_a_question_caps_the_room_deadline_only_until_new_input() {
    let f = slow().await;
    let s = &f.state;
    for (id, text) in [
        (786, "花店的窗边放什么？请用一句话回答。"),
        (787, "图上有什么？只说物品和颜色"),
    ] {
        let mut msg = dm(id, text, false);
        msg["is_owner"] = json!(true);
        assert_eq!(submit(s, msg).await["queued"], true);
        let room = format!("qq:private:{id}");
        let g = s.inner.lock().await;
        assert_eq!(wait(&g, &room), Some(700), "{text}");
        assert!(
            !g.neural_suite.initiative.rooms[&room]
                .timeline
                .last()
                .unwrap()
                .unfinished
        );
        assert_eq!(g.last_turn_eou.as_ref().unwrap().predicted_wait_ms, 3200);
    }
    submit(s, dm(787, "还有一个要求？请简短回答", false)).await;
    {
        let mut g = s.inner.lock().await;
        assert_eq!(wait(&g, "qq:private:787"), Some(3200));
        let room = "qq:private:786";
        let due = g.agent.spaces[&SpaceId(room.into())]
            .pending_due_at_ms
            .unwrap();
        s.dispatch_due_at(&mut g, due - 1);
        assert_eq!(g.room_turn_state(room), "queued");
        s.dispatch_due_at(&mut g, due);
        assert_eq!(g.room_turn_state(room), "running");
        assert_eq!(g.room_turn_state("qq:private:787"), "queued");
    }
    s.wait_for_workers().await;
    let sent = f.model.requests.lock().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0]["messages"].as_array().unwrap().last().unwrap()["content"],
        "花店的窗边放什么？请用一句话回答。"
    );
}
