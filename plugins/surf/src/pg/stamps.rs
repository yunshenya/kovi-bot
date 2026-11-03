// SPDX-License-Identifier: GPL-3.0-only
//! `surf_documents` row `config-stamps`.

use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::types::Json;
use sqlx_postgres::PgPool;

use crate::config_stamps::StampBook;

pub async fn load_config_stamps(pool: &PgPool) -> Result<StampBook, sqlx_core::Error> {
    let row: Option<Json<serde_json::Value>> =
        query_scalar("SELECT value FROM surf_documents WHERE name = 'config-stamps'")
            .fetch_optional(pool)
            .await?;
    Ok(row
        .map(|Json(value)| StampBook::from_json(&value))
        .unwrap_or_default())
}

pub async fn store_config_stamps(pool: &PgPool, book: &StampBook) -> Result<(), sqlx_core::Error> {
    query(
        "INSERT INTO surf_documents (name, value) VALUES ('config-stamps', $1)
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()",
    )
    .bind(Json(book.to_json()))
    .execute(pool)
    .await?;
    Ok(())
}
