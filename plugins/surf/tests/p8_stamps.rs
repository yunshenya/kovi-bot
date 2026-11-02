// SPDX-License-Identifier: GPL-3.0-only
//! P8 config stamps. Synthetic files only; Postgres is optional.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};

use surf::config_stamps::{self, Reconcile, StampBook};
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::rng::SeqRng;

static NAMES: AtomicU32 = AtomicU32::new(1);

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        NAMES.fetch_add(1, Ordering::SeqCst)
    )
}

#[test]
fn stamp_order_is_size_then_mtime_and_missing_sides_are_not_stale() {
    assert_eq!(config_stamps::format_stamp(4, 100), "4:100");
    assert!(!config_stamps::is_stale("", "4:100"));
    assert!(!config_stamps::is_stale("4:100", ""));
    assert!(!config_stamps::is_stale("4:100", "4:100"));
    assert!(config_stamps::is_stale("4:100", "4:101"));
    assert!(config_stamps::is_stale("4:100", "5:100"));
    let missing = std::env::temp_dir().join(unique("surf-missing"));
    assert_eq!(config_stamps::file_stamp(&missing), "");
}

#[test]
fn a_file_edit_blocks_the_in_memory_save() {
    let dir = std::env::temp_dir().join(unique("surf-stamp"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bot.conf.toml");
    std::fs::write(&path, b"v1").unwrap();
    let name = unique("cfg");
    config_stamps::adopt_named(&name, &path);
    let adopted = config_stamps::file_stamp(&path);
    assert!(adopted.starts_with("2:"), "{adopted}");

    std::fs::write(&path, b"from-file").unwrap();
    let err = config_stamps::ensure_current(&name, &path).unwrap_err();
    assert!(err.contains("CONFIG_STALE"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), b"from-file");

    let mut base = StampBook::default();
    base.insert(name.as_str(), adopted);
    let mut disk = StampBook::default();
    disk.capture(&name, &path);
    let stale = config_stamps::guard_memory_save(&base, &disk).unwrap_err();
    assert_eq!(stale, vec![name.clone()]);

    config_stamps::adopt_named(&name, &path);
    config_stamps::ensure_current(&name, &path).unwrap();
    std::fs::write(&path, b"from-memory").unwrap();
    config_stamps::adopt_named(&name, &path);
    assert_eq!(std::fs::read(&path).unwrap(), b"from-memory");

    config_stamps::forget(&name);
    assert!(config_stamps::ensure_current(&name, &path).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reconcile_keeps_a_newer_file_and_adopts_a_reload() {
    let mut memory = StampBook::default();
    memory.insert("bot.conf.toml", "4:100");
    let mut disk = StampBook::default();
    disk.insert("bot.conf.toml", "9:200");
    let stored = memory.clone();
    assert_eq!(
        config_stamps::reconcile(&memory, &disk, &stored),
        Reconcile::FileEdited {
            stale: vec!["bot.conf.toml".into()]
        }
    );

    let reloaded = disk.clone();
    assert_eq!(
        config_stamps::reconcile(&reloaded, &disk, &stored),
        Reconcile::PersistDisk
    );
    assert_eq!(
        config_stamps::reconcile(&reloaded, &disk, &disk),
        Reconcile::InSync
    );
    assert_eq!(
        config_stamps::reconcile(&StampBook::default(), &disk, &StampBook::default()),
        Reconcile::PersistDisk
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn config_stamp_document_round_trips_and_a_conflict_is_not_stored() {
    let Some(db) = common::test_db("p8stamp").await else {
        return;
    };
    surf::pg::migrate(&db.pool).await.expect("migrate");
    let pack = RolePack::yunxi();
    let session = Session::open(db.pool.clone(), pack, Box::new(SeqRng::new(vec![])))
        .await
        .expect("open");
    let mut disk = StampBook::default();
    disk.insert("bot.conf.toml", "4:100");
    let adopted = disk.clone();
    assert_eq!(
        session
            .reconcile_config_stamps(&adopted, &disk)
            .await
            .expect("persist"),
        Reconcile::PersistDisk
    );
    assert_eq!(
        session
            .reconcile_config_stamps(&adopted, &disk)
            .await
            .expect("sync"),
        Reconcile::InSync
    );

    let mut moved = disk.clone();
    moved.insert("bot.conf.toml", "9:200");
    assert_eq!(
        session
            .reconcile_config_stamps(&adopted, &moved)
            .await
            .expect("conflict"),
        Reconcile::FileEdited {
            stale: vec!["bot.conf.toml".into()]
        }
    );
    let mut still = StampBook::default();
    still.insert("bot.conf.toml", "4:100");
    assert_eq!(
        session
            .reconcile_config_stamps(&still, &still)
            .await
            .expect("unchanged"),
        Reconcile::InSync
    );
    drop(session);
    db.drop_schema().await;
}
