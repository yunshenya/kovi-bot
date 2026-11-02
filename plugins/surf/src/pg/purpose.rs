// SPDX-License-Identifier: GPL-3.0-only
//! Postgres-backed [`PurposeStateStore`] (`surf_purpose_state`, one JSONB row
//! per character). Same write-back shape as [`super::PgMemoryCardStore`].

use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::types::Json;
use sqlx_postgres::{PgPool, Postgres};

use crate::js::Val;
use crate::store::purpose::PurposeStateStore;

pub struct PgPurposeStateStore {
    pool: PgPool,
    character_id: String,
    state: Option<Val>,
    dirty: bool,
}

impl PgPurposeStateStore {
    pub async fn load(pool: PgPool, character_id: &str) -> Result<Self, sqlx_core::Error> {
        let state: Option<Json<serde_json::Value>> =
            query_scalar::<Postgres, Json<serde_json::Value>>(
                "SELECT state FROM surf_purpose_state WHERE character_id = $1",
            )
            .bind(character_id)
            .fetch_optional(&pool)
            .await?;
        Ok(Self {
            pool,
            character_id: character_id.to_string(),
            state: state.map(|Json(v)| Val::from_json(&v)),
            dirty: false,
        })
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub async fn flush(&mut self) -> Result<(), sqlx_core::Error> {
        let Some(state) = self.state.as_ref().filter(|_| self.dirty) else {
            return Ok(());
        };
        query(
            "INSERT INTO surf_purpose_state (character_id, state) VALUES ($1, $2)
             ON CONFLICT (character_id) DO UPDATE SET state = EXCLUDED.state, updated_at = NOW()",
        )
        .bind(&self.character_id)
        .bind(Json(state.to_json()))
        .execute(&self.pool)
        .await?;
        self.dirty = false;
        Ok(())
    }
}

impl PurposeStateStore for PgPurposeStateStore {
    fn load(&self) -> Option<Val> {
        self.state.clone()
    }
    fn save(&mut self, state: &Val) {
        self.state = Some(state.clone());
        self.dirty = true;
    }
}
