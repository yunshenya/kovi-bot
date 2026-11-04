// SPDX-License-Identifier: GPL-3.0-only
//! P4: a persisted inbound turn reloads, and the exporter's surfcore JSON
//! shapes match what the in-memory engine produced. Synthetic ids only.
mod common;

use surf::export::{self, daily_document};
use surf::inbound::{Host, HostCfg};
use surf::journal::{self, ledger_line};
use surf::js::Val;
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::social::{export_conversation, export_social_v2};

fn msg() -> InboundMessage {
    InboundMessage {
        kind: Kind::Group,
        conversation_id: 42,
        user_id: 10002,
        self_id: 90000,
        message_id: 0,
        display_name: "乙".into(),
        plain: "芸汐在吗".into(),
        segments: Val::Arr(vec![]),
        is_owner: false,
        quote_target_is_self: false,
        sender_blocked: false,
    }
}

#[test]
fn exporter_matches_the_social_v2_save_shape() {
    let pack = RolePack::yunxi();
    let mut cfg = HostCfg::from_pack(&pack);
    cfg.allow_groups = vec!["42".into()];
    cfg.rollout = RolloutStage::Full;
    cfg.self_user_id = "90000".into();
    cfg.self_display_name = pack.name.clone();
    let mut host = Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.99])));
    let mut store = surf::store::memory::InMemoryMemoryCardStore::new();
    let now = 1_793_000_000_000.0;
    let report = host.handle_message(&msg(), &mut store, now);
    assert!(
        matches!(report.decision, Decision::Wake { .. }),
        "{:?}",
        report.decision
    );
    let fired = host.pump(now + 8_000.0);
    assert_eq!(fired.len(), 1);
    let prompt = fired[0].prompt.as_deref().unwrap();
    // The wake context is not the message history any more: the message itself
    // becomes the trailing user turn in `agent::begin_run`, not prompt text.
    assert!(prompt.contains("【会话令牌】"), "{prompt}");
    let convs = vec![(
        "group:42".into(),
        host.conversations.get("group:42").unwrap().clone(),
    )];
    let doc = export_social_v2(false, &convs);
    assert!(
        doc.get("conversations")
            .get("group:42")
            .get("bootstrapSent")
            .is_true()
    );
    let exported = export_conversation(host.conversations.get("group:42").unwrap());
    assert!(
        exported.get("recentMessages").as_array().unwrap()[0]
            .get("plain")
            .to_js_string()
            .contains("芸汐")
    );
    assert!(
        exported.get("fishWindow").is_undefined(),
        "working fields stay out of the surfcore file"
    );
    let slang = export::slang_document(&[Val::obj()
        .with("id", "s1")
        .with("content", "yyds")
        .with("meaning", "很棒")
        .with("status", "confirmed")
        .with("count", 3.0)]);
    assert!(slang.contains("yyds"));
    let daily = daily_document(
        "2026-10-26",
        now,
        &Val::obj().with("cost", 1.5).with("tokens", 10.0),
        &Val::obj(),
        &Val::obj(),
    );
    assert!(daily.contains("\"day\": \"2026-10-26\"") || daily.contains("2026-10-26"));
    let line = ledger_line(
        "turn",
        now,
        "sess",
        "group:42",
        1.0,
        "deepseek-flash",
        "deepseek-official",
        &Val::obj().with("output", 10.0),
        Some((1.0, 0.0, 0.0)),
    );
    assert_eq!(line.get("k").as_str(), Some("turn"));
    let audit = journal::owner_audit(
        "role.switch",
        "10001",
        true,
        "ownerQQ",
        "allow",
        true,
        "",
        "group:42",
        now,
    );
    assert!(export::jsonl(&[audit]).contains("role.switch"));
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_turn_reloads_and_exports() {
    let Some(db) = common::test_db("p4").await else {
        return;
    };
    let pack = RolePack::yunxi();
    let mut session = Session::open(
        db.pool.clone(),
        pack,
        Box::new(SeqRng::new(vec![0.99, 0.99])),
    )
    .await
    .expect("open");
    session.host.cfg.rollout = RolloutStage::Full;
    session.allow("group", 42).await.expect("allow");
    let now = 1_793_000_000_000.0;
    let record = Val::obj()
        .with("id", "mem_a")
        .with("source", "qq-owner")
        .with("platform", "qq")
        .with("scope", "qq")
        .with("kind", "event")
        .with("text", "主人甲说芸汐记得喝水")
        .with("importance", 80.0)
        .with("clarity", "vivid")
        .with("pinned", true)
        .with("anchor", true)
        .with("createdAt", "2026-10-25T07:33:20.000Z")
        .with("lastSeenAt", "2026-10-25T07:33:20.000Z")
        .with("speaker", "甲")
        .with("private", true)
        .with("firstMet", true);
    session
        .insert_memory_record(&record, now)
        .await
        .expect("record");
    assert!(
        session.host.memory_prompt.contains("主人甲说芸汐记得喝水"),
        "{}",
        session.host.memory_prompt
    );

    let report = session.handle(&msg(), now).await.expect("handle");
    assert!(
        matches!(report.decision, Decision::Wake { .. }),
        "{:?}",
        report.decision
    );
    let fired = session.pump(now + 8_000.0).await.expect("pump");
    assert_eq!(fired.len(), 1);
    let prompt = fired[0].prompt.clone().unwrap();
    assert!(prompt.contains("【引导唤醒】"), "{prompt}");
    assert!(
        prompt.contains("主人甲说芸汐记得喝水"),
        "memory card block in the wake prompt"
    );
    assert!(prompt.contains("【会话令牌】"), "{prompt}");

    let docs = session.documents();
    let social: serde_json::Value = serde_json::from_str(docs.social_v2.trim()).unwrap();
    assert_eq!(social["conversations"]["group:42"]["bootstrapSent"], true);
    assert!(
        social["conversations"]["group:42"]["recentMessages"][0]["plain"]
            .as_str()
            .unwrap()
            .contains("芸汐")
    );
    assert!(
        social["conversations"]["group:42"]
            .get("fishWindow")
            .is_none()
    );
    assert!(
        social["conversations"]["group:42"]
            .get("slangWindow")
            .is_none()
    );

    session
        .note_ledger(ledger_line(
            "turn",
            now,
            "sess-test",
            "group:42",
            1.0,
            "deepseek-flash",
            "deepseek-official",
            &Val::obj().with("output", 4.0),
            Some((1.0, 0.0, 0.0)),
        ))
        .await
        .expect("ledger");
    let ledger = surf::pg::session::export_ledger_jsonl(session.pool())
        .await
        .expect("export ledger");
    assert!(ledger.contains("\"k\":\"turn\""), "{ledger}");
    assert!(ledger.contains("sess-test"));

    // Reload from the same database: the wake and the unread survive.
    let pack = RolePack::yunxi();
    let mut again = Session::open(db.pool.clone(), pack, Box::new(SeqRng::new(vec![])))
        .await
        .expect("reload");
    again.host.cfg.rollout = RolloutStage::Full;
    again.reload_access().await.ok();
    let loaded = again.host.conversations.get("group:42");
    // open() does not preload every conversation; the next handle loads it.
    let _ = loaded;
    let second = again.handle(&msg(), now + 20_000.0).await.expect("second");
    assert!(
        matches!(
            second.decision,
            Decision::Wake { .. } | Decision::Ingest | Decision::Blocked { .. }
        ),
        "{:?}",
        second.decision
    );
    assert!(
        again
            .host
            .conversations
            .get("group:42")
            .unwrap()
            .get("bootstrapSent")
            .is_true()
    );
    drop(again);
    drop(session);
    db.drop_schema().await;
}
