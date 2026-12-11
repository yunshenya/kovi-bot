// SPDX-License-Identifier: GPL-3.0-only
//! Throwaway Postgres for surf integration tests.
//!
//! URL from `SURF_TEST_DATABASE_URL`, else `DATABASE_URL`. Without either the
//! Postgres half of a test prints a skip message and returns. Each call gets
//! its own fresh schema (dropped at the end by `TestDb::drop_schema`), so
//! tests never touch each other's rows or any pre-existing table. CI sets
//! `SURF_REQUIRE_DB=1` so a missing URL fails instead of silently skipping.
#![allow(dead_code)]

use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};

pub struct TestDb {
    pub pool: PgPool,
    pub schema: String,
    admin: PgPool,
}

pub fn database_url() -> Option<String> {
    std::env::var("SURF_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .ok()
        .filter(|u| !u.trim().is_empty())
}

static SEQ: AtomicU32 = AtomicU32::new(0);

pub async fn test_db(tag: &str) -> Option<TestDb> {
    let Some(url) = database_url() else {
        if std::env::var_os("SURF_REQUIRE_DB").is_some() {
            panic!("SURF_REQUIRE_DB is set but no SURF_TEST_DATABASE_URL / DATABASE_URL");
        }
        eprintln!(
            "SKIP {tag}: set SURF_TEST_DATABASE_URL or DATABASE_URL to run the Postgres half"
        );
        return None;
    };
    let schema = format!(
        "surf_test_{}_{}_{}",
        tag,
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    );
    let base = PgConnectOptions::from_str(&url).expect("database url");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(base.clone())
        .await
        .expect("connect test database");
    sqlx_core::query::query::<sqlx_postgres::Postgres>(AssertSqlSafe(format!(
        "CREATE SCHEMA {schema}"
    )))
    .execute(&admin)
    .await
    .expect("create schema");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(base.options([("search_path", schema.as_str())]))
        .await
        .expect("connect schema");
    Some(TestDb {
        pool,
        schema,
        admin,
    })
}

impl TestDb {
    pub async fn drop_schema(self) {
        self.pool.close().await;
        sqlx_core::query::query::<sqlx_postgres::Postgres>(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .expect("drop schema");
    }
}
