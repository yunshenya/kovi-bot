//! 上线请求审计：把**真正要发出去的那份请求**留成可核对的证据（P0 的第三件）。
//!
//! # 为什么不能只看源码
//!
//! "生产路径里没有提示词"是一个**关于运行时的事实**，不是关于仓库的事实：
//! 请求正文由配置、宿主常量、类型化投影、记忆、工具 schema 在运行时拼出来，
//! 源码 grep 干净不等于某一次请求干净。所以这里做两件事：
//!
//! 1. **指纹**：对最终消息序列（角色 + 内容，按顺序）取 SHA-256。同一份输入永远同一个值，
//!    所以"这条请求变了吗、从哪天开始变的"是可回答的，而不是靠回忆。
//! 2. **形状**：条数、总字节、各角色条数、人格是否在场及其字节数。
//!
//! 这是"零提示词"三段式验收里第 ② 段的取证基础（见 `docs/yunxi-eval-protocol.md` §4）：
//! 那段要求抓取并哈希真实 payload、逐字段对照允许清单。**本模块只负责取证，不负责判定**——
//! 判定在验收时对着允许清单做，写死在代码里就成了会漂的第二份真理。
//!
//! # 三条纪律
//!
//! - **不存正文**：只存指纹与计数。正文含用户内容，落库就欠一份按人删除的能力。
//! - **best-effort**：写失败只 WARN，绝不影响这一轮请求。
//! - **有保留期**：审计数据不是事实来源，按天老去。

use crate::model::{BotMemory, Roles};
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;

/// 表名。
pub(super) const TABLE: &str = "yunxi_wire_audits";

/// 建表语句。`purpose` 说明这是哪条链路的请求（普通回合 / 工具回合 / 反思……）。
pub(super) fn ddl() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS {TABLE} (
            id             BIGSERIAL PRIMARY KEY,
            occurred_at    TIMESTAMPTZ NOT NULL,
            purpose        TEXT NOT NULL,
            fingerprint    TEXT NOT NULL,
            message_count  INTEGER NOT NULL,
            total_bytes    INTEGER NOT NULL,
            system_count   INTEGER NOT NULL,
            user_count     INTEGER NOT NULL,
            data_count     INTEGER NOT NULL,
            assistant_count INTEGER NOT NULL,
            persona_present BOOLEAN NOT NULL,
            persona_bytes  INTEGER NOT NULL,
            created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
        )"#
    )
}

/// 保留期清理用的时间索引，以及"按用途看变化"的索引。
pub(super) const INDEXES: [&str; 2] = [
    "CREATE INDEX IF NOT EXISTS yunxi_wire_audits_retention_idx
     ON yunxi_wire_audits (occurred_at)",
    "CREATE INDEX IF NOT EXISTS yunxi_wire_audits_purpose_idx
     ON yunxi_wire_audits (purpose, occurred_at DESC)",
];

/// 一次请求的形状（不含正文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WireAudit {
    pub fingerprint: String,
    pub message_count: u16,
    pub total_bytes: u32,
    pub system_count: u16,
    pub user_count: u16,
    pub data_count: u16,
    pub assistant_count: u16,
    pub persona_present: bool,
    pub persona_bytes: u32,
}

/// 对最终消息序列取证。
///
/// `persona` 传当前配置里的那一份：模块只回答"它在不在、多少字节"，
/// **不判断该不该在**——那是验收的事。
pub(super) fn inspect(messages: &[BotMemory], persona: &str) -> WireAudit {
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let (mut system, mut user, mut data, mut assistant) = (0u16, 0u16, 0u16, 0u16);
    let mut persona_present = false;
    for message in messages {
        // 角色与内容一起进哈希：同一段文字换个角色是另一份请求。
        hasher.update(role_label(&message.role).as_bytes());
        hasher.update([0x1f]);
        hasher.update(message.content.as_bytes());
        hasher.update([0x1e]);
        total_bytes += message.content.len() as u64;
        match &message.role {
            Roles::System => system = system.saturating_add(1),
            Roles::User => user = user.saturating_add(1),
            Roles::Data => data = data.saturating_add(1),
            Roles::Assistant => assistant = assistant.saturating_add(1),
        }
        if !persona.is_empty() && message.content.contains(persona) {
            persona_present = true;
        }
    }
    let fingerprint: [u8; 32] = hasher.finalize().into();
    WireAudit {
        fingerprint: fingerprint
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        message_count: u16::try_from(messages.len()).unwrap_or(u16::MAX),
        total_bytes: u32::try_from(total_bytes).unwrap_or(u32::MAX),
        system_count: system,
        user_count: user,
        data_count: data,
        assistant_count: assistant,
        persona_present,
        persona_bytes: u32::try_from(persona.len()).unwrap_or(u32::MAX),
    }
}

