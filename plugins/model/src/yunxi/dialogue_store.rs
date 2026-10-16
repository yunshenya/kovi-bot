//! 对话语料（P0→第 2 步）：**"她当时收到什么、回了什么"这一对样本**。
//!
//! # 为什么要有它
//!
//! 第 2 步要把人格训进权重，而人格 LoRA 要的正是这对样本。查过之后发现全系统
//! **一处都没落**：回放账本与请求审计按设计只存指纹与计数，投递账本存的是
//! `envelope_fingerprint`，记忆表存的是**蒸馏之后的结论**——都不是"当时怎么说"。
//! 详见 `docs/yunxi-mindnet-v2-lifelong-plan.md` §9.3。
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

use chrono::{DateTime, Duration, Utc};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use yunxi_core::{ConversationId, ConversationKind, MemoryScope};

/// 表名。手工排查与擦除都要用它，集中一处。
pub(super) const TABLE: &str = "yunxi_dialogue_samples";

/// 训练语料：那一轮她看到什么、回了什么。卫生门禁、健康检查、LoRA 导出
/// 都以这个 purpose 为分母——旁路身份行不许混进来。
pub(crate) const CORE_TURN_PURPOSE: &str = "core_turn";

/// 每条入站群消息都写一行，包括 `observe_only` / 沉默。
///
/// 训练导出与卫生门禁会跳过。Shadow 从 `context` 里读 `speaker_id` /
/// `speaker_qq` / 名字，这样她没开口时也能给 `y_self` 对齐发言人。
pub(crate) const SPEAKER_ATTRIBUTION_PURPOSE: &str = "speaker_attribution";

/// `reply` 有 `CHECK (octet_length BETWEEN 1 AND …)`，沉默行也得有一个字节。
/// 这不是她说的话。
pub(crate) const SPEAKER_ATTRIBUTION_REPLY: &str = "-";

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

/// 按作用域批量删除的 SQL。
///
/// 与 `memory_trace_store::DELETE_TRACES_BY_SCOPES` **同一个形状**
/// （`UNNEST` 配对 + `IS NOT DISTINCT FROM` 兜住 global 的 NULL）：
/// 这类"按作用域删带正文的表"的语句写两遍迟早会漂开，
/// 而漂开的后果正是"回执说擦干净了、原文还在库里"。
pub(super) const DELETE_SAMPLES_BY_SCOPES: &str = "DELETE FROM yunxi_dialogue_samples AS sample
     USING UNNEST($1::text[], $2::uuid[]) AS target(kind, id)
     WHERE sample.scope_kind = target.kind
       AND sample.scope_id IS NOT DISTINCT FROM target.id";

/// 建表（幂等）。随其它认知存储一起在启动时初始化。
pub(super) async fn initialize_schema(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
    query(&ddl()).execute(pool).await?;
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
    /// 作用域。**用会话作用域**：两条擦除路径（人 / 群）都覆盖它，
    /// 而人作用域在群擦除里根本不会被删。语料宁可少覆盖，不能删不掉。
    pub(crate) conversation_id: ConversationId,
    /// 这一轮的事件 id：语料的来源凭据。
    pub(crate) turn_id: String,
    /// 哪条链路（与请求审计同一个词表，便于对账）。
    pub(crate) purpose: &'static str,
    /// 哪套策略产出的。**与回放账本共用** `REPLAY_POLICY_VERSION`，
    /// 否则训练集与决策账本切不开。
    ///
    /// `String` 而不是 `&'static str`：写入侧给的是常量，但**导出侧是从库里读回来的**，
    /// 读回来的值活不过那一行。为了让两侧共用一个类型，只能要 owned。
    pub(crate) policy_version: String,
    /// 这一轮的上下文，存法是 [`super::corpus_export::ChatTurn`] 的 JSON 数组。
    ///
    /// **不是渲染出来的文本**：第一版把轮次渲染成 `user: …` 用空行拼起来，
    /// 导出时再解析回来，真机上 2/2 全丢。写进去什么样、读出来就是什么样，
    /// 这条列的存在方式就是"没有可猜的余地"。
    pub(crate) context: String,
    pub(crate) reply: String,
}

/// 群聊入站才记发言人。私聊对端本就已知；`y_self` 缺的是群里旁观那一批。
#[must_use]
pub(crate) const fn records_speaker_on_inbound(kind: ConversationKind) -> bool {
    matches!(kind, ConversationKind::Group)
}

