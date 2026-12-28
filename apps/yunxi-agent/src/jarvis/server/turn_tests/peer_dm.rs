// SPDX-License-Identifier: GPL-3.0-only
//! 普通好友不会附带 @ 或主人标记。经过 OneBot 入口、实际排期、回环模型和发送确认。
use super::*;

const ROOM: &str = "qq:private:404";

async fn fixture() -> Fixture {
    let f = Fixture::new().await;
    // 提交时间取墙钟和模拟时钟的较晚者。让模拟的下午始终在墙钟之后。
    f.state.inner.lock().await.sim_clock_offset_ms += 86_400_000;
    f
}

async fn incoming(f: &Fixture, id: i32, text: &str) -> Value {
    let event = json!({
        "message_type":"private", "sub_type":"friend", "self_id":905, "user_id":404,
        "message_id":id, "message":[{"type":"text","data":{"text":text}}], "settle":false
    });
    submit(&f.state, event).await
}

// 只推进测试时钟，不强制关闭攒窗，也不把推迟到 15 秒以后的工单当成本轮已运行。
async fn advance(f: &Fixture, ms: i64) {
    let s = &f.state;
    {
        let mut g = s.inner.lock().await;
        g.sim_clock_offset_ms += ms;
        let now = g.clock(now_epoch_ms());
        s.dispatch_due_at(&mut g, now);
    }
    s.wait_for_workers().await;
    delivery::acknowledge(s, headers(), "qq").await;
}

#[tokio::test]
async fn ordinary_greeting_reaches_the_right_friend_without_owner_rights() {
    let f = fixture().await;
    f.model
        .scripted
        .lock()
        .await
        .push_back("嗨，今天过得怎么样？".into());
    assert_eq!(incoming(&f, 1, "你好呀").await["scheduled"], true);
    advance(&f, 3_300).await;
    let items = delivery::items(&f.state).await;
    assert_eq!(items.as_array().unwrap().len(), 1, "{items}");
    assert_eq!(items[0]["room_id"], ROOM);
    assert_eq!(items[0]["status"], "confirmed");
    let g = f.state.inner.lock().await;
    let st = &g.agent.spaces[&SpaceId(ROOM.into())];
    assert_eq!(st.last_actor.as_ref().unwrap().role, PrincipalRole::Peer);
    assert!(matches!(
        &g.agent.trace.back().unwrap().trigger,
        TriggerReason::HabitEscalated { rule: 1, detail }
            if detail.contains("好友私聊 Transformer")
    ));
    assert_eq!(st.recent_lines.back().unwrap().text, "嗨，今天过得怎么样？");
    assert_eq!(st.thinks_last_hour(), 1);
    drop(g);
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].get("tools").is_none());
    assert_eq!(
        requests[0]["messages"].as_array().unwrap().last().unwrap()["content"],
        "你好呀"
    );
}