/// 角色的稳定拼写（进哈希用）。
///
/// 用穷举 `match` 而不是 Debug：Debug 的拼写不是契约，改名会**静默**改掉所有历史指纹，
/// 而指纹的全部意义就是"同样的输入给同样的值"。
fn role_label(role: &Roles) -> &'static str {
    match role {
        Roles::System => "system",
        Roles::User => "user",
        Roles::Data => "data",
        Roles::Assistant => "assistant",
    }
}

/// 建表（幂等）。
pub(super) async fn initialize_schema(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
    query(&ddl()).execute(pool).await?;
    for statement in INDEXES {
        query(statement).execute(pool).await?;
    }
    Ok(())
}

/// 落一条审计。调用方负责 best-effort。
pub(super) async fn append(
    pool: &PgPool,
    occurred_at: DateTime<Utc>,
    purpose: &str,
    audit: &WireAudit,
) -> Result<u64, sqlx_core::error::Error> {
    let outcome = query(&format!(
        "INSERT INTO {TABLE} (
            occurred_at, purpose, fingerprint, message_count, total_bytes,
            system_count, user_count, data_count, assistant_count,
            persona_present, persona_bytes
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)"
    ))
    .bind(occurred_at)
    .bind(purpose.to_owned())
    .bind(audit.fingerprint.clone())
    .bind(i32::from(audit.message_count))
    .bind(i32::try_from(audit.total_bytes).unwrap_or(i32::MAX))
    .bind(i32::from(audit.system_count))
    .bind(i32::from(audit.user_count))
    .bind(i32::from(audit.data_count))
    .bind(i32::from(audit.assistant_count))
    .bind(audit.persona_present)
    .bind(i32::try_from(audit.persona_bytes).unwrap_or(i32::MAX))
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

