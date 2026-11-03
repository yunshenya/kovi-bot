// SPDX-License-Identifier: GPL-3.0-only
//! The same store contract run against the in-memory and Postgres impls.
mod common;

use surf::js::Val;
use surf::pg::{self, PgMemoryCardStore, PgPurposeStateStore};
use surf::purpose_engine::create_purpose_state;
use surf::store::memory::{FILE_CARD, FILE_INBOX, InMemoryMemoryCardStore, MemoryCardStore};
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
