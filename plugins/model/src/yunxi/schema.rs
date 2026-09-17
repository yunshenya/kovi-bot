use sqlx_core::query::query;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::Postgres;

/// Serialize additive Yunxi DDL across processes and test threads.
///
/// PostgreSQL's `CREATE TABLE IF NOT EXISTS` is not race-free when two
/// sessions create the same relation for the first time. A transaction-scoped
/// advisory lock keeps every schema initializer behind one database-local
/// migration gate without leaving a session lock behind on error.
pub(super) async fn lock(transaction: &mut Transaction<'_, Postgres>) -> anyhow::Result<()> {
    query("SELECT pg_advisory_xact_lock(hashtext('kovi-bot'), hashtext('yunxi-schema-v1'))")
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

/// Serialize world-snapshot rewrites against world data erasure.
///
/// `save_world` rewrites seven tables from an in-memory snapshot; erasure deletes
/// one person's or one conversation's rows. They used to run in different
/// transactions under different locks (the snapshot even shared the DDL gate, so
/// every save also blocked migrations), which left "erasure committed, snapshot
/// still on its way in" as a real window. Both sides now take this one lock, so
/// the DB-level critical sections are mutually exclusive; a snapshot write no
/// longer holds up schema work either.
pub(super) async fn lock_world_snapshot(
    transaction: &mut Transaction<'_, Postgres>,
) -> anyhow::Result<()> {
    query(
        "SELECT pg_advisory_xact_lock(hashtext('kovi-bot'), hashtext('yunxi-world-snapshot-v1'))",
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// `MemoryScope` 落库时的那一列取值与可空 id。
///
/// 两个写 Core 记忆表的模块（`peer_context` 的档案/锚点写入、`memory_store` 的通用写入）
/// 以前各写一份逐字相同的 match：同一个拼写表在同一台宿主里存了两份。现在只有这一处，
/// 取值本身来自 Core 的 [`yunxi_core::MemoryScopeKind`]（审计 A9 的同一原则：落盘拼写归 Core）。
pub(super) fn scope_parts(scope: yunxi_core::MemoryScope) -> (&'static str, Option<uuid::Uuid>) {
    let id = scope
        .person_id()
        .map(yunxi_core::PersonId::into_uuid)
        .or_else(|| {
            scope
                .conversation_id()
                .map(yunxi_core::ConversationId::into_uuid)
        });
    (scope.kind().as_str(), id)
}
