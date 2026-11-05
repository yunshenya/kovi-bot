// SPDX-License-Identifier: GPL-3.0-only
//! The same store contract run against the in-memory and Postgres impls.
mod common;

use surf::js::Val;
use surf::pg::{self, PgMemoryCardStore, PgPurposeStateStore};
use surf::purpose_engine::create_purpose_state;
use surf::store::memory::{
    ArchiveSection, ArchivedLine, FILE_CARD, FILE_FULL_JSONL, FILE_FULL_STATS, FILE_INBOX,
    InMemoryMemoryCardStore, MemoryCardStore,
};
use surf::store::purpose::{InMemoryPurposeStateStore, PurposeStateStore};

/// Behaviour every [`MemoryCardStore`] must share (mirrors Node `fs` semantics).
fn memory_contract(store: &mut dyn MemoryCardStore) {
    assert_eq!(store.read(FILE_CARD), None);
    assert!(!store.exists(FILE_CARD));
    assert_eq!(store.size(FILE_CARD), None);
    assert_eq!(store.read_from(FILE_CARD, 0), None);

    store.write(FILE_CARD, "{\"version\":1}");
    assert!(store.exists(FILE_CARD));
    assert_eq!(store.read(FILE_CARD).as_deref(), Some("{\"version\":1}"));
    store.write(FILE_CARD, "{\"version\":2,\"text\":\"小鲸鱼\"}");
    assert_eq!(
        store.read(FILE_CARD).as_deref(),
        Some("{\"version\":2,\"text\":\"小鲸鱼\"}")
    );
    // size is bytes, not chars.
    assert_eq!(
        store.size(FILE_CARD),
        Some("{\"version\":2,\"text\":\"小鲸鱼\"}".len() as u64)
    );

    store.append(FILE_INBOX, "{\"a\":1}\n");
    store.append(FILE_INBOX, "{\"b\":\"二\"}\n");
    assert_eq!(
        store.read(FILE_INBOX).as_deref(),
        Some("{\"a\":1}\n{\"b\":\"二\"}\n")
    );
    assert_eq!(
        store.read_from(FILE_INBOX, 8).as_deref(),
        Some("{\"b\":\"二\"}\n")
    );
    assert_eq!(store.read_from(FILE_INBOX, 10_000).as_deref(), Some(""));

    store.rename(FILE_INBOX, "memory-inbox.jsonl.1");
    assert!(!store.exists(FILE_INBOX));
    assert!(store.exists("memory-inbox.jsonl.1"));
    store.rename("missing", "other");
    assert!(!store.exists("other"));

    store.remove("memory-inbox.jsonl.1");
    assert!(!store.exists("memory-inbox.jsonl.1"));
    store.write("memory-card.md", "");
    assert!(store.exists("memory-card.md"));
    assert_eq!(store.size("memory-card.md"), Some(0));

    // 归档是 append-only 的：只追加的行不能把已写过的内容挤掉，
    // size 要按字节累计，`read_from` 要能按偏移切片。
    store.write(FILE_FULL_JSONL, "");
    assert!(store.exists(FILE_FULL_JSONL));
    assert_eq!(store.size(FILE_FULL_JSONL), Some(0));

    let first = ArchivedLine {
        line: "{\"id\":\"m1\",\"text\":\"小鲸鱼\",\"platform\":\"qq\"}".to_string(),
        chars: 3,
        section: ArchiveSection::Qq,
        record_id: "m1".to_string(),
    };
    let second = ArchivedLine {
        line: "{\"id\":\"m2\",\"text\":\"主人的记号\",\"tags\":[\"owner\"]}".to_string(),
        chars: 5,
        section: ArchiveSection::Owner,
        record_id: "m2".to_string(),
    };
    store.append_archive(FILE_FULL_JSONL, std::slice::from_ref(&first));
    store.append_archive(FILE_FULL_JSONL, std::slice::from_ref(&second));
    let expected = format!("{}\n{}\n", first.line, second.line);
    assert_eq!(
        store.read(FILE_FULL_JSONL).as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(store.size(FILE_FULL_JSONL), Some(expected.len() as u64));
    assert_eq!(
        store.read_from(FILE_FULL_JSONL, 0).as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(
        store.read_from(FILE_FULL_JSONL, u64::MAX).as_deref(),
        Some("")
    );
    // 行表实现另外记着累计量；内存实现退回读全文再统计（不覆盖这里）。
    if let Some(totals) = store.archive_totals(FILE_FULL_JSONL) {
        assert_eq!(totals.records, 2);
        assert_eq!(totals.bytes, expected.len() as u64);
        assert_eq!(totals.chars, 3 + 5);
        assert_eq!(totals.counts[ArchiveSection::Qq.index()], 1);
        assert_eq!(totals.counts[ArchiveSection::Owner.index()], 1);
    }
}

fn snapshot(store: &dyn MemoryCardStore) -> Vec<(String, Option<String>)> {
    [
        FILE_CARD,
        FILE_INBOX,
        "memory-inbox.jsonl.1",
        "memory-card.md",
        "other",
    ]
    .iter()
    .map(|f| (f.to_string(), store.read(f)))
    .collect()
}

fn purpose_contract(store: &mut dyn PurposeStateStore) {
    assert!(store.load().is_none());
    let mut state = create_purpose_state(1_793_000_000_000.0);
    state.set("countToday", Val::Num(3.0));
    store.save(&state);
    assert_eq!(
        store.load().expect("saved").get("countToday").to_number(),
        3.0
    );
    state.set("countToday", Val::Num(4.0));
    store.save(&state);
    assert_eq!(store.load().expect("saved").to_json(), state.to_json());
}

#[test]
fn memory_contract_in_memory() {
    memory_contract(&mut InMemoryMemoryCardStore::new());
}

#[test]
fn purpose_contract_in_memory() {
    purpose_contract(&mut InMemoryPurposeStateStore::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_contract_postgres() {
    let Some(db) = common::test_db("memory").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    // Migrations are idempotent.
    pg::migrate(&db.pool).await.expect("migrate twice");

    let mut reference = InMemoryMemoryCardStore::new();
    memory_contract(&mut reference);

    let mut store = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("load");
    memory_contract(&mut store);
    store.flush().await.expect("flush");
    assert_eq!(store.dirty_files().count(), 0);

    // Persisted state equals the in-memory reference after a reload, and is
    // scoped per character.
    let reloaded = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("reload");
    assert_eq!(snapshot(&reloaded), snapshot(&reference));
    let other = PgMemoryCardStore::load(db.pool.clone(), "someone-else")
        .await
        .expect("other");
    assert!(!other.exists(FILE_CARD));

    // Removal is persisted too.
    let mut again = reloaded;
    again.remove(FILE_CARD);
    again.flush().await.expect("flush remove");
    let after = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("reload");
    assert!(!after.exists(FILE_CARD));
    drop(after);
    db.drop_schema().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn purpose_contract_postgres() {
    let Some(db) = common::test_db("purpose").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    let mut store = PgPurposeStateStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("load");
    purpose_contract(&mut store);
    assert!(store.is_dirty());
    let expected = store.load().expect("state").to_json();
    store.flush().await.expect("flush");
    let reloaded = PgPurposeStateStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("reload");
    assert_eq!(reloaded.load().expect("persisted").to_json(), expected);
    drop((store, reloaded));
    db.drop_schema().await;
}

/// 归档跨进程的语义：`end_offset` 必须接着往下走，重启后从旧 size 处读到的
/// 正好是新追加的那一行（不是重写、也不是从 0 重来）。
#[tokio::test(flavor = "multi_thread")]
async fn archive_appends_continue_after_a_reload() {
    let Some(db) = common::test_db("archive_round_trip").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    let mut store = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("load");
    store.write(FILE_FULL_JSONL, "");
    let first = ArchivedLine {
        line: "{\"id\":\"m1\",\"text\":\"小鲸鱼\"}".to_string(),
        chars: 3,
        section: ArchiveSection::Qq,
        record_id: "m1".to_string(),
    };
    let second = ArchivedLine {
        line: "{\"id\":\"m2\",\"text\":\"主人的记号\"}".to_string(),
        chars: 5,
        section: ArchiveSection::Owner,
        record_id: "m2".to_string(),
    };
    store.append_archive(FILE_FULL_JSONL, &[first.clone(), second]);
    let size_before = store.size(FILE_FULL_JSONL).expect("size");
    store.flush().await.expect("flush");

    let mut reloaded = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("reload");
    assert_eq!(reloaded.size(FILE_FULL_JSONL), Some(size_before));
    let totals = reloaded
        .archive_totals(FILE_FULL_JSONL)
        .expect("totals survive reload");
    assert_eq!(totals.records, 2);
    assert_eq!(totals.bytes, size_before);
    assert_eq!(totals.chars, 3 + 5);
    assert_eq!(totals.counts[ArchiveSection::Owner.index()], 1);

    let third = ArchivedLine {
        line: "{\"id\":\"m3\",\"text\":\"接着写\"}".to_string(),
        chars: 3,
        section: ArchiveSection::Qq,
        record_id: "m3".to_string(),
    };
    reloaded.append_archive(FILE_FULL_JSONL, std::slice::from_ref(&third));
    reloaded.flush().await.expect("flush again");

    let mut after = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("reload after append");
    assert_eq!(
        after.read_from(FILE_FULL_JSONL, size_before).as_deref(),
        Some(format!("{}\n", third.line).as_str()),
        "旧 size 处读到的必须正好是新增的那一行"
    );
    assert_eq!(
        after.archive_totals(FILE_FULL_JSONL).map(|t| t.records),
        Some(3)
    );

    // 删掉之后连存在标记一起消失：重启不能把档案复活。
    after.remove(FILE_FULL_JSONL);
    after.flush().await.expect("flush remove");
    let gone = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("reload after remove");
    assert!(!gone.exists(FILE_FULL_JSONL));
    assert_eq!(gone.size(FILE_FULL_JSONL), None);
    assert!(gone.archive_totals(FILE_FULL_JSONL).is_none());
    drop((store, after, reloaded, gone));
    db.drop_schema().await;
}

/// 旧的整列档案只在第一次 `load` 时拆成行，拆完把整列删掉；再 load 一次
/// 不会重复拆（否则档案会被复制成两份）。
#[tokio::test(flavor = "multi_thread")]
async fn legacy_blob_is_split_into_rows_exactly_once() {
    let Some(db) = common::test_db("archive_migrate").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    let content = "{\"text\":\"a\",\"platform\":\"qq\"}\n{\"text\":\"bb\",\"tags\":[\"owner\"]}\n";
    sqlx_core::query::query::<sqlx_postgres::Postgres>(
        "INSERT INTO surf_memory_files (character_id, file, content) VALUES ($1, $2, $3)",
    )
    .bind("xiaojingyu")
    .bind(FILE_FULL_JSONL)
    .bind(content)
    .execute(&db.pool)
    .await
    .expect("seed legacy blob");

    let store = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("load");
    assert!(store.exists(FILE_FULL_JSONL));
    assert_eq!(store.size(FILE_FULL_JSONL), Some(content.len() as u64));
    let totals = store.archive_totals(FILE_FULL_JSONL).expect("totals");
    assert_eq!(totals.records, 2);
    assert_eq!(totals.chars, 1 + 2);
    assert_eq!(totals.counts[ArchiveSection::Qq.index()], 1);
    assert_eq!(totals.counts[ArchiveSection::Owner.index()], 1);
    assert_eq!(store.read(FILE_FULL_JSONL).as_deref(), Some(content));

    let reloaded = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("reload");
    assert_eq!(
        reloaded.archive_totals(FILE_FULL_JSONL).map(|t| t.records),
        Some(2),
        "迁移必须幂等"
    );
    let left: i64 = sqlx_core::query_scalar::query_scalar::<sqlx_postgres::Postgres, i64>(
        "SELECT COUNT(*)::bigint FROM surf_memory_files WHERE character_id = $1 AND file = $2",
    )
    .bind("xiaojingyu")
    .bind(FILE_FULL_JSONL)
    .fetch_one(&db.pool)
    .await
    .expect("count");
    assert_eq!(left, 0, "旧的整列应已删除");
    drop((store, reloaded));
    db.drop_schema().await;
}

/// 历史行补 `record_id` 时按 id 去重，并**重排 `end_offset`**。
///
/// 直接 DELETE 会留下空洞：`size` 仍按最大偏移算、`read_from` 也会按旧偏移
/// 切片，两者都会和内容对不上。这条测试盯的就是「删完以后偏移还是连续的」。
#[tokio::test(flavor = "multi_thread")]
async fn repair_dedupes_historical_rows_and_renumbers_offsets() {
    let Some(db) = common::test_db("archive_repair").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    let first = "{\"id\":\"m1\",\"text\":\"a\"}";
    let second = "{\"id\":\"m2\",\"text\":\"bb\"}";
    let duplicate = "{\"id\":\"m1\",\"text\":\"a\"}";

    // 模拟升级前的历史行：record_id 为 NULL，且同一个 id 出现两次。
    let mut offset = 0i64;
    for (index, line) in [first, second, duplicate].iter().enumerate() {
        offset += line.len() as i64 + 1;
        sqlx_core::query::query::<sqlx_postgres::Postgres>(
            "INSERT INTO surf_memory_archive
                 (character_id, file, seq, end_offset, chars, section, line)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind("xiaojingyu")
        .bind(FILE_FULL_JSONL)
        .bind(index as i64 + 1)
        .bind(offset)
        .bind(1i32)
        .bind("qq")
        .bind(*line)
        .execute(&db.pool)
        .await
        .expect("seed historical row");
    }
    sqlx_core::query::query::<sqlx_postgres::Postgres>(
        "INSERT INTO surf_memory_files (character_id, file, content) VALUES ($1, $2, $3)",
    )
    .bind("xiaojingyu")
    .bind(FILE_FULL_STATS)
    .bind("{}")
    .execute(&db.pool)
    .await
    .expect("seed stale stats");

    let store = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("load repairs");
    let totals = store.archive_totals(FILE_FULL_JSONL).expect("totals");
    assert_eq!(totals.records, 2, "重复 id 只留一行");
    let kept = format!("{first}\n{second}\n");
    assert_eq!(totals.bytes, kept.len() as u64, "偏移必须重排成连续字节");
    assert_eq!(
        store.read(FILE_FULL_JSONL).as_deref(),
        Some(kept.as_str()),
        "重排后内容必须还是那两行"
    );

    let stats_left: i64 = sqlx_core::query_scalar::query_scalar::<sqlx_postgres::Postgres, i64>(
        "SELECT COUNT(*)::bigint FROM surf_memory_files WHERE character_id = $1 AND file = $2",
    )
    .bind("xiaojingyu")
    .bind(FILE_FULL_STATS)
    .fetch_one(&db.pool)
    .await
    .expect("count stats");
    assert_eq!(stats_left, 0, "旧的统计文件要作废，交给累计量重建");

    // 修复过一次之后不再重搬（record_id 已补齐）。
    let again = PgMemoryCardStore::load(db.pool.clone(), "xiaojingyu")
        .await
        .expect("second load");
    assert_eq!(
        again.archive_totals(FILE_FULL_JSONL).map(|t| t.records),
        Some(2)
    );
    drop((store, again));
    db.drop_schema().await;
}

/// 端到端：打开会话时，已经进过档的记录必须在折叠前被补上标记。
///
/// 这条盯的是接线——`stamp_archived` 写好了但 `Session::open` 忘了调，单元
/// 测试全绿、线上照样每次重启把整张卡重新归档一遍。
#[tokio::test(flavor = "multi_thread")]
async fn opening_a_session_stamps_records_already_in_the_archive() {
    use surf::persona::RolePack;
    use surf::pg::session::Session;
    use surf::rng::SeqRng;

    let Some(db) = common::test_db("archive_stamp").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    let character = RolePack::yunxi().id.clone();
    let text = "已经进过档的一条";

    let record = serde_json::json!({
        "id": "kovi_a",
        "text": text,
        "platform": "qq",
        "scope": "qq",
        "kind": "event",
        "createdAt": "2026-11-01T00:00:00.000Z",
    });
    sqlx_core::query::query::<sqlx_postgres::Postgres>(
        "INSERT INTO surf_memory_records
             (character_id, id, scope, text, importance, clarity, created_at, record, origin)
         VALUES ($1, $2, 'qq', $3, 50, 'vivid', NOW(), $4, 'surf')",
    )
    .bind(&character)
    .bind("kovi_a")
    .bind(text)
    .bind(sqlx_core::types::Json(&record))
    .execute(&db.pool)
    .await
    .expect("seed record");

    let line = format!("{{\"id\":\"kovi_a\",\"text\":\"{text}\",\"platform\":\"qq\"}}");
    sqlx_core::query::query::<sqlx_postgres::Postgres>(
        "INSERT INTO surf_memory_archive
             (character_id, file, seq, end_offset, chars, section, line, record_id)
         VALUES ($1, $2, 1, $3, $4, 'qq', $5, 'kovi_a')",
    )
    .bind(&character)
    .bind(FILE_FULL_JSONL)
    .bind(line.len() as i64 + 1)
    .bind(text.chars().count() as i32)
    .bind(&line)
    .execute(&db.pool)
    .await
    .expect("seed archive row");

    let session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![])),
    )
    .await
    .expect("open");
    drop(session);

    let card: String = sqlx_core::query_scalar::query_scalar::<sqlx_postgres::Postgres, String>(
        "SELECT content FROM surf_memory_files WHERE character_id = $1 AND file = 'memory-card.json'",
    )
    .bind(&character)
    .fetch_one(&db.pool)
    .await
    .expect("card written");
    let parsed: serde_json::Value = serde_json::from_str(&card).expect("card json");
    let entry = parsed["records"]
        .as_array()
        .expect("records")
        .iter()
        .find(|r| r["id"] == "kovi_a")
        .expect("record folded into the card");
    assert!(
        !entry["fullArchivedAt"].as_str().unwrap_or("").is_empty(),
        "已归档记录折叠前必须带上标记，否则下次维护会重新归档"
    );
    db.drop_schema().await;
}

/// 端到端：记录表里从没进过档的记录，打开会话时要补进档案。
///
/// 全量档案原先只跟着卡片走，卡片按 `maxRecords` 截断，没进过卡片的记录永远
/// 归档不到（线上 9,180 条只归档了 4,611 条）。这条盯的是那条补齐路径。
#[tokio::test(flavor = "multi_thread")]
async fn opening_a_session_backfills_records_that_never_reached_the_card() {
    use surf::persona::RolePack;
    use surf::pg::session::Session;
    use surf::rng::SeqRng;

    let Some(db) = common::test_db("archive_backfill").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    let character = RolePack::yunxi().id.clone();

    for (id, text) in [("kovi_done", "已归档的"), ("kovi_new", "没归档的")] {
        let record = serde_json::json!({
            "id": id,
            "text": text,
            "platform": "qq",
            "scope": "qq",
            "kind": "event",
            "createdAt": "2026-11-01T00:00:00.000Z",
        });
        sqlx_core::query::query::<sqlx_postgres::Postgres>(
            "INSERT INTO surf_memory_records
                 (character_id, id, scope, text, importance, clarity, created_at, record, origin)
             VALUES ($1, $2, 'qq', $3, 50, 'vivid', NOW(), $4, 'surf')",
        )
        .bind(&character)
        .bind(id)
        .bind(text)
        .bind(sqlx_core::types::Json(&record))
        .execute(&db.pool)
        .await
        .expect("seed record");
    }

    let line = "{\"id\":\"kovi_done\",\"text\":\"已归档的\",\"platform\":\"qq\"}";
    sqlx_core::query::query::<sqlx_postgres::Postgres>(
        "INSERT INTO surf_memory_archive
             (character_id, file, seq, end_offset, chars, section, line, record_id)
         VALUES ($1, $2, 1, $3, 5, 'qq', $4, 'kovi_done')",
    )
    .bind(&character)
    .bind(FILE_FULL_JSONL)
    .bind(line.len() as i64 + 1)
    .bind(line)
    .execute(&db.pool)
    .await
    .expect("seed archive row");

    let session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![])),
    )
    .await
    .expect("open");
    drop(session);

    let ids: Vec<String> = sqlx_core::query_as::query_as::<sqlx_postgres::Postgres, (String,)>(
        "SELECT record_id FROM surf_memory_archive WHERE character_id = $1 ORDER BY record_id",
    )
    .bind(&character)
    .fetch_all(&db.pool)
    .await
    .expect("archive ids")
    .into_iter()
    .map(|(id,)| id)
    .collect();
    assert_eq!(
        ids,
        vec!["kovi_done".to_string(), "kovi_new".to_string()],
        "记录表里没进过档的那条必须补进来，已有的不能重复写"
    );

    let stats_left: i64 = sqlx_core::query_scalar::query_scalar::<sqlx_postgres::Postgres, i64>(
        "SELECT COUNT(*)::bigint FROM surf_memory_files WHERE character_id = $1 AND file = $2",
    )
    .bind(&character)
    .bind(FILE_FULL_STATS)
    .fetch_one(&db.pool)
    .await
    .expect("count stats");
    assert_eq!(stats_left, 0, "补写后统计文件作废，交给累计量重建");
    db.drop_schema().await;
}

