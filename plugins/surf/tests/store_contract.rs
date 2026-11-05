// SPDX-License-Identifier: GPL-3.0-only
//! The same store contract run against the in-memory and Postgres impls.
mod common;

use surf::js::Val;
use surf::pg::{self, PgMemoryCardStore, PgPurposeStateStore};
use surf::purpose_engine::create_purpose_state;
use surf::store::memory::{
    ArchiveSection, ArchivedLine, FILE_CARD, FILE_FULL_JSONL, FILE_INBOX, InMemoryMemoryCardStore,
    MemoryCardStore,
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
    };
    let second = ArchivedLine {
        line: "{\"id\":\"m2\",\"text\":\"主人的记号\",\"tags\":[\"owner\"]}".to_string(),
        chars: 5,
        section: ArchiveSection::Owner,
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
    };
    let second = ArchivedLine {
        line: "{\"id\":\"m2\",\"text\":\"主人的记号\"}".to_string(),
        chars: 5,
        section: ArchiveSection::Owner,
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
