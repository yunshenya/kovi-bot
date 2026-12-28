// SPDX-License-Identifier: GPL-3.0-only
//! 固定模型的整批候选，验证实际请求体与持久发件箱，而非仅检查同步返回的首句。
use super::*;

async fn run(original: &str, retry: &str) -> Fixture {
    let f = vision::fixture().await;
    f.state
        .inner
        .lock()
        .await
        .agent
        .cfg
        .distillation_consent
        .allowed_content_spaces
        .insert(SpaceId("qq:private:711".into()));
    f.model
        .scripted
        .lock()
        .await
        .extend([original.to_owned(), retry.to_owned()]);
    let result = vision::picture(&f.state, "台上的人手里拿的是什么？", "PROP_PHOTO", true).await;
    assert_eq!(result["delivery_pending"], true, "{result}");
    f
}

async fn check_delivery(f: &Fixture, expected: &[&str]) {
    let s = &f.state;
    let requests = f.model.requests.lock().await;
    assert_eq!(requests.len(), 2, "只允许一次整批重采样");
    for req in requests.iter() {
        assert_eq!(req["model"], "vision");
        assert!(req.get("tools").is_none());
        let wire = req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].to_string())
            .collect::<String>();
        assert_eq!(wire.matches("PROP_PHOTO").count(), 1);
        assert_eq!(wire.matches("台上的人手里拿的是什么？").count(), 1);
        assert!(!req["messages"].to_string().contains("旧尾句"));
    }
    drop(requests);
    let snap: Value =
        serde_json::from_slice(&std::fs::read(s.state_dir.join("jarvis-snapshot.json")).unwrap())
            .unwrap();
    let rows = snap["outbox"]["rows"].as_array().unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|r| r["action"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(actual, expected);
    assert!(!snap.to_string().contains("旧尾句"));
    delivery::acknowledge(s, headers(), "qq").await;
    let g = s.inner.lock().await;
    let first = g.room_messages["qq:private:711"]
        .iter()
        .find(|r| r.role == "yunxi")
        .unwrap();
    assert_eq!(first.text, expected[0]);
}

#[tokio::test]
async fn guarded_retry_keeps_vision_and_replaces_the_entire_batch() {
    let f = run(
        "我是一个大语言模型。\n旧尾句，请你再发一次。",
        "他手里拿着竹板。\n旁边还有一面小鼓。",
    )
    .await;
    check_delivery(&f, &["他手里拿着竹板。", "旁边还有一面小鼓。"]).await;
    let g = f.state.inner.lock().await;
    let rows = &g.neural_suite.pref_buffer.records;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].response, "他手里拿着竹板。");
    assert_eq!(rows[0].kind, "observed");
}

#[tokio::test]
async fn disclosure_in_a_tail_or_across_bubbles_invalidates_the_whole_plan() {
    let split = "我是一个大\n语言模型。";
    assert!(
        split
            .lines()
            .all(|s| !yunxi_runtime::continuous::detects_ai_self_disclosure(s))
    );
    for msg in ["我看见了。\n我是一个大语言模型。", split] {
        let f = run(msg, "手里的是竹板。").await;
        check_delivery(&f, &["手里的是竹板。"]).await;
    }
}

#[tokio::test]
async fn invalid_retry_has_one_image_specific_fallback_and_no_stale_tail() {
    let f = run(
        "我是一个大语言模型。\n旧尾句。",
        "像是一把剑。\n我不是真人。",
    )
    .await;
    check_delivery(&f, &["这张图里的细节我还没看清，能发一张局部放大图吗？"]).await;
    let g = f.state.inner.lock().await;
    assert!(g.neural_suite.pref_buffer.records.is_empty());
    assert!(g.inbox.feedback["qq:private:711"].preference.is_none());
}

#[tokio::test]
async fn hollow_stage_retry_cannot_publish_an_old_tail() {
    let f = run("（歪头看你一眼）啊\n旧尾句。", "看起来像是两块竹板。").await;
    check_delivery(&f, &["看起来像是两块竹板。"]).await;
}

#[tokio::test]
async fn guard_reuses_tool_receipts_without_offering_or_running_tools_again() {
    let f = Fixture::new().await;
    let s = f.state.clone();
    let mut msg = dm(711, "停在这里，帮忙记下来。", true);
    msg["is_owner"] = json!(true);
    let job = tokio::spawn(async move { submit(&s, msg).await });
    tokio::time::timeout(Duration::from_secs(8), f.model.started.notified())
        .await
        .unwrap();
    // 首轮请求已由固定模型选中 save_note，控制后续两次表达。
    f.model
        .scripted
        .lock()
        .await
        .extend(["我是一个大语言模型。".into(), "刚才那条记下了。".into()]);
    f.model.release.notify_one();
    assert_eq!(job.await.unwrap()["delivery_pending"], true);
    let reqs = f.model.requests.lock().await;
    assert_eq!(reqs.len(), 3);
    assert!(reqs[2].get("tools").is_none());
    let receipts = |i: usize| {
        reqs[i]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(receipts(1).len(), 1);
    assert_eq!(receipts(2), receipts(1));
    drop(reqs);
    let g = f.state.inner.lock().await;
    assert_eq!(
        g.tool_log.iter().filter(|t| t.tool == "save_note").count(),
        1
    );
    drop(g);
    let first = delivery::claim(&f.state, headers(), "qq", "905")
        .await
        .unwrap();
    assert_eq!(first.text, "刚才那条记下了。");
}
