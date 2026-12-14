// SPDX-License-Identifier: GPL-3.0-only
//! 真库故障与重启。每个用例只使用自己的临时 schema。
mod common;

use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::types::Json;
use surf::deep_memory::{Evidence, NewFact, NewStyle, ValidatedDistill};
use surf::js::Val;
use surf::persona::RolePack;
use surf::pg::{memory_deep, session::Session};
use surf::rng::SplitMix64;
use surf::rollout::RolloutStage;
use surf::runtime::{InboundMessage, Kind};

const NOW: f64 = 1_793_000_000_000.0;
const KEY: &str = "group:42";

async fn open(db: &common::TestDb) -> Session {
    let mut session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SplitMix64::new(42)),
    )
    .await
    .expect("open");
    session.host.cfg.rollout = RolloutStage::Full;
    session.host.cfg.owner_qq = "10001".into();
    session.host.cfg.self_user_id = "90000".into();
    session.host.cfg.background = true;
    session
}

fn msg(id: i64, plain: &str) -> InboundMessage {
    InboundMessage {
        kind: Kind::Group,
        conversation_id: 42,
        user_id: 10001,
        self_id: 90000,
        message_id: id,
        display_name: "甲".into(),
        plain: plain.into(),
        segments: Val::Arr(vec![]),
        is_owner: true,
        quote_target_is_self: false,
        sender_blocked: false,
    }
}

async fn maintenance(s: &mut Session, now: f64) -> surf::pg::session::MemoryMaintenance {
    s.start_memory_maintenance(now)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap()
}

#[tokio::test]
async fn upgrade_resumes_only_inboxes_already_persisted_before_maintenance() {
    let Some(db) = common::test_db("inbox_seed").await else {
        return;
    };
    drop(open(&db).await);
    let mut card = surf::memory_card::create_empty_card(NOW);
    card.set("lastMaintenanceAt", card.get("createdAt").clone());
    query("UPDATE surf_memory_files SET content = $1 WHERE file='memory-card.json'")
        .bind(card.to_json_string())
        .execute(&db.pool)
        .await
        .unwrap();
    // 两条消息自己的时间都早于这轮。只凭消息时间会漏掉延迟写入的那条。
    for (suffix, offset, text) in [
        (".1", -60., "已经处理过的旧消息"),
        ("", 60., "延迟写入的主人消息"),
    ] {
        let line = Val::obj()
            .with("at", NOW - 120_000.)
            .with("text", text)
            .with("isOwner", true)
            .with("senderId", "10001")
            .with("sender", "甲");
        query(
            "INSERT INTO surf_memory_files (character_id,file,content,updated_at)
               VALUES ('yunxi',$1,$2,to_timestamp($3))",
        )
        .bind(format!("memory-inbox.jsonl{suffix}"))
        .bind(format!("{}\n", line.to_json_string()))
        .bind(NOW / 1000. + offset)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let mut s = open(&db).await;
    let result = maintenance(&mut s, NOW + 120_000.).await;
    assert!(s.finish_memory_maintenance(result).await.unwrap());
    let records = s.memory_records(NOW + 120_000.);
    let rows = records.as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("text").as_str(), Some("延迟写入的主人消息"));
    db.drop_schema().await;
}

#[tokio::test]
async fn maintenance_keeps_concurrent_inbound_and_rejects_stale_card() {
    let Some(db) = common::test_db("maintenance").await else {
        return;
    };
    let mut s = open(&db).await;
    s.handle(&msg(1, "第一条主人消息"), NOW).await.unwrap();
    let job = s.start_memory_maintenance(NOW + 1.).await.unwrap().unwrap();
    s.handle(&msg(2, "第二条主人消息"), NOW + 2.).await.unwrap();
    assert!(
        s.finish_memory_maintenance(job.await.unwrap())
            .await
            .unwrap()
    );
    assert_eq!(s.memory_records(NOW).as_array().unwrap().len(), 1);
    assert!(
        s.start_memory_maintenance(NOW + 3.)
            .await
            .unwrap()
            .is_none()
    );
    let next = NOW + 650_000.;
    let stale = maintenance(&mut s, next).await;
    s.reload_memory(next).await.unwrap();
    assert!(!s.finish_memory_maintenance(stale).await.unwrap());
    let result = maintenance(&mut s, next).await;
    assert!(s.finish_memory_maintenance(result).await.unwrap());
    let stored = open(&db).await.memory_records(next);
    let rows = stored.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].get("text").as_str(), Some("第二条主人消息"));
    db.drop_schema().await;
}