#[tokio::test]
async fn crossed_ping_is_quiet_but_the_following_invitation_gets_one_turn() {
    let f = fixture().await;
    f.model
        .scripted
        .lock()
        .await
        .extend(["在呀，怎么啦？".into(), "我今晚得早睡啦。".into()]);
    incoming(&f, 1, "你在吗？").await;
    advance(&f, 3_300).await;
    assert_eq!(f.model.requests.lock().await.len(), 1);
    incoming(&f, 2, "在不在？").await;
    advance(&f, 3_300).await;
    {
        let g = f.state.inner.lock().await;
        let st = &g.agent.spaces[&SpaceId(ROOM.into())];
        assert!(
            st.pending_due_at_ms.is_none(),
            "已经答过的在线询问不能挂到下一轮"
        );
        assert!(st.unread_lines().is_empty());
    }
    assert_eq!(f.model.requests.lock().await.len(), 1);
    incoming(&f, 3, "你今晚干嘛").await;
    advance(&f, 200).await;
    incoming(&f, 4, "要不要一起散步").await;
    advance(&f, 3_300).await;
    {
        let reqs = f.model.requests.lock().await;
        assert_eq!(reqs.len(), 2, "没有等到 15 秒就应该接住这两句");
        let last = reqs[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"], "你今晚干嘛\n要不要一起散步");
    }
    incoming(&f, 5, "嗯嗯").await;
    advance(&f, 20_000).await;
    assert_eq!(f.model.requests.lock().await.len(), 2, "收尾不硬接");
    assert_eq!(delivery::items(&f.state).await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn let_a_peer_finish_and_keep_stop_and_hourly_budget_binding() {
    let f = fixture().await;
    incoming(&f, 1, "我跟你说，").await;
    advance(&f, 3_300).await;
    assert!(f.model.requests.lock().await.is_empty());
    incoming(&f, 2, "今天碰到一只橘猫").await;
    advance(&f, 3_300).await;
    {
        let reqs = f.model.requests.lock().await;
        assert_eq!(reqs.len(), 1);
        let last = reqs[0]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"], "我跟你说，\n今天碰到一只橘猫");
    }
    incoming(&f, 3, "刚刚忘了告诉你").await;
    assert_eq!(
        incoming(&f, 4, "不用回复了，谢谢。").await["scheduled"],
        false
    );
    advance(&f, 20_000).await;
    {
        let mut g = f.state.inner.lock().await;
        g.agent.cfg.scheduler.max_thinks_per_hour = 1;
    }
    incoming(&f, 5, "你有空吗？").await;
    advance(&f, 20_000).await;
    let g = f.state.inner.lock().await;
    let st = &g.agent.spaces[&SpaceId(ROOM.into())];
    assert!(st.pending_due_at_ms.is_none());
    assert!(st.unread_lines().is_empty());
    assert_eq!(st.thinks_last_hour(), 1);
    assert_eq!(f.model.requests.lock().await.len(), 1);
}

#[tokio::test]
async fn same_short_answer_depends_on_the_confirmed_question() {
    let f = fixture().await;
    f.model.scripted.lock().await.extend([
        "想听那只小猫的故事吗？".into(),
        "它把我的围巾当窝了。".into(),
    ]);
    incoming(&f, 1, "早").await;
    advance(&f, 3_300).await;
    incoming(&f, 2, "嗯嗯").await;
    advance(&f, 3_300).await;
    assert_eq!(f.model.requests.lock().await.len(), 2);
    incoming(&f, 3, "嗯嗯").await;
    advance(&f, 20_000).await;
    assert_eq!(f.model.requests.lock().await.len(), 2);
    incoming(&f, 4, "然后呢？").await;
    advance(&f, 3_300).await;
    assert_eq!(f.model.requests.lock().await.len(), 3);
}

#[tokio::test]
async fn explicit_pause_expires_but_a_quoted_pause_still_gets_an_answer() {
    let f = fixture().await;
    incoming(&f, 1, "先等我一下").await;
    advance(&f, 3_300).await;
    {
        let g = f.state.inner.lock().await;
        let st = &g.agent.spaces[&SpaceId(ROOM.into())];
        assert!(st.pending_due_at_ms.is_some());
        assert_eq!(st.unread_lines().len(), 1);
    }
    advance(&f, 18_000).await;
    assert!(f.model.requests.lock().await.is_empty());
    incoming(&f, 2, "“等我一下”怎么用英文说？").await;
    advance(&f, 3_300).await;
    let reqs = f.model.requests.lock().await;
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0]["messages"].as_array().unwrap().last().unwrap()["content"],
        "“等我一下”怎么用英文说？"
    );
}

#[tokio::test]
async fn only_a_confirmed_exchange_shortens_the_gap_and_pings_can_be_renewed() {
    let f = fixture().await;
    let s = &f.state;
    let sid = SpaceId(ROOM.into());
    incoming(&f, 1, "你在吗？").await;
    {
        let mut g = s.inner.lock().await;
        g.sim_clock_offset_ms += 3_300;
        let now = g.clock(now_epoch_ms());
        s.dispatch_due_at(&mut g, now);
    }
    s.wait_for_workers().await;
    let pending = delivery::claim(s, headers(), "qq", "905").await.unwrap();
    incoming(&f, 2, "在不在？").await;
    // 历史回执可以统计送达，但不能让新输入被判为“刚刚已经回答过”。
    let Json(receipt) = delivery::report(
        s,
        headers(),
        &pending,
        yunxi_contracts::delivery::DeliveryState::Confirmed,
        Some(701),
    )
    .await
    .unwrap();
    assert_eq!(receipt["status"], "confirmed");
    advance(&f, 3_300).await;
    {
        let g = s.inner.lock().await;
        let st = &g.agent.spaces[&sid];
        assert_eq!(
            st.pending_due_at_ms,
            Some(st.last_think_at_ms.unwrap() + 15_000)
        );
        assert_eq!(st.unread_lines().len(), 1);
    }
    advance(&f, 12_500).await;
    assert_eq!(f.model.requests.lock().await.len(), 2);
    advance(&f, 4_000).await;
    incoming(&f, 3, "你在吗？").await;
    advance(&f, 3_300).await;
    assert_eq!(f.model.requests.lock().await.len(), 3);
}

#[tokio::test]
async fn trailing_ellipsis_does_not_discard_a_disclosure_when_the_pause_ends() {
    let f = fixture().await;
    incoming(&f, 1, "今天有点难受……").await;
    advance(&f, 3_300).await;
    assert!(f.model.requests.lock().await.is_empty());
    advance(&f, 15_000).await;
    let reqs = f.model.requests.lock().await;
    assert_eq!(reqs.len(), 1, "给了对方补充时间后，仍要考虑这句倾诉");
    assert_eq!(
        reqs[0]["messages"].as_array().unwrap().last().unwrap()["content"],
        "今天有点难受……"
    );
}
