// SPDX-License-Identifier: GPL-3.0-only
//! 深记忆表的真库往返：迁移、幂等、去重、强化、表达卡、断点。

mod common;

use surf::deep_memory::{
    DistillOutput, DistillWindow, Evidence, NewFact, NewStyle, StyleCard, ValidatedDistill,
    WindowMessage, validate,
};
use surf::js::Val;
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::pg::{self, memory_deep};
use surf::rng::SeqRng;
use surf::social;

fn fact() -> NewFact {
    NewFact {
        text: "主人对花生过敏".into(),
        subject: "person:10001".into(),
        kind: "identity".into(),
        importance: 4,
        confidence: 4,
        evidence: vec![Evidence {
            seq: 1,
            message_id: "m1".into(),
            quote: "我对花生过敏".into(),
        }],
    }
}

#[tokio::test]
async fn group_style_merges_scenes_and_counts_distinct_messages_across_restarts() {
    let Some(db) = common::test_db("style_sources").await else {
        return;
    };
    let mut session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.5])),
    )
    .await
    .unwrap();
    let key = "group:42";
    let window = |seq, id: &str, is_self| DistillWindow {
        scope_key: key.into(),
        messages: vec![WindowMessage {
            seq,
            message_id: id.into(),
            is_self,
            sender: "甲".into(),
            user_id: "10001".into(),
            text: "我嘞个豆！".into(),
            at: 1000.0,
        }],
        existing: vec![],
    };
    let proposal = |w: &DistillWindow, situation: &str| {
        validate(
            &DistillOutput {
                styles: vec![NewStyle {
                    situation: situation.into(),
                    style: "我嘞个豆".into(),
                    evidence: vec![Evidence {
                        seq: w.max_seq(),
                        message_id: "伪造".into(),
                        quote: "我嘞个豆".into(),
                    }],
                }],
                ..Default::default()
            },
            w,
        )
    };
    let first = window(1, "m1", false);
    session
        .apply_distill(&first, &proposal(&first, "惊叹"), 1000.0)
        .await
        .unwrap();
    assert_eq!(session.host.style_cards[0].mentions, 1);
    // 模拟旧键，既不能凭空产生第二行，也不能因主键冲突卡住蒸馏。
    sqlx_core::query::query("UPDATE surf_style_cards SET dedupe_key = 'group|惊叹我嘞个豆' WHERE scope_key = 'group:42'")
        .execute(&db.pool).await.unwrap();
    let id = session.host.style_cards[0].id.clone();
    drop(session);
    let mut session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.5])),
    )
    .await
    .unwrap();
    let dup = window(2, "m1", false);
    session
        .apply_distill(&dup, &proposal(&dup, "调侃"), 2000.0)
        .await
        .unwrap();
    session
        .apply_distill(&window(3, "m3", true), &Default::default(), 3000.0)
        .await
        .unwrap();
    assert_eq!(session.host.style_cards.len(), 1);
    assert_eq!(session.host.style_cards[0].mentions, 1);
    assert!(!session.host.style_cards[0].confirmed());
    let second = window(4, "m4", false);
    session
        .apply_distill(&second, &proposal(&second, "吐槽"), 4000.0)
        .await
        .unwrap();
    let loaded = memory_deep::load(&db.pool, "yunxi").await.unwrap();
    assert_eq!(loaded.styles.len(), 1);
    let card = &loaded.styles[0];
    assert_eq!(card.id, id);
    assert_eq!(card.mentions, 2);
    assert!(card.confirmed() && card.situation.contains("吐槽"));
    session
        .apply_distill(&window(5, "m5", false), &Default::default(), 5000.0)
        .await
        .unwrap();
    let loaded = memory_deep::load(&db.pool, "yunxi").await.unwrap();
    assert_eq!(loaded.styles[0].mentions, 3);
    assert_eq!(loaded.styles, session.host.style_cards);
    db.drop_schema().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deep_memory_round_trips_and_dedupes() {
    let Some(db) = common::test_db("deep_memory").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    pg::migrate(&db.pool).await.expect("migrate twice");

    let made = surf::deep_memory::MemoryFact::from_new(&fact(), "f1".into(), "group:42", 1_000.0);
    let id = memory_deep::insert_fact(&db.pool, "yunxi", &made)
        .await
        .expect("insert");
    assert_eq!(id, "f1");

    // 同作用域同正文的第二次写入走唯一键，沿用旧 id 并把 mentions 加一。
    let duplicate =
        surf::deep_memory::MemoryFact::from_new(&fact(), "f2".into(), "group:42", 2_000.0);
    let canonical = memory_deep::insert_fact(&db.pool, "yunxi", &duplicate)
        .await
        .expect("dedupe");
    assert_eq!(canonical, "f1");

    let loaded = memory_deep::load(&db.pool, "yunxi").await.expect("load");
    let rows = loaded.facts.get("group:42").expect("scope");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "f1");
    assert_eq!(rows[0].mentions, 2);
    assert_eq!(rows[0].subject_id, "10001");

    let style = StyleCard {
        id: "s1".into(),
        scope_key: "group:42".into(),
        situation: "表示惊叹".into(),
        style: "我嘞个豆".into(),
        evidence: vec![],
        mentions: 1,
        last_seen_at: 1_000.0,
    };
    let style_id = memory_deep::upsert_style(&db.pool, "yunxi", &style)
        .await
        .expect("style");
    assert_eq!(style_id, "s1");
    memory_deep::save_checkpoint(&db.pool, "yunxi", "group:42", 7)
        .await
        .expect("checkpoint");

    let loaded = memory_deep::load(&db.pool, "yunxi").await.expect("reload");
    assert_eq!(loaded.styles.len(), 1);
    assert_eq!(loaded.styles[0].situation, "表示惊叹");
    assert_eq!(loaded.checkpoints.get("group:42"), Some(&7));

    // 另一个角色看不到这些行。
    let other = memory_deep::load(&db.pool, "someone-else")
        .await
        .expect("other");
    assert!(other.facts.is_empty());
    assert!(other.styles.is_empty());
    assert!(other.checkpoints.is_empty());

    db.drop_schema().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_open_loads_the_deep_tables() {
    let Some(db) = common::test_db("deep_session").await else {
        return;
    };
    let session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.5])),
    )
    .await
    .expect("session open");
    assert!(session.host.facts.is_empty());
    assert!(session.host.style_cards.is_empty());
    assert!(session.host.distill_through.is_empty());
    db.drop_schema().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn distill_window_and_apply_write_facts_and_checkpoint() {
    let Some(db) = common::test_db("deep_apply").await else {
        return;
    };
    let mut session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.5])),
    )
    .await
    .expect("session open");
    let now = 1_793_000_000_000.0;
    let mut conv = social::new_conversation(&session.host.pack);
    conv.set("bootstrapSent", Val::Bool(true));
    let recent: Vec<Val> = (1..=20)
        .map(|seq| {
            Val::obj()
                .with("seq", seq as f64)
                .with("plain", format!("消息{seq}"))
                .with("text", format!("消息{seq}"))
                .with("sender", "甲")
                .with("userId", "10001")
                .with("isSelf", false)
        })
        .collect();
    conv.set("recentMessages", Val::Arr(recent));
    session.host.conversations.insert("group:42".into(), conv);

    session.host.cfg.seed_daily_cost(now, 100.0);
    session.host.cfg.token_guard.max_daily_cost_cny = 1.0;
    assert!(session.distill_due(now).is_empty());
    session.host.cfg.seed_daily_cost(now, 0.0);
    session.host.cfg.token_guard.max_daily_cost_cny = 50.0;

    let windows = session.distill_due(now);
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].messages.len(), 20);
    assert_eq!(windows[0].messages[0].seq, 1);

    let validated = ValidatedDistill {
        facts: vec![NewFact {
            text: "甲喜欢消息1".into(),
            subject: "person:10001".into(),
            kind: "preference".into(),
            importance: 4,
            confidence: 4,
            evidence: vec![Evidence {
                seq: 1,
                message_id: "m1".into(),
                quote: "消息1".into(),
            }],
        }],
        styles: vec![NewStyle {
            situation: "表示惊叹".into(),
            style: "我嘞个豆".into(),
            evidence: vec![Evidence {
                seq: 2,
                message_id: "m2".into(),
                quote: "消息2".into(),
            }],
        }],
        rejected: vec![],
        summary: "一条新事实".into(),
    };
    session
        .apply_distill(&windows[0], &validated, now + 1_000.0)
        .await
        .expect("apply");
    assert_eq!(session.host.facts["group:42"].len(), 1);
    assert_eq!(session.host.facts["group:42"][0].text, "甲喜欢消息1");
    assert_eq!(session.host.distill_through.get("group:42"), Some(&20));
    assert_eq!(session.host.style_cards.len(), 1);

    let loaded = memory_deep::load(&db.pool, "yunxi").await.expect("load");
    assert_eq!(loaded.facts["group:42"][0].mentions, 1);
    assert_eq!(loaded.checkpoints.get("group:42"), Some(&20));
    assert_eq!(loaded.styles.len(), 1);
    assert_eq!(loaded.styles[0].scope_key, "group:42");
    db.drop_schema().await;
}
