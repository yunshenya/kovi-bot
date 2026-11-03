// SPDX-License-Identifier: GPL-3.0-only
//! Postgres-backed [`MemoryCardStore`] (`surf_memory_files`).
//!
//! The engine trait is synchronous (it mirrors Node's `fs.*Sync`), so this is a
//! write-back cache: [`PgMemoryCardStore::load`] reads every file of a
//! character once, the engine runs against the cache, and
//! [`PgMemoryCardStore::flush`] writes changed/removed files in one
//! transaction. Spec §存储 取舍: "可用内存缓存+写回".

use std::collections::BTreeSet;

use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_postgres::{PgPool, Postgres};

use crate::store::memory::{InMemoryMemoryCardStore, MemoryCardStore};

pub struct PgMemoryCardStore {
    pool: PgPool,
    character_id: String,
    cache: InMemoryMemoryCardStore,
    dirty: BTreeSet<String>,
}

impl PgMemoryCardStore {
    /// Load all memory files of `character_id`.
    pub async fn load(pool: PgPool, character_id: &str) -> Result<Self, sqlx_core::Error> {
        let rows: Vec<(String, String)> = query_as::<Postgres, (String, String)>(
            "SELECT file, content FROM surf_memory_files WHERE character_id = $1",
        )
        .bind(character_id)
        .fetch_all(&pool)
        .await?;
        let mut cache = InMemoryMemoryCardStore::new();
        for (file, content) in rows {
            cache.write(&file, &content);
        }
        Ok(Self {
            pool,
            character_id: character_id.to_string(),
            cache,
            dirty: BTreeSet::new(),
        })
    }

    /// Files changed since the last flush.
    pub fn dirty_files(&self) -> impl Iterator<Item = &str> {
        self.dirty.iter().map(String::as_str)
    }

    /// Persist every changed file (upsert) or removed file (delete) atomically.
    pub async fn flush(&mut self) -> Result<(), sqlx_core::Error> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for file in &self.dirty {
            match self.cache.text(file) {
                Some(content) => {
                    query(
                        "INSERT INTO surf_memory_files (character_id, file, content)
                         VALUES ($1, $2, $3)
                         ON CONFLICT (character_id, file)
                         DO UPDATE SET content = EXCLUDED.content, updated_at = NOW()",
                    )
                    .bind(&self.character_id)
                    .bind(file)
                    .bind(content)
                    .execute(&mut *tx)
                    .await?;
                }
                None => {
                    query("DELETE FROM surf_memory_files WHERE character_id = $1 AND file = $2")
                        .bind(&self.character_id)
                        .bind(file)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
        tx.commit().await?;
        self.dirty.clear();
        Ok(())
    }
}

impl MemoryCardStore for PgMemoryCardStore {
    fn read(&self, file: &str) -> Option<String> {
        self.cache.read(file)
    }
    fn write(&mut self, file: &str, text: &str) {
        self.cache.write(file, text);
        self.dirty.insert(file.to_string());
    }
    fn append(&mut self, file: &str, text: &str) {
        self.cache.append(file, text);
        self.dirty.insert(file.to_string());
    }
    fn exists(&self, file: &str) -> bool {
        self.cache.exists(file)
    }
    fn size(&self, file: &str) -> Option<u64> {
        self.cache.size(file)
    }
    fn remove(&mut self, file: &str) {
        self.cache.remove(file);
        self.dirty.insert(file.to_string());
    }
    fn rename(&mut self, from: &str, to: &str) {
        if self.cache.exists(from) {
            self.cache.rename(from, to);
            self.dirty.insert(from.to_string());
            self.dirty.insert(to.to_string());
        }
    }
    fn read_from(&self, file: &str, start: u64) -> Option<String> {
        self.cache.read_from(file, start)
    }
}
