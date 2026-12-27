// SPDX-License-Identifier: GPL-3.0-only
//! 在真实写线程上控制持久化顺序，检查旧副本、故障和已确认的取消之间的关系。
use super::*;
use tokio::time::timeout;

fn stable(uid: u64, id: u64, text: &str) -> Value {
    let mut input = dm(uid, text, false);
    input["message_id"] = json!(id);
    input
}

#[tokio::test]
async fn background_write_preserves_newer_journal_and_auxiliary_changes() {
    let f = Fixture::new().await;
    let s = &f.state;
    let root = &s.state_dir;
    let first = stable(560, 1, "旧快照已包含");
    let next = stable(561, 2, "排队快照之后的新消息");
    assert_eq!(submit(s, first.clone()).await["queued"], true);
    let release = s.snapshots.hold().await;
    let write = s.save_latest();
    tokio::pin!(write);
    // 首次轮询把不可变副本放进队列。写线程尚未处理时须能继续受理输入。
    tokio::select! {
        biased;
        result = &mut write => panic!("未等待写入完成 {result:?}"),
        _ = tokio::task::yield_now() => {}
    }
    assert!(s.inner.try_lock().is_ok(), "等待磁盘时仍持有业务锁");
    timeout(Duration::from_secs(3), async {
        assert_eq!(submit(s, next.clone()).await["scheduled"], true);
        let _ = api_add_reminder(
            State(s.clone()),
            headers(),
            Json(AddReminderRequest {
                title: "新建提醒".into(),
                due_at_ms: None,
                in_seconds: Some(900),
            }),
        )
        .await
        .unwrap();
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    write.await.unwrap();
    assert!(s.has_uncheckpointed_input(), "旧快照不得清空更新的入站日志");
    let saved = checkpoint::load(root).unwrap().0.unwrap();
    assert!(saved.spaces.contains_key(&SpaceId("qq:private:560".into())));
    assert!(!saved.spaces.contains_key(&SpaceId("qq:private:561".into())));
    let restarted = JarvisAppState::initialize(&config(root)).unwrap();
    assert_eq!(submit(&restarted, first).await["duplicate"], true);
    assert_eq!(submit(&restarted, next).await["duplicate"], true);
    let g = restarted.inner.lock().await;
    assert_eq!(g.reminders.items.len(), 1);
    assert_eq!(g.reminders.items[0].title, "新建提醒");
    assert_eq!(
        g.agent.spaces[&SpaceId("qq:private:561".into())]
            .pending_message()
            .0,
        "排队快照之后的新消息"
    );
    assert!(!restarted.has_uncheckpointed_input());
}

#[tokio::test]
async fn stale_completion_never_clears_a_newer_failure_and_recovery_is_observable() {
    let f = Fixture::new().await;
    let s = &f.state;
    let release = s.snapshots.hold().await;
    let first = s.save_latest();
    tokio::pin!(first);
    tokio::select! {
        biased;
        result = &mut first => panic!("未等待落盘 {result:?}"),
        _ = tokio::task::yield_now() => {}
    }
    release.send(()).unwrap();
    // 保证第一份已写完，但故意延迟轮询其完成通知。
    s.snapshots.hold().await.send(()).unwrap();
    let conflict = s.state_dir.join("neural-suite.json.tmp");
    std::fs::create_dir(&conflict).unwrap();
    {
        let g = s.inner.lock().await;
        assert!(s.persist_cancel_for_api(&g, now_epoch_ms()).is_err());
    }
    first.await.unwrap();
    assert!(
        s.snapshot_write_failed.load(Ordering::Relaxed),
        "旧通知覆盖了最新写入失败"
    );
    std::fs::remove_dir(conflict).unwrap();
    s.save_latest().await.unwrap();
    assert!(!s.snapshot_write_failed.load(Ordering::Relaxed));
    let g = s.inner.lock().await;
    let stats = s.runtime_load(&g, now_epoch_ms());
    assert_eq!(stats["snapshots"]["errors"], 1);
    assert_eq!(stats["snapshots"]["latency"]["count"], 3);
    assert!(stats["snapshots"]["last_bytes"].as_u64().unwrap() > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_waits_for_durable_order_even_if_snapshot_caller_disappears() {
    let f = Fixture::new().await;
    let s = &f.state;
    let room = "qq:private:562";
    assert_eq!(
        submit(s, stable(562, 9, "需要取消的消息")).await["scheduled"],
        true
    );
    let release = s.snapshots.hold().await;
    {
        let job = s.save_latest();
        tokio::pin!(job);
        tokio::select! {
            biased;
            result = &mut job => panic!("未等待磁盘 {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
    }
    release.send(()).unwrap();
    // 前一个调用方已经消失，写线程仍须提交其副本，再接收取消。此时发送队列本身有空位。
    let release = s.snapshots.hold().await;
    assert!(s.state_dir.join("jarvis-snapshot.json").is_file());
    let state = s.clone();
    let mut task = tokio::spawn(async move {
        cancel(&state, room).await;
    });
    timeout(Duration::from_secs(4), async {
        while !task.is_finished() && s.inner.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_millis(80), &mut task).await.is_err(),
        "写线程未确认就返回成功"
    );
    release.send(()).unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    let restarted = JarvisAppState::initialize(&config(&s.state_dir)).unwrap();
    let g = restarted.inner.lock().await;
    let st = &g.agent.spaces[&SpaceId(room.into())];
    assert!(st.pending_due_at_ms.is_none() && st.unread_lines().is_empty());
    assert!(!restarted.has_uncheckpointed_input());
}

#[tokio::test]
async fn abandoned_background_failure_still_blocks_readiness() {
    let f = Fixture::new().await;
    let s = &f.state;
    let marker = s.state_dir.join("neural-suite.json.tmp");
    std::fs::create_dir(&marker).unwrap();
    let release = s.snapshots.hold().await;
    {
        let save = s.save_latest();
        tokio::pin!(save);
        tokio::select! {
            biased;
            result = &mut save => panic!("未等待磁盘 {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
    }
    release.send(()).unwrap();
    s.snapshots.hold().await.send(()).unwrap();
    let _listener = s.sse_tx.subscribe();
    let probe = || {
        bridge_probe(
            State(s.clone()),
            headers(),
            Json(yunxi_contracts::delivery::BridgeProbe {
                protocol: yunxi_contracts::delivery::DELIVERY_PROTOCOL,
                revision: s.revision.to_string(),
                nonce: "abc1234".into(),
            }),
        )
    };
    assert_eq!(probe().await.unwrap_err(), StatusCode::SERVICE_UNAVAILABLE);
    std::fs::remove_dir(&marker).unwrap();
    s.save_latest().await.unwrap();
    assert!(probe().await.is_ok());
}