/// 主人的私聊记录只有 `owner_related` 这一列知道「这是主人」；记录 JSON 里没有
/// owner 标签。不把它并进 tags，卡片的「和主人」分区永远是空的，淘汰时也不会
/// 豁免——线上 27 条主人记录就是这样一条都没露面。
#[tokio::test(flavor = "multi_thread")]
async fn owner_related_records_reach_the_owner_section() {
    use surf::persona::RolePack;
    use surf::pg::session::Session;
    use surf::rng::SeqRng;

    let Some(db) = common::test_db("owner_tag").await else {
        return;
    };
    pg::migrate(&db.pool).await.expect("migrate");
    let character = RolePack::yunxi().id.clone();
    let text = "主人说他明天要出差";
    let record = serde_json::json!({
        "id": "kovi_owner",
        "text": text,
        "platform": "qq",
        "scope": "qq",
        "kind": "event",
        "createdAt": "2026-11-01T00:00:00.000Z",
    });
    sqlx_core::query::query::<sqlx_postgres::Postgres>(
        "INSERT INTO surf_memory_records
             (character_id, id, scope, text, importance, clarity, owner_related, created_at, record, origin)
         VALUES ($1, 'kovi_owner', 'qq', $2, 50, 'vivid', true, NOW(), $3, 'surf')",
    )
    .bind(&character)
    .bind(text)
    .bind(sqlx_core::types::Json(&record))
    .execute(&db.pool)
    .await
    .expect("seed owner record");

    let session = Session::open(
        db.pool.clone(),
        RolePack::yunxi(),
        Box::new(SeqRng::new(vec![])),
    )
    .await
    .expect("open");
    drop(session);

    let card: String = sqlx_core::query_scalar::query_scalar::<sqlx_postgres::Postgres, String>(
        "SELECT content FROM surf_memory_files WHERE character_id = $1 AND file = 'memory-card.json'",
    )
    .bind(&character)
    .fetch_one(&db.pool)
    .await
    .expect("card written");
    let parsed: serde_json::Value = serde_json::from_str(&card).expect("card json");
    let entry = parsed["records"]
        .as_array()
        .expect("records")
        .iter()
        .find(|r| r["text"] == text)
        .expect("owner record folded into the card");
    let tagged = entry["tags"]
        .as_array()
        .expect("tags")
        .iter()
        .any(|tag| tag == "owner");
    assert!(tagged, "主人记录必须带上 owner 标签：{entry}");
    db.drop_schema().await;
}