#[tokio::test]
async fn failed_maintenance_does_not_publish_a_prompt_or_advance_progress() {
    let Some(db) = common::test_db("maintenance_tx").await else {
        return;
    };
    let mut s = open(&db).await;
    s.handle(&msg(1, "本次写入失败后再试"), NOW).await.unwrap();
    let prompt = s.host.memory_prompt.clone();
    let result = maintenance(&mut s, NOW).await;
    query(
        "ALTER TABLE surf_memory_files ADD CONSTRAINT block_card
           CHECK (file <> 'memory-card.json') NOT VALID",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let error = s.finish_memory_maintenance(result).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("23514")
    );
    assert_eq!(s.host.memory_prompt, prompt);
    assert_eq!(s.host.last_memory_maintain_at, 0.);
    assert!(s.memory_records(NOW).as_array().unwrap().is_empty());
    query("ALTER TABLE surf_memory_files DROP CONSTRAINT block_card")
        .execute(&db.pool)
        .await
        .unwrap();
    let retry = maintenance(&mut s, NOW + 1.).await;
    assert!(s.finish_memory_maintenance(retry).await.unwrap());
    let count: i64 = query_scalar("SELECT COUNT(*) FROM surf_memory_archive")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    db.drop_schema().await;
}

#[tokio::test]
async fn malformed_runtime_is_not_a_missing_row() {
    let Some(db) = common::test_db("malformed").await else {
        return;
    };
    let mut s = open(&db).await;
    let old =
        serde_json::json!({"recentMessages":[{"seq":20,"plain":"旧消息"}],"lastUnreadSeq":20});
    query("INSERT INTO surf_conversations (key,runtime) VALUES ($1,$2)")
        .bind(KEY)
        .bind(Json(&old))
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(!s.ensure_conversation_loaded(KEY, NOW).await);
    assert!(matches!(
        s.handle(&msg(21, "新消息"), NOW).await,
        Err(sqlx_core::Error::Decode(_))
    ));
    assert!(!s.host.conversations.contains_key(KEY));
    s.flush_conversation(KEY).await.unwrap();
    let Json(saved): Json<serde_json::Value> =
        query_scalar("SELECT runtime FROM surf_conversations WHERE key=$1")
            .bind(KEY)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(saved, old);
    let mut fresh = msg(1, "新消息");
    fresh.conversation_id = 43;
    s.handle(&fresh, NOW).await.unwrap();
    assert!(open(&db).await.ensure_conversation("group:43", NOW).await);
    db.drop_schema().await;
}

#[tokio::test]
async fn quiet_hours_wakes_survive_restart_once_and_respect_blocks() {
    let Some(db) = common::test_db("morning").await else {
        return;
    };
    let mut s = open(&db).await;
    let night = 1_796_226_300_000.0;
    let morning = night + 7.25 * 3_600_000.0;
    for peer in [10002, 10003] {
        let mut m = msg(peer, "夜里的私聊");
        m.kind = Kind::Private;
        m.is_owner = false;
        m.conversation_id = peer;
        m.user_id = peer;
        let report = s.handle(&m, night).await.unwrap();
        assert_eq!(report.batch_wait_ms, Some(morning - night));
    }
    drop(s);
    let mut s = open(&db).await;
    s.host.cfg.deny_private.push("10003".into());
    s.hydrate_background_conversations(morning - 1000.).await;
    assert!(!s.host.conversations.contains_key("private:10002"));
    s.hydrate_background_conversations(morning).await;
    assert!(!s.host.conversations.contains_key("private:10003"));
    let fired = s.pump(morning).await.unwrap();
    let keys: Vec<_> = fired
        .iter()
        .filter(|r| r.prompt.is_some())
        .map(|r| &*r.key)
        .collect();
    assert_eq!(keys, ["private:10002"]);
    drop(s);
    let mut s = open(&db).await;
    s.host.cfg.deny_private.push("10003".into());
    s.hydrate_background_conversations(morning + 60_000.).await;
    assert!(s.pump(morning + 60_000.).await.unwrap().is_empty());
    db.drop_schema().await;
}

