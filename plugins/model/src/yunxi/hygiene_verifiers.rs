//! 记忆账本的卫生验证器注册表。
//!
//! legacy 回合退役后，只剩「召回账本里没有指向已删记忆的孤儿行」这一条与仍在
//! 写库的存储有关；请求审计 / 回合回放 / 语料那几条的账本随 Core 回合一起删除了。

use super::{memory_recall_log, verifier_store};
use chrono::{DateTime, Utc};
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_postgres::PgPool;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use yunxi_core::verifier::{
    RegisterError, Verdict, VerifierKind, VerifierRegistry, VerifierSpec, invariant_count_is_zero,
    pending_verdicts,
};

/// 召回账本的外键完整性。
pub(super) const MEMORY_RECALL_INTEGRITY: &str = "hygiene.memory_recall_integrity";

fn build() -> Result<VerifierRegistry, RegisterError> {
    let mut registry = VerifierRegistry::new();
    registry.register(VerifierSpec::new(
        MEMORY_RECALL_INTEGRITY,
        VerifierKind::Invariant,
        "召回账本里没有指向已删记忆的孤儿行（外键被摘掉时它会红）",
    )?)?;
    Ok(registry)
}

/// 注册表。spec 全是常量，构造失败只可能是改代码时写错了名字或 checks。
pub(crate) fn registry() -> &'static VerifierRegistry {
    static REGISTRY: OnceLock<VerifierRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| build().expect("卫生验证器的 spec 是常量，构造失败属编程错误"))
}

/// 跑一轮：每个**已注册**的门禁都拿到一条判定。
pub(super) async fn verdicts(
    pool: &PgPool,
    _now: DateTime<Utc>,
) -> Vec<(&'static VerifierSpec, Verdict)> {
    let mut outcomes: BTreeMap<String, Verdict> = BTreeMap::new();
    outcomes.insert(
        MEMORY_RECALL_INTEGRITY.to_owned(),
        from_count(orphan_memory_recalls(pool).await, "指向已删记忆的召回行"),
    );
    let _ = verifier_store::TABLE;
    pending_verdicts(registry(), &outcomes)
}

async fn orphan_memory_recalls(pool: &PgPool) -> Result<i64, sqlx_core::error::Error> {
    query_scalar::<_, i64>(AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {recalls} r \
         LEFT JOIN yunxi_memories m ON m.id = r.memory_id \
         WHERE m.id IS NULL",
        recalls = memory_recall_log::TABLE,
    )))
    .fetch_one(pool)
    .await
}

fn from_count(result: Result<i64, sqlx_core::error::Error>, subject: &str) -> Verdict {
    match result {
        Ok(count) if count < 0 => {
            Verdict::unavailable(format!("{subject}的计数是负数（{count}），计数接口不可信"))
        }
        Ok(count) => invariant_count_is_zero(subject, u64::try_from(count).unwrap_or(u64::MAX)),
        Err(error) => Verdict::unavailable(format!("{subject}这一轮判不了：{error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_registry_is_valid() {
        let registry = registry();
        assert_eq!(registry.names(), vec![MEMORY_RECALL_INTEGRITY.to_owned()]);
    }
}