/// 旁观群消息的 ChatTurn JSON。
///
/// 字段与群消息 data 块相同（`speaker_id` / `speaker_qq` / `speaker_card` /
/// `speaker_nickname`），Shadow 按开口样本同一套键来解析。`content` 是入站
/// 正文，超长时截到 [`MAX_SAMPLE_TEXT_BYTES`]。
pub(crate) fn speaker_attribution_context(
    speaker_id: &str,
    speaker_qq: i64,
    speaker_card: &str,
    speaker_nickname: &str,
    content: &str,
) -> Result<String, serde_json::Error> {
    let mut content = content.to_owned();
    loop {
        let payload = serde_json::json!({
            "speaker_id": speaker_id,
            "speaker_qq": speaker_qq,
            "speaker_card": speaker_card,
            "speaker_nickname": speaker_nickname,
            "content": content,
        });
        let encoded = serde_json::to_string(&serde_json::json!([{
            "role": "data",
            "content": payload.to_string(),
        }]))?;
        if encoded.len() <= MAX_SAMPLE_TEXT_BYTES || content.is_empty() {
            return Ok(encoded);
        }
        let chars = content.chars().count();
        let keep = chars.saturating_sub((chars / 8).max(1));
        content = content.chars().take(keep).collect();
    }
}

/// 落一轮的样本（一条气泡一行）。调用方负责 best-effort。
///
/// 一个事务写完：半轮样本会让"这一轮她说了几条"变成一个说不清的数。
pub(super) async fn append(
    pool: &PgPool,
    samples: &[DialogueSample],
) -> Result<u64, sqlx_core::error::Error> {
    if samples.is_empty() {
        return Ok(0);
    }
    let mut transaction = pool.begin().await?;
    let mut inserted = 0u64;
    for sample in samples {
        let (scope_kind, scope_id) =
            super::schema::scope_parts(MemoryScope::Conversation(sample.conversation_id));
        let outcome = query(&format!(
            "INSERT INTO {TABLE} (
                id, occurred_at, scope_kind, scope_id, turn_id, purpose,
                policy_version, context, reply
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)"
        ))
        .bind(uuid::Uuid::new_v4())
        .bind(sample.occurred_at)
        .bind(scope_kind.to_owned())
        .bind(scope_id)
        .bind(sample.turn_id.clone())
        .bind(sample.purpose.to_owned())
        .bind(sample.policy_version.clone())
        .bind(sample.context.clone())
        .bind(sample.reply.clone())
        .execute(&mut *transaction)
        .await?;
        inserted += outcome.rows_affected();
    }
    transaction.commit().await?;
    Ok(inserted)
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
    let rows = query(&format!(
        "SELECT occurred_at, scope_id, turn_id, purpose, policy_version, context, reply
         FROM {TABLE}
         WHERE purpose = $2
         ORDER BY occurred_at DESC
         LIMIT $1"
    ))
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .bind(CORE_TURN_PURPOSE)
    .fetch_all(pool)
    .await?;
    let mut samples = Vec::with_capacity(rows.len());
    for row in rows {
        // `scope_id` 理论上非空（建表有 CHECK），但这一列在导出里只用来填结构体，
        // 真缺了也不该让整次导出失败——跳过这一条比整批报错好。
        let scope_id: Option<uuid::Uuid> = row.get("scope_id");
        let Some(scope_id) = scope_id else {
            continue;
        };
        samples.push(DialogueSample {
            occurred_at: row.get("occurred_at"),
            conversation_id: ConversationId::from_uuid(scope_id),
            turn_id: row.get("turn_id"),
            purpose: CORE_TURN_PURPOSE,
            policy_version: row.get("policy_version"),
            context: row.get("context"),
            reply: row.get("reply"),
        });
    }
    Ok(samples)
}

/// 开口语料的保留期清理：旁观身份行不走这条。
fn prune_visible_samples_sql() -> String {
    format!("DELETE FROM {TABLE} WHERE occurred_at < $1 AND purpose <> $2")
}

/// 旁观身份行自己的保留期清理。
fn prune_speaker_attribution_sql() -> String {
    format!("DELETE FROM {TABLE} WHERE occurred_at < $1 AND purpose = $2")
}

