//! 对话语料（P0→第 2 步）：**"她当时收到什么、回了什么"这一对样本**。
//!
//! # 为什么要有它
//!
//! 第 2 步要把人格训进权重，而人格 LoRA 要的正是这对样本。查过之后发现全系统
//! **一处都没落**：回放账本与请求审计按设计只存指纹与计数，投递账本存的是
//! `envelope_fingerprint`，记忆表存的是**蒸馏之后的结论**——都不是"当时怎么说"。
//! 详见 MindNet v2 方案 §9.3（文档已在 2026-11-03 清理中移出仓库，可从 git 历史取回）。
//!
//! # 顺序：**先接删除，再开写入**
//!
//! 这个模块**故意还没有写入函数**。理由不是没写完，是顺序：
//!
//! - 写入一旦开始，语料就在攒；
//! - 删除路径如果是后补的，那么补之前攒下的每一行都是"删不掉的数据"，
//!   那笔债只能用一次全表删来还。
//!
//! 所以这一轮只做两件事：**建表** + **把擦除接上并验证**（见
//! `identity_store::delete_dialogue_samples_for` 与
//! `erasure_tests::person_erasure_purges_dialogue_samples_for_person_and_conversation`）。
//! 写入函数（`append`）与保留期清理（`prune`）在擦除用例通过之后再进来——
//! 那时候它们各自才有调用方，也才过得了 `ci-check-wired.sh`。
//!
//! # 三条纪律（与另外三张日志同级）
//!
//! - **有保留期**：按天老去（挂既有每日维护轮），它是训练数据不是事实来源；
//! - **只追加**：只有 INSERT 与按时间 DELETE，没有 UPDATE；
//! - **按人可删**：走与 `yunxi_memories` **同一套作用域标识**，
//!   并入既有三条擦除路径，不是事后补一个删接口。
//!
//! # 为什么没有外键级联
//!
//! 作用域是**多态**的（person / conversation / global 共用 `scope_id`），
//! 一个外键指不了两个主体。`yunxi_memory_traces` 是同一个形状，它的注释写得很清楚：
//! 这类表**没有外键级联，漏掉一句 DELETE 就是"回执说擦干净了、原文还在库里"**。
//! 所以这里的做法与它完全一致：显式按作用域删 + **单独计数**（`dialogue_samples`）。

use chrono::{DateTime, Utc};
use sqlx_core::query::query;
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_postgres::PgPool;

/// 表名。手工排查与擦除都要用它，集中一处。
pub(super) const TABLE: &str = "yunxi_dialogue_samples";

/// 训练语料：那一轮她看到什么、回了什么。卫生门禁、健康检查、LoRA 导出
/// 都以这个 purpose 为分母——旁路身份行不许混进来。
pub(crate) const CORE_TURN_PURPOSE: &str = "core_turn";

/// 单条正文的字节上限。
///
/// 与 `yunxi_memories` 的正文上限同量级：这一列存的是**一轮的**上下文与回复，
/// 不是整段历史。超长的行在这张表里没有意义（它是训练样本，不是归档）。
pub(super) const MAX_SAMPLE_TEXT_BYTES: usize = 65_536;

/// 建表语句。
///
/// 作用域两列的形状与 `yunxi_memories` **逐字对齐**（含那条 `CHECK`）：
/// 两处漂开就会出现"记忆能删、语料删不掉"这种最难查的不一致。
pub(super) fn ddl() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS {TABLE} (
            id             UUID PRIMARY KEY,
            occurred_at    TIMESTAMPTZ NOT NULL,
            scope_kind     TEXT NOT NULL,
            scope_id       UUID,
            -- 这条样本出自哪一轮、哪条链路、哪套策略。
            -- `policy_version` 与回放账本**共用同一个取值**，否则语料与决策账本
            -- 切不开：说不清一条样本是旧策略还是新策略产出的，训练集就没法按策略分。
            turn_id        TEXT NOT NULL,
            purpose        TEXT NOT NULL,
            policy_version TEXT NOT NULL,
            context        TEXT NOT NULL
                CHECK (octet_length(context) BETWEEN 1 AND {max_text}),
            reply          TEXT NOT NULL
                CHECK (octet_length(reply) BETWEEN 1 AND {max_text}),
            created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            CHECK ((scope_kind = 'global' AND scope_id IS NULL)
                OR (scope_kind <> 'global' AND scope_id IS NOT NULL))
        )"#,
        max_text = MAX_SAMPLE_TEXT_BYTES,
    )
}