async fn next_window(s: &mut Session, offset: i64, at: f64) -> surf::deep_memory::DistillWindow {
    for i in 1..=20 {
        s.handle(&msg(offset + i, "我喜欢爬山"), at + i as f64 * 1000.)
            .await
            .unwrap();
    }
    let mut windows = s.distill_due(at + 21_000.);
    assert_eq!(windows.len(), 1);
    windows.pop().unwrap()
}

fn extraction() -> ValidatedDistill {
    let evidence = vec![Evidence {
        seq: 1,
        message_id: "1".into(),
        quote: "我喜欢爬山".into(),
    }];
    ValidatedDistill {
        facts: vec![NewFact {
            text: "甲喜欢爬山".into(),
            subject: "person:10001".into(),
            kind: "preference".into(),
            importance: 4,
            confidence: 4,
            evidence: evidence.clone(),
        }],
        styles: vec![NewStyle {
            situation: "户外".into(),
            style: "去爬山".into(),
            evidence,
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn reset_preserves_sequence_and_discards_pre_reset_windows() {
    let Some(db) = common::test_db("reset_seq").await else {
        return;
    };
    let mut s = open(&db).await;
    let first = next_window(&mut s, 0, NOW).await;
    s.apply_distill(&first, &extraction(), NOW + 25_000.)
        .await
        .unwrap();
    let pending = next_window(&mut s, 20, NOW + 400_000.).await;
    s.handle(&msg(41, "/reset"), NOW + 428_000.).await.unwrap();
    assert!(!s.host.conversations.contains_key(KEY));
    assert_eq!(s.host.distill_through[KEY], 40);
    assert!(!s.host.distill_at.contains_key(KEY));
    drop(s);
    let mut s = open(&db).await;
    let fresh = next_window(&mut s, 41, NOW + 430_000.).await;
    assert_eq!(fresh.messages[0].seq, 41);
    s.apply_distill(&pending, &extraction(), NOW + 460_000.)
        .await
        .unwrap();
    let deep = memory_deep::load(&db.pool, "yunxi").await.unwrap();
    assert_eq!(deep.checkpoints[KEY], 40);
    assert_eq!(deep.facts[KEY][0].mentions, 1);
    s.apply_distill(&fresh, &Default::default(), NOW + 470_000.)
        .await
        .unwrap();
    assert_eq!(s.host.distill_through[KEY], 60);
    s.handle(&msg(62, "/new"), NOW + 480_000.).await.unwrap();
    assert!(s.ensure_conversation_loaded(KEY, NOW + 481_000.).await);
    assert_eq!(
        s.host.conversations[KEY].get("lastUnreadSeq").to_number(),
        60.
    );
    db.drop_schema().await;
}

#[tokio::test]
async fn distillation_rolls_back_all_writes_and_replay_is_idempotent() {
    let Some(db) = common::test_db("window_tx").await else {
        return;
    };
    let mut s = open(&db).await;
    let window = next_window(&mut s, 0, NOW).await;
    let mut bad = extraction();
    bad.styles[0].style = "x\0x".into();
    assert!(s.apply_distill(&window, &bad, NOW + 25_000.).await.is_err());
    let deep = memory_deep::load(&db.pool, "yunxi").await.unwrap();
    assert!(deep.facts.is_empty() && deep.styles.is_empty() && deep.checkpoints.is_empty());
    assert!(
        s.host.facts.is_empty()
            && s.host.style_cards.is_empty()
            && s.host.distill_through.is_empty()
    );
    let mut other = open(&db).await;
    for session in [&mut s, &mut other] {
        session
            .apply_distill(&window, &extraction(), NOW + 30_000.)
            .await
            .unwrap();
        assert_eq!(session.host.facts[KEY][0].mentions, 1);
        assert_eq!(session.host.style_cards[0].mentions, 1);
        assert_eq!(session.host.distill_through[KEY], 20);
    }
    let deep = memory_deep::load(&db.pool, "yunxi").await.unwrap();
    assert_eq!(deep.facts[KEY][0].mentions, 1);
    assert_eq!(deep.styles[0].mentions, 1);
    assert_eq!(deep.checkpoints[KEY], 20);
    db.drop_schema().await;
}

#[tokio::test]
async fn malformed_audit_does_not_discard_or_duplicate_other_rows() {
    let Some(db) = common::test_db("audit_queue").await else {
        return;
    };
    let mut s = open(&db).await;
    for msg in ["first", "x\0x", "second"] {
        s.host
            .audits
            .push(("gate-events", Val::obj().with("msg", msg)));
    }
    let error = s.pump(NOW).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("22P05")
    );
    assert_eq!(s.host.audits.len(), 1);
    s.pump(NOW + 1000.).await.unwrap();
    s.pump(NOW + 2000.).await.unwrap();
    let rows: Vec<String> =
        query_scalar("SELECT payload->>'msg' FROM surf_audit_events ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(rows, ["first", "second"]);
    db.drop_schema().await;
}

#[tokio::test]
async fn ledger_and_daily_totals_commit_together_and_retry_once() {
    let Some(db) = common::test_db("ledger_tx").await else {
        return;
    };
    let mut s = open(&db).await;
    for cost in [1.0, 2.0] {
        s.host.ledger.push(
            Val::obj()
                .with("key", KEY)
                .with("t", NOW)
                .with("cny", cost)
                .with("b", Val::obj().with("input", 3.).with("output", 5.)),
        );
    }
    query("ALTER TABLE surf_token_daily ADD CONSTRAINT test_fault CHECK (false)")
        .execute(&db.pool)
        .await
        .unwrap();
    let error = s.pump(NOW).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().constraint(),
        Some("test_fault")
    );
    let count: i64 = query_scalar("SELECT count(*) FROM surf_token_ledger")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(s.host.ledger.len(), 2);
    query("ALTER TABLE surf_token_daily DROP CONSTRAINT test_fault")
        .execute(&db.pool)
        .await
        .unwrap();
    // 模拟重试已经提交、但应用没有收到回执。队首仍持有上次保留的
    // 主键；再次 pump 时明细、日汇总都不能重复计费。
    query(
        "INSERT INTO surf_token_ledger (id,at,bucket,cny,payload)
         SELECT last_value, NOW(), 'qq', 1, $1 FROM surf_token_ledger_id_seq",
    )
    .bind(Json(s.host.ledger[0].to_json()))
    .execute(&db.pool)
    .await
    .unwrap();
    query("INSERT INTO surf_token_daily (day,bucket,payload) VALUES ($1::date, 'qq', $2)")
        .bind(surf::export::today_key(NOW))
        .bind(Json(serde_json::json!({"cost":1,"tokens":8})))
        .execute(&db.pool)
        .await
        .unwrap();
    s.pump(NOW + 1000.).await.unwrap();
    s.pump(NOW + 2000.).await.unwrap();
    assert!(s.host.ledger.is_empty());
    let rows: Vec<f64> = query_scalar("SELECT cny::float8 FROM surf_token_ledger ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, [1., 2.]);
    let Json(total): Json<serde_json::Value> =
        query_scalar("SELECT payload FROM surf_token_daily WHERE bucket='qq'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(total["cost"].as_f64(), Some(3.));
    assert_eq!(total["tokens"].as_f64(), Some(16.));
    db.drop_schema().await;
}