/// 按保留期清理。任一窗 `<= 0` 表示**那一类**不清理。
///
/// 开口语料与旁观身份行分窗：身份行只给 shadow 对齐发言人，默认更短，
/// 不能跟 30 天训练语料绑死。维护轮一次调用两边都扫。
pub(super) async fn prune(
    pool: &PgPool,
    now: DateTime<Utc>,
    retention_days: i64,
    speaker_attribution_retention_days: i64,
) -> Result<u64, sqlx_core::error::Error> {
    let mut deleted = 0u64;
    if retention_days > 0 {
        let cutoff = now - Duration::days(retention_days);
        let outcome = query(&prune_visible_samples_sql())
            .bind(cutoff)
            .bind(SPEAKER_ATTRIBUTION_PURPOSE)
            .execute(pool)
            .await?;
        deleted += outcome.rows_affected();
    }
    if speaker_attribution_retention_days > 0 {
        let cutoff = now - Duration::days(speaker_attribution_retention_days);
        let outcome = query(&prune_speaker_attribution_sql())
            .bind(cutoff)
            .bind(SPEAKER_ATTRIBUTION_PURPOSE)
            .execute(pool)
            .await?;
        deleted += outcome.rows_affected();
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **落库 → 读回 → 保留期清理，整条路走一遍。**
    ///
    /// 这张表是第 2 步训练人格 LoRA 的语料，所以三件事必须真的成立：
    /// 上下文与回复**逐字**进得了库、一个气泡一行、超期的按天走掉。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn dialogue_samples_round_trip_and_respect_the_retention_window() {
        use sqlx_core::query_scalar::query_scalar;
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::ConversationId;

        fn sample(
            at: DateTime<Utc>,
            conversation_id: ConversationId,
            turn_id: &str,
            reply: &str,
        ) -> DialogueSample {
            DialogueSample {
                occurred_at: at,
                conversation_id,
                turn_id: turn_id.to_owned(),
                purpose: "core_turn",
                policy_version: yunxi_core::REPLAY_POLICY_VERSION.to_owned(),
                context: "user: 在吗".to_owned(),
                reply: reply.to_owned(),
            }
        }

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

                let now = Utc::now();
                let conversation_id = ConversationId::new();
                let turn_id = format!("event-{}", uuid::Uuid::new_v4().simple());
                // 一轮两条气泡 = 两行，共用同一份上下文与同一个 turn_id。
                let written = append(
                    &pool,
                    &[
                        sample(now, conversation_id, &turn_id, "先说第一句"),
                        sample(now, conversation_id, &turn_id, "再补第二句"),
                    ],
                )
                .await
                .expect("append");
                assert_eq!(written, 2, "一个气泡一行");

                let replies: Vec<String> = query_scalar(&format!(
                    "SELECT reply FROM {TABLE} WHERE turn_id = $1 ORDER BY created_at, reply"
                ))
                .bind(&turn_id)
                .fetch_all(&pool)
                .await
                .expect("should read the samples back");
                assert_eq!(replies.len(), 2);
                assert!(replies.contains(&"先说第一句".to_owned()));
                assert!(replies.contains(&"再补第二句".to_owned()));

                let (kind, context, policy): (String, String, String) = {
                    use sqlx_core::row::Row;
                    let row = sqlx_core::query::query(&format!(
                        "SELECT scope_kind, context, policy_version FROM {TABLE} WHERE turn_id = $1"
                    ))
                    .bind(&turn_id)
                    .fetch_one(&pool)
                    .await
                    .expect("should read one row");
                    (
                        row.get::<String, _>("scope_kind"),
                        row.get::<String, _>("context"),
                        row.get::<String, _>("policy_version"),
                    )
                };
                assert_eq!(kind, "conversation", "语料挂在会话作用域上");
                assert_eq!(context, "user: 在吗", "上下文要逐字读回");
                assert_eq!(
                    policy,
                    yunxi_core::REPLAY_POLICY_VERSION,
                    "策略版本必须与回放账本同一个取值，否则训练集与决策账本切不开"
                );

                // 超期的那一行**先放进去**，否则"保留期 0 = 不清理"这条断言是白拿的：
                // 刚写的行本来就不比 now 老，怎么删都删不到它（第一版就是这么写的，
                // 把 `retention_days <= 0` 那道早退改成 `if false` 都不会红）。
                let stale = now - Duration::days(40);
                append(
                    &pool,
                    &[sample(stale, conversation_id, &turn_id, "很久以前那句")],
                )
                .await
                .expect("stale");

                // 保留期 0 = 不清理：返回 0，**而且超期那行必须还在**。
                assert_eq!(prune(&pool, now, 0, 0).await.expect("noop"), 0);
                let after_noop: i64 =
                    query_scalar(&format!("SELECT COUNT(*) FROM {TABLE} WHERE turn_id = $1"))
                        .bind(&turn_id)
                        .fetch_one(&pool)
                        .await
                        .expect("count");
                assert_eq!(after_noop, 3, "保留期 0 表示不清理：超期那行也必须留着");

                // 换成 30 天，超期的走掉、期内的留下。
                assert!(prune(&pool, now, 30, 14).await.expect("prune") >= 1);
                let remaining: i64 =
                    query_scalar(&format!("SELECT COUNT(*) FROM {TABLE} WHERE turn_id = $1"))
                        .bind(&turn_id)
                        .fetch_one(&pool)
                        .await
                        .expect("count");
                assert_eq!(remaining, 2, "保留期内那两行要留下");

                query(&format!("DELETE FROM {TABLE} WHERE turn_id = $1"))
                    .bind(&turn_id)
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }
}

