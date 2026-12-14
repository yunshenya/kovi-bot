// SPDX-License-Identifier: GPL-3.0-only
//! P4: a persisted inbound turn reloads, and the exporter's surfcore JSON
//! shapes match what the in-memory engine produced. Synthetic ids only.
mod common;

use surf::export;
use surf::inbound::{Host, HostCfg};
use surf::journal::{self, ledger_line};
use surf::js::Val;
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::rng::SeqRng;
use surf::rollout::RolloutStage;
use surf::runtime::{Decision, InboundMessage, Kind};
use surf::social::{export_conversation, export_social_v2, new_conversation};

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

    // 旧私聊记录没有会话归属，留在后台总卡；群唤醒仅能读到自己的记录。
    let local = Val::obj()
        .with("id", "mem_group_42")
        .with("source", "qq-group")
        .with("scope", "qq")
        .with("conversationKey", "group:42")
        .with("text", "乙说周六在群里讨论面包")
        .with("importance", 80.0)
        .with("clarity", "vivid")
        .with("pinned", true);
    session
        .insert_memory_record(&local, now)
        .await
        .expect("group record");
    assert!(session.host.memory_prompt.contains("主人甲说芸汐记得喝水"));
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
    assert!(prompt.contains("乙说周六在群里讨论面包"));
    assert!(!prompt.contains("主人甲说芸汐记得喝水"));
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

/// 2026-12-11 评审：重启后、后台水合之前，游戏事件对主人私聊跑了一个回合；
/// 会话不在内存里，回合落库走 `flush_key` 的 `/reset` 分支，把库里那一行和
/// 初始提示词一起删了。回合落库只能写、不能删。
///
/// 变异：把 `flush_agent` 的 `contains_key` 判断去掉（无条件 `flush_key`）⇒ 两条断言都红。
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_flush_never_deletes_a_conversation_it_has_not_loaded() {
    let Some(db) = common::test_db("p4_agent_flush").await else {
        return;
    };
    let now = 1_793_000_000_000.0;
    let key = "private:10001";

    let mut before = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.9])),
    )
    .await
    .expect("open");
    before.host.cfg.owner_qq = "10001".into();
    let mut stored = new_conversation(&before.host.pack);
    stored.set("lastIncomingAt", Val::Num(now - 60_000.0));
    before.host.conversations.insert(key.into(), stored);
    before.flush_conversation(key).await.expect("seed");
    sqlx_core::query::query::<sqlx_postgres::Postgres>(
        "INSERT INTO surf_initial_prompts (key, text) VALUES ($1, $2)",
    )
    .bind(key)
    .bind("主人私聊的初始提示词")
    .execute(&db.pool)
    .await
    .expect("seed initial prompt");
    drop(before);

    // 重启：会话表是空的，游戏事件回合结束就落库。
    let mut restarted = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.9])),
    )
    .await
    .expect("open");
    restarted.host.cfg.owner_qq = "10001".into();
    assert!(!restarted.host.conversations.contains_key(key));
    restarted.flush_agent(key).await.expect("agent flush");

    let conversations: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT count(*) FROM surf_conversations WHERE key = $1",
    )
    .bind(key)
    .fetch_one(&db.pool)
    .await
    .expect("count conversations");
    assert_eq!(conversations, 1, "回合落库不得删掉没载入的会话");
    let prompts: i64 = sqlx_core::query_scalar::query_scalar(
        "SELECT count(*) FROM surf_initial_prompts WHERE key = $1",
    )
    .bind(key)
    .fetch_one(&db.pool)
    .await
    .expect("count prompts");
    assert_eq!(prompts, 1, "回合落库不得删掉没载入会话的初始提示词");
    db.drop_schema().await;
}

/// 2026-11-06 线上：重启后 08:00 的早安在 host 里新建了空白私聊，回合结束
/// 一 flush，`surf_conversations.runtime` 里前一晚的记录就被覆盖了。
/// 后台 tick 必须先载入再规划。
///
/// 变异：把 `ensure_conversation_loaded` 改成「直接 new 一个空白」⇒ 第三段红。
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_does_not_overwrite_the_stored_private_conversation() {
    let Some(db) = common::test_db("p4_restart").await else {
        return;
    };
    let now = 1_793_000_000_000.0;
    let key = "private:10001";
    let slept_at = now - 8.0 * 60.0 * 60_000.0;

    // 上一个进程留下了前一晚的私聊。
    let mut before = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.9])),
    )
    .await
    .expect("open");
    before.host.cfg.owner_qq = "10001".into();
    let mut stored = new_conversation(&before.host.pack);
    stored.set("lastIncomingAt", Val::Num(slept_at));
    stored.set(
        "recentMessages",
        Val::Arr(vec![
            Val::obj()
                .with("sender", "主人")
                .with("plain", "今天怎么不让我早点睡了？")
                .with("text", "今天怎么不让我早点睡了？")
                .with("time", slept_at)
                .with("isOwner", true)
                .with("isSelf", false),
        ]),
    );
    before.host.conversations.insert(key.into(), stored);
    before.flush_conversation(key).await.expect("seed");
    drop(before);

    // 新进程（重启）：host 的会话表是空的，和线上 01:54 重启后一样。
    let mut restarted = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.9])),
    )
    .await
    .expect("open");
    restarted.host.cfg.owner_qq = "10001".into();
    assert!(!restarted.host.conversations.contains_key(key));

    restarted.hydrate_background_conversations(now).await;
    let loaded = restarted
        .host
        .conversations
        .get(key)
        .expect("后台 tick 必须把私聊先载入");
    assert_eq!(loaded.get("lastIncomingAt").to_number(), slept_at);
    assert_eq!(
        loaded
            .get("recentMessages")
            .as_array()
            .map(|messages| messages.len()),
        Some(1),
        "载入的必须是库里那条，不是空白状态"
    );

    // 早安回合结束会 flush；这一次不能把刚载入的会话写丢。
    restarted.flush_conversation(key).await.expect("flush");

    let mut after = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![0.9])),
    )
    .await
    .expect("open");
    assert!(after.ensure_conversation(key, now).await);
    let reloaded = after.host.conversations.get(key).expect("reloaded");
    assert_eq!(
        reloaded.get("recentMessages").as_array().unwrap()[0]
            .get("plain")
            .to_string_or_empty(),
        "今天怎么不让我早点睡了？"
    );
    assert_eq!(reloaded.get("lastIncomingAt").to_number(), slept_at);
    db.drop_schema().await;
}