/// 保留期清理用的时间索引，以及**擦除与按作用域取数**用的索引。
///
/// 第二条是这次变更的真正理由：擦除要按 `(scope_kind, scope_id)` 找到这个人的每一行，
/// 没有它就得全表扫——而擦除是**不可逆操作**，不该因为慢而超时或半途而废。
pub(super) const INDEXES: [&str; 2] = [
    "CREATE INDEX IF NOT EXISTS yunxi_dialogue_samples_retention_idx
     ON yunxi_dialogue_samples (occurred_at)",
    "CREATE INDEX IF NOT EXISTS yunxi_dialogue_samples_scope_idx
     ON yunxi_dialogue_samples (scope_kind, scope_id)",
];

/// 建表（幂等）。随其它认知存储一起在启动时初始化。
pub(super) async fn initialize_schema(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
    query(AssertSqlSafe(ddl())).execute(pool).await?;
    for statement in INDEXES {
        query(statement).execute(pool).await?;
    }
    Ok(())
}

/// 一条待落库的样本。
///
/// 由调用方组装，store **不猜**上下文从哪来——`context` 必须是**这一轮她实际
/// 看到的那份对话**（经 `corpus_export::context_turns` 去掉宿主指令后编码成
/// JSON 数组），而不是"重新拼一份差不多的"。语料一旦落错，事后分不出来。
#[derive(Debug, Clone)]
pub(crate) struct DialogueSample {
    pub(crate) occurred_at: DateTime<Utc>,
    /// 哪条链路（与请求审计同一个词表，便于对账）。
    pub(crate) purpose: &'static str,
    /// 这一轮的上下文，存法是 [`super::corpus_export::ChatTurn`] 的 JSON 数组。
    ///
    /// **不是渲染出来的文本**：第一版把轮次渲染成 `user: …` 用空行拼起来，
    /// 导出时再解析回来，真机上 2/2 全丢。写进去什么样、读出来就是什么样，
    /// 这条列的存在方式就是"没有可猜的余地"。
    pub(crate) context: String,
    pub(crate) reply: String,
}

/// 最近的一批样本，**新的在前**——导出给训练用。
///
/// 只读两列正文 + 三列来源。作用域那几列不导出：训练集里不需要身份，
/// 少带一列就少一分泄漏面（与回放账本"不存 person/conversation 标识"同一条纪律）。
pub(crate) async fn recent_for_export(
    pool: &PgPool,
    limit: usize,
) -> Result<Vec<DialogueSample>, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let rows = query(AssertSqlSafe(format!(
        "SELECT occurred_at, scope_id, turn_id, purpose, policy_version, context, reply
         FROM {TABLE}
         WHERE purpose = $2
         ORDER BY occurred_at DESC
         LIMIT $1"
    )))
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .bind(CORE_TURN_PURPOSE)
    .fetch_all(pool)
    .await?;
    let mut samples = Vec::with_capacity(rows.len());
    for row in rows {
        // `scope_id` 理论上非空（建表有 CHECK），但这一列在导出里只用来填结构体，
        // 真缺了也不该让整次导出失败——跳过这一条比整批报错好。
        let scope_id: Option<uuid::Uuid> = row.get("scope_id");
        let Some(_scope_id) = scope_id else {
            continue;
        };
        samples.push(DialogueSample {
            occurred_at: row.get("occurred_at"),
            purpose: CORE_TURN_PURPOSE,
            context: row.get("context"),
            reply: row.get("reply"),
        });
    }
    Ok(samples)
}