#[cfg(test)]
mod export_reader_tests {
    use super::*;
    use sqlx_postgres::PgPoolOptions;

    /// **真库：导出读取器把库里那两列原样带出来，并如实跳过读不回来的行。**
    ///
    /// 这条盯的是"导出端到端能跑"：库里放一条正常样本与一条切不开的样本，
    /// 导出必须给出 1 条可用 + 1 条解析失败——**失败数就是格式够不够用的证据**。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_export_reader_and_formatter_agree_with_the_database() {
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
                let scope = uuid::Uuid::new_v4();
                let marker = format!("export-{}", uuid::Uuid::new_v4().simple());
                // **"正常那条"必须用真正的编码器造**（`context_turns`）。
                // 手写 `"user: 在吗"` 在 1ec01d5 之后是**读不回来的**：那一版把反向解析
                // 改成"不猜"——认不出格式就如实算 `unparsable_context`，不再尽力而为。
                // 于是两条夹具都变成"切不开"，`exported` 从 1 掉到 0，这条用例红。
                // 判据没过期，是夹具过期了：要测"能导出"，就得喂**真格式**。
                let encoded = super::super::corpus_export::context_turns(
                    &[crate::model::BotMemory {
                        role: crate::model::Roles::User,
                        content: "在吗".to_owned(),
                    }],
                    65_536,
                )
                .expect("编码不会失败");
                for (context, reply) in [
                    (encoded, "在的".to_owned()),
                    (
                        "user: 第一段\n\n第二段".to_owned(),
                        "切不开的那条".to_owned(),
                    ),
                ] {
                    query(&format!(
                        "INSERT INTO {TABLE}
                            (id, occurred_at, scope_kind, scope_id, turn_id, purpose,
                             policy_version, context, reply)
                         VALUES ($1, NOW(), 'conversation', $2, $3, 'core_turn', 'p', $4, $5)"
                    ))
                    .bind(uuid::Uuid::new_v4())
                    .bind(scope)
                    .bind(&marker)
                    .bind(context)
                    .bind(reply)
                    .execute(&pool)
                    .await
                    .expect("should insert a fixture row");
                }

                let samples = recent_for_export(&pool, 100)
                    .await
                    .expect("should read the corpus");
                let mine: Vec<DialogueSample> = samples
                    .into_iter()
                    .filter(|sample| sample.turn_id == marker)
                    .collect();
                assert_eq!(mine.len(), 2, "两条夹具都该读出来");
                assert!(
                    mine.iter().all(|sample| sample.policy_version == "p"
                        && sample.purpose == "core_turn"),
                    "来源列要原样带出来"
                );

                let (jsonl, stats) = super::super::corpus_export::export_jsonl(&mine);
                assert_eq!(stats.considered, 2);
                assert_eq!(stats.exported, 1, "只有正常那条能变成训练样本");
                assert_eq!(stats.unparsable_context, 1, "切不开那条要如实计数");
                assert_eq!(jsonl.lines().count(), 1);
                assert!(jsonl.contains("在的"), "目标是她真正发出去的那句话");

                query(&format!("DELETE FROM {TABLE} WHERE turn_id = $1"))
                    .bind(&marker)
                    .execute(&pool)
                    .await
                    .expect("should clean up");
            });
    }
}

#[cfg(test)]
mod speaker_attribution_tests {
    use super::*;

