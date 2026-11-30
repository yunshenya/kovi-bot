// SPDX-License-Identifier: GPL-3.0-only
//! Postgres persistence for surf (P3).
//!
//! Schema lives in `plugins/surf/migrations/*.sql` and is applied with sqlx's
//! versioned migrator (`_sqlx_migrations`), never with ad-hoc
//! `CREATE TABLE IF NOT EXISTS`. The SQL files are embedded at compile time so
//! the bot binary and the migration CLI need no files at runtime; a test pins
//! that every file in the directory is embedded.

pub mod memory;
pub mod memory_deep;
pub mod plan;
pub mod session;
pub mod spark;
pub mod stamps;

use std::borrow::Cow;

use sqlx_core::migrate::{Migration, MigrationType, Migrator};
use sqlx_postgres::{PgPool, PgPoolOptions};

pub use memory::PgMemoryCardStore;

/// `(version, description, sql)` for every surf migration, in order.
pub const MIGRATIONS: &[(i64, &str, &str)] = &[
    (
        20261103000001,
        "surf initial",
        include_str!("../migrations/20261103000001_surf_initial.sql"),
    ),
    (
        20261103000002,
        "surf slang candidate",
        include_str!("../migrations/20261103000002_surf_slang_candidate.sql"),
    ),
    (
        20261103000003,
        "surf audit sends",
        include_str!("../migrations/20261103000003_surf_audit_sends.sql"),
    ),
    (
        20261105000001,
        "surf deep memory",
        include_str!("../migrations/20261105000001_surf_deep_memory.sql"),
    ),
    (
        20261105000002,
        "surf memory archive",
        include_str!("../migrations/20261105000002_surf_memory_archive.sql"),
    ),
    (
        20261105000003,
        "surf archive record id",
        include_str!("../migrations/20261105000003_surf_archive_record_id.sql"),
    ),
    (
        20261124000001,
        "surf spark runtime",
        include_str!("../migrations/20261124000001_surf_spark_runtime.sql"),
    ),
    (
        20261124000002,
        "surf task overrides",
        include_str!("../migrations/20261124000002_surf_task_overrides.sql"),
    ),
    (
        20261124000003,
        "surf task overrides pause",
        include_str!("../migrations/20261124000003_surf_task_overrides_pause.sql"),
    ),
    (
        20261125000001,
        "surf plans",
        include_str!("../migrations/20261125000001_surf_plans.sql"),
    ),
    (
        20261130000001,
        "surf block list",
        include_str!("../migrations/20261130000001_surf_block_list.sql"),
    ),
];

/// The sqlx migrator for surf's own tables.
pub fn migrator() -> Migrator {
    Migrator {
        migrations: Cow::Owned(
            MIGRATIONS
                .iter()
                .map(|(version, description, sql)| {
                    Migration::new(
                        *version,
                        Cow::Borrowed(*description),
                        MigrationType::Simple,
                        Cow::Borrowed(*sql),
                        false,
                    )
                })
                .collect(),
        ),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    }
}

/// Apply all pending surf migrations.
pub async fn migrate(pool: &PgPool) -> Result<(), sqlx_core::migrate::MigrateError> {
    migrator().run(pool).await
}

/// Connect with a small pool (surf's access pattern is a few round trips per wake).
pub async fn connect(url: &str) -> Result<PgPool, sqlx_core::Error> {
    PgPoolOptions::new().max_connections(4).connect(url).await
}

#[cfg(test)]
mod tests {
    use super::MIGRATIONS;

    #[test]
    fn every_migration_file_is_embedded_in_order() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .expect("migrations dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".sql"))
            .collect();
        files.sort();
        assert_eq!(files.len(), MIGRATIONS.len(), "embed every migration file");
        let mut last = 0;
        for (file, (version, _, sql)) in files.iter().zip(MIGRATIONS) {
            assert!(
                file.starts_with(&format!("{version}_")),
                "{file} vs {version}"
            );
            let on_disk = std::fs::read_to_string(format!("{dir}/{file}")).expect("read");
            assert_eq!(&on_disk, sql);
            assert!(*version > last);
            last = *version;
        }
    }
}