/// 按保留期清理。`retention_days <= 0` 表示"不清理"。
pub(super) async fn prune(
    pool: &PgPool,
    now: DateTime<Utc>,
    retention_days: i64,
) -> Result<u64, sqlx_core::error::Error> {
    if retention_days <= 0 {
        return Ok(0);
    }
    let cutoff = now - Duration::days(retention_days);
    let outcome = query(&format!("DELETE FROM {TABLE} WHERE occurred_at < $1"))
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(outcome.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::{WireAudit, inspect};
    use crate::model::{BotMemory, Roles};

    fn message(role: Roles, content: &str) -> BotMemory {
        BotMemory {
            role,
            content: content.to_owned(),
        }
    }

    /// **指纹跟着内容走，不跟着条数走。**
    ///
    /// 这是它存在的唯一理由：同一份请求永远同一个值，改一个字就变——
    /// 于是"这条请求从哪天开始不一样了"是可回答的。
    #[test]
    fn fingerprint_changes_with_content_and_role_but_not_with_noise() {
        let persona = "你叫芸汐。";
        let base = vec![
            message(Roles::System, persona),
            message(Roles::User, "在吗"),
        ];
        let first = inspect(&base, persona);
        let again = inspect(&base, persona);
        assert_eq!(first.fingerprint, again.fingerprint, "同样的输入必须同值");

        let mut with_extra = base.clone();
        with_extra.push(message(Roles::System, "新增的一条指令"));
        assert_ne!(
            first.fingerprint,
            inspect(&with_extra, persona).fingerprint,
            "多一条消息必须换指纹"
        );

        let edited = vec![
            message(Roles::System, persona),
            message(Roles::User, "在吗？"),
        ];
        assert_ne!(
            first.fingerprint,
            inspect(&edited, persona).fingerprint,
            "改一个字必须换指纹"
        );

        let role_flipped = vec![message(Roles::User, persona), message(Roles::User, "在吗")];
        assert_ne!(
            first.fingerprint,
            inspect(&role_flipped, persona).fingerprint,
            "同一段文字换个角色是另一份请求"
        );
    }

    /// 形状计数与人格在场判定。
    #[test]
    fn shape_counts_roles_and_spots_the_persona() {
        let persona = "你叫芸汐。";
        let messages = vec![
            message(Roles::System, persona),
            message(Roles::System, "工具说明"),
            message(Roles::User, "在吗"),
            message(Roles::Data, "外部资料"),
            message(Roles::Assistant, "在的"),
        ];
        let audit = inspect(&messages, persona);
        assert_eq!(audit.message_count, 5);
        assert_eq!(audit.system_count, 2);
        assert_eq!(audit.user_count, 1);
        assert_eq!(audit.data_count, 1);
        assert_eq!(audit.assistant_count, 1);
        assert!(audit.persona_present);
        assert_eq!(audit.persona_bytes as usize, persona.len());
        assert_eq!(
            audit.total_bytes as usize,
            messages.iter().map(|m| m.content.len()).sum::<usize>()
        );

        // 人格不在场时如实记 false——这一格正是"提示词退役"要看的那个数。
        let without = vec![message(Roles::User, "在吗")];
        let audit = inspect(&without, persona);
        assert!(!audit.persona_present);
        assert_eq!(
            audit.persona_bytes as usize,
            persona.len(),
            "字节数记的是配置值"
        );
    }

    /// **落库 → 读回 → 保留期清理，整条路走一遍。**
    ///
    /// 指纹是"零提示词"验收的取证基础，所以它必须真的进得了库、读得回来、
    /// 且按天老去——只在内存里算得对，等于没取证。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn wire_audit_rows_round_trip_and_age_out() {
        use super::{append, initialize_schema, inspect, prune};
        use chrono::{Duration, Utc};
        use sqlx_core::query::query;
        use sqlx_core::row::Row;
        use sqlx_postgres::PgPoolOptions;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                initialize_schema(&pool).await.expect("should initialize");

                let persona = "你叫芸汐。";
                let purpose = format!("test-{}", uuid::Uuid::new_v4().simple());
                let messages = vec![
                    message(Roles::System, persona),
                    message(Roles::User, "在吗"),
                ];
                let audit = inspect(&messages, persona);
                let now = Utc::now();
                assert_eq!(
                    append(&pool, now, &purpose, &audit).await.expect("append"),
                    1
                );

                let row = query(
                    "SELECT fingerprint, message_count, system_count, user_count, \
                     persona_present, persona_bytes FROM yunxi_wire_audits WHERE purpose = $1",
                )
                .bind(purpose.clone())
                .fetch_one(&pool)
                .await
                .expect("should read the audit row");
                assert_eq!(row.get::<String, _>("fingerprint"), audit.fingerprint);
                assert_eq!(row.get::<i32, _>("message_count"), 2);
                assert_eq!(row.get::<i32, _>("system_count"), 1);
                assert_eq!(row.get::<i32, _>("user_count"), 1);
                assert!(row.get::<bool, _>("persona_present"), "人格在场要如实记");
                assert_eq!(row.get::<i32, _>("persona_bytes") as usize, persona.len());

                // 保留期 0 = 不清理。
                assert_eq!(prune(&pool, now, 0).await.expect("noop"), 0);

                // 过期的行按保留期走掉，期内的留下。
                let stale = now - Duration::days(40);
                assert_eq!(
                    append(&pool, stale, &purpose, &audit).await.expect("stale"),
                    1
                );
                assert!(prune(&pool, now, 30).await.expect("prune") >= 1);
                let remaining: i64 = sqlx_core::query_scalar::query_scalar(
                    "SELECT COUNT(*) FROM yunxi_wire_audits WHERE purpose = $1",
                )
                .bind(purpose.clone())
                .fetch_one(&pool)
                .await
                .expect("count");
                assert_eq!(remaining, 1, "保留期内那一行要留下");
            });
    }

    /// 四个角色各有拼写（穷举 `match`：加一个角色会编译不过，而不是静默换掉历史指纹）。
    #[test]
    fn every_role_has_a_stable_label() {
        assert_eq!(super::role_label(&Roles::System), "system");
        assert_eq!(super::role_label(&Roles::User), "user");
        assert_eq!(super::role_label(&Roles::Data), "data");
        assert_eq!(super::role_label(&Roles::Assistant), "assistant");
        // 空消息序列也要给出一个确定的指纹，而不是 panic。
        let empty: WireAudit = inspect(&[], "x");
        assert_eq!(empty.message_count, 0);
        assert_eq!(empty.fingerprint.len(), 64, "SHA-256 十六进制是 64 个字符");
    }
}