    #[test]
    fn silent_group_context_carries_speaker_identity_and_stays_decodable() {
        let context = speaker_attribution_context(
            "person-uuid",
            2_515_950_976,
            "张三",
            "不忻",
            "今天天气不错",
        )
        .expect("encode");
        let turns = crate::yunxi::corpus_export::decode_turns(&context).expect("ChatTurn JSON");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].role, "data");
        let payload: serde_json::Value =
            serde_json::from_str(&turns[0].content).expect("inner speaker JSON");
        assert_eq!(payload["speaker_id"], "person-uuid");
        assert_eq!(payload["speaker_qq"], 2_515_950_976_i64);
        assert_eq!(payload["speaker_card"], "张三");
        assert_eq!(payload["speaker_nickname"], "不忻");
        assert_eq!(payload["content"], "今天天气不错");
        assert!(
            context.len() <= MAX_SAMPLE_TEXT_BYTES,
            "must fit the table CHECK"
        );
    }

    #[test]
    fn only_group_inbound_is_attributed() {
        assert!(records_speaker_on_inbound(ConversationKind::Group));
        assert!(!records_speaker_on_inbound(ConversationKind::Direct));
        assert!(!records_speaker_on_inbound(ConversationKind::System));
    }

    #[test]
    fn oversized_inbound_text_is_truncated_to_the_column_budget() {
        let huge = "字".repeat(80_000);
        let context = speaker_attribution_context("id", 1, "", "", &huge).expect("encode");
        assert!(
            context.len() <= MAX_SAMPLE_TEXT_BYTES,
            "got {} bytes",
            context.len()
        );
        crate::yunxi::corpus_export::decode_turns(&context).expect("still ChatTurn JSON");
    }

    #[test]
    fn prune_sql_puts_speaker_attribution_on_its_own_window() {
        let samples = prune_visible_samples_sql();
        let attribution = prune_speaker_attribution_sql();
        assert!(
            samples.contains("purpose <> $2"),
            "开口语料清理不能误删身份行：{samples}"
        );
        assert!(
            attribution.contains("purpose = $2"),
            "身份行必须走自己的 DELETE：{attribution}"
        );
        assert_ne!(samples, attribution);
    }

    /// 20 天前的身份行该走、同期开口语料该留；40 天前的开口语料才走。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn speaker_attribution_rows_age_out_on_their_own_window() {
        use sqlx_core::query_scalar::query_scalar;
        use sqlx_postgres::PgPoolOptions;

        fn sample(
            at: DateTime<Utc>,
            conversation_id: ConversationId,
            turn_id: &str,
            purpose: &'static str,
            reply: &str,
        ) -> DialogueSample {
            DialogueSample {
                occurred_at: at,
                conversation_id,
                turn_id: turn_id.to_owned(),
                purpose,
                policy_version: yunxi_core::REPLAY_POLICY_VERSION.to_owned(),
                context: "user: 在吗".to_owned(),
                reply: reply.to_owned(),
            }
        }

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

                let now = Utc::now();
                let conversation_id = ConversationId::new();
                let turn_id = format!("attr-{}", uuid::Uuid::new_v4().simple());
                append(
                    &pool,
                    &[
                        sample(
                            now - Duration::days(20),
                            conversation_id,
                            &turn_id,
                            CORE_TURN_PURPOSE,
                            "二十天前开口",
                        ),
                        sample(
                            now - Duration::days(20),
                            conversation_id,
                            &turn_id,
                            SPEAKER_ATTRIBUTION_PURPOSE,
                            SPEAKER_ATTRIBUTION_REPLY,
                        ),
                        sample(
                            now - Duration::days(7),
                            conversation_id,
                            &turn_id,
                            SPEAKER_ATTRIBUTION_PURPOSE,
                            SPEAKER_ATTRIBUTION_REPLY,
                        ),
                        sample(
                            now - Duration::days(40),
                            conversation_id,
                            &turn_id,
                            CORE_TURN_PURPOSE,
                            "四十天前开口",
                        ),
                    ],
                )
                .await
                .expect("append mixed fixtures");

                assert_eq!(
                    prune(&pool, now, 0, 0).await.expect("both windows off"),
                    0,
                    "两个窗都是 0 时一类都不删"
                );

                let removed = prune(&pool, now, 30, 14).await.expect("split prune");
                assert!(
                    removed >= 2,
                    "至少删掉超期身份行 + 超期开口行，实际 {removed}"
                );

                let remaining: Vec<(String, String)> = {
                    use sqlx_core::row::Row;
                    query(&format!(
                        "SELECT purpose, reply FROM {TABLE} WHERE turn_id = $1 ORDER BY reply"
                    ))
                    .bind(&turn_id)
                    .fetch_all(&pool)
                    .await
                    .expect("remaining")
                    .into_iter()
                    .map(|row| (row.get("purpose"), row.get("reply")))
                    .collect()
                };
                assert_eq!(
                    remaining,
                    vec![
                        (
                            SPEAKER_ATTRIBUTION_PURPOSE.to_owned(),
                            SPEAKER_ATTRIBUTION_REPLY.to_owned()
                        ),
                        (CORE_TURN_PURPOSE.to_owned(), "二十天前开口".to_owned()),
                    ],
                    "20 天开口留下、7 天身份留下；20 天身份与 40 天开口走掉"
                );

                query(&format!("DELETE FROM {TABLE} WHERE turn_id = $1"))
                    .bind(&turn_id)
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }
}
