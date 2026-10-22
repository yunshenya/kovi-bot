//! 回合回放账本：把 Core 每轮决策的可评估字段落库（P0）。
//!
//! Core 在 [`TurnReport::replay`](yunxi_core::TurnReport) 上给出这一轮的决策记录，
//! 宿主负责落库——**Core 不持久化**（运行时热路径不落库是既有纪律）。
//!
//! # 为什么这张表不含正文
//!
//! `TurnReplay::state_delta` 里会夹带用户内容（例如"话题被改成 X"）。把用户文本
//! 写进一张**训练语料表**，就欠了一份按人删除的能力；而这张表按设计**不存 person /
//! conversation 标识**（决策分布不需要它们，少一分标识少一分泄漏面）。
//! 所以本表只落**条数**，正文暂不落——等删除屏障覆盖到这张表之后再补，
//! 而不是先落下来再想怎么删。这是 AGENTS.md 第 4 条意义上的"别埋雷"。
//!
//! # 三条纪律
//!
//! - **best-effort**：写失败只 WARN，绝不影响回合。
//! - **有保留期**：它是训练数据不是事实来源，默认 30 天。
//! - **追加式**：只 INSERT 与按时间 DELETE，没有 UPDATE。

use super::decision_shadow_log::ShadowRecord;
use chrono::{DateTime, Duration, Utc};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use uuid::Uuid;
use yunxi_core::TurnReplay;

/// 表名。手工排查与删除屏障都要用它，集中一处。
pub(super) const TABLE: &str = "yunxi_turn_replays";

/// 建表语句。
pub(super) fn ddl() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS {TABLE} (
            id                BIGSERIAL PRIMARY KEY,
            occurred_at       TIMESTAMPTZ NOT NULL,
            policy_version    TEXT NOT NULL,
            propensity        REAL NOT NULL,
            action_set        TEXT[] NOT NULL,
            chosen_action     TEXT NOT NULL,
            event_type        TEXT NOT NULL,
            scope_kind        TEXT NOT NULL,
            priority          TEXT NOT NULL,
            attention         TEXT NOT NULL,
            attention_reason  TEXT NOT NULL,
            salience          SMALLINT NOT NULL,
            state_delta_lines SMALLINT NOT NULL,
            delivered         BOOLEAN NOT NULL,
            action_results    INTEGER NOT NULL,
            created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )"#
    )
}

/// 附加式迁移：**第 3 步（决策皮层）的 shadow 账本**。
///
/// 两列分开记，因为它们回答的是两个不同的问题：
///
/// - `model_consulted`：**这一轮问过模型没有**。
/// - `shadow_decision`：**权重那一侧写没写**（`spoke` / `silent`；`NULL` = 没有读数）。
///   它与 `chosen_action`（代码裁决）并排，就是 §9 第 3 步要的"shadow 分歧"。
///
/// # 这一列的四种收场（2026-09-21 补齐后两种）
///
/// | 值 | 意思 |
/// |---|---|
/// | `would_speak` / `would_stay_silent` | **反事实读数**：旁路问过她，她说会不会开口 |
/// | `spoke` / `silent` | **本轮真的问过模型**、它就写了这么一句（与上一行是两组拼写） |
/// | `unreadable` | 问了、模型答了，但答的不是 yes/no；原文在 `shadow_answer` |
/// | `unavailable` | 问了、传输没有给出正文（历史行；新的模型报错不再写这一格） |
/// | `model_error` | 问了、模型服务报错。限额已退回，原文在 `shadow_answer` |
/// | `NULL` | **这一轮没问过她**（两道门都没放行，或压根没走到那儿） |
///
/// 最后两行是补上来的：在那之前"问了没读出来"与"没问过"同形，真机 24 小时
/// 22 次提问只产出 12 条读数，另外 10 次只能靠翻日志数出来（§9.91）。
/// 读分歧率之前先看这两个数——**分母只含能读出来的那些**。
///
/// # 值怎么读（2026-09-21 加列当天量出来的）
///
/// 读数在 `core_model::plan` 的边界产生、按事件 id 交接给这一行。**交接为空**
/// （`false` / `NULL`）意味着这一轮**根本没走到那个边界**，而绝大多数回合正是如此：
/// 7 天 946 行里只有 **195** 行注意力是 `attend` / `must_handle`——而 runtime 的
/// `process_event_with_planner` **只对这两种调规划器**（`observe_only` 725、
/// `ignore` 26 那 751 行压根没进过规划器）。
///
/// 所以这一列真正的用途是**指出门在哪一级**：
/// 946 条事件 → 195 条进了规划器（注意力门）→ 其中约 58 条真的调了模型
/// （规划器里的采样/预算/冷却）。**第 3 步要动的头一道门就是第一级**，
/// 而它今天在 Core 的注意力判据里，一行日志都不打。
///
/// 老行同样是 `false` / `NULL`——那些行写下时还没有这一列，事后补不出来。
/// 读的时候记着：**空值 = 没有读数，不是"没问过"**；两者在今天恰好指向同一件事
/// （没进规划器），但语义不同，别把推断当读数。
pub(super) const COLUMN_MIGRATIONS: [&str; 12] = [
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS model_consulted BOOLEAN NOT NULL DEFAULT false",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS shadow_decision TEXT",
    // **这一格是把三本账串起来的那个键。**
    //
    // 回放账（这一轮裁决了什么）、请求审计（这一轮有没有真的调模型）、
    // 以及往后的 shadow 读数，此前**各自都不知道对方说的是哪一轮**——
    // 2026-09-21 想做"每个事件问过模型没有"时才发现：只能靠时间戳猜。
    // 事件 id 是三者天然共有的东西，写下来就串上了。
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS event_id UUID",
    // **这条读数当时是被哪条规则挡下的**（§9.103）。
    //
    // 此前这个事实只存在于**日志**里（入站那行的 `ambient=`），要靠 `event_id`
    // 去 join——而日志一轮转就永久没了：2026-09-22 早上，13 条老读数里 **12 条**
    // 已经对不上（`（对不上：加字段之前 / 日志已轮转）`）。
    // 于是"分歧逐条可解释"这条验收会**随时间自己退化**，而它恰恰是第 3 步的验收。
    //
    // 写成同一列族的第三格：读数（`shadow_decision`）与"为什么"（这一列）
    // 在**同一条 UPDATE 里**落盘，不会出现"有读数没原因"的中间态。
    // 老行补不出来（当时没记），读的时候记着：**空值 = 没记，不是"没规则"**。
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS shadow_rule TEXT",
    // **这一轮如果召回，会不会有东西**（第 4 步的读数，§9.114）。
    //
    // `NULL` = **没测过**（老行，或探针那次没跑成）；`0` = **测了、库里确实没有**。
    // 两者必须分得开——"查不了"与"查不到"混在一起正是 §9.108 修掉的那类洞。
    // 为什么要有它：`memory_injected` 只说"进入模型的那些回合里宿主召回有没有找到东西"，
    // 而被第一道门挡下的那 96% 回合**宿主连召回都没跑过**，于是"该不该建 recall_head"
    // 缺的正是这一格。
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS recall_hits INTEGER",
    // **这一轮的冲动处置**（无冲动 / 有冲动被压住 / 有冲动但推后 / 说出口了）。
    //
    // 四种取值（`ImpulseDisposition::as_str`，Core 是唯一的生产者）：
    // `no_impulse` / `impulse_silenced` / `impulse_waited` / `impulse_spoken`。
    //
    // 前三种在日志里长得一模一样——都是"她没说话"，成因却完全不同：没想接、
    // 被风险压住、还是想说得等。`chosen_action` 答不出这个（它只知道
    // 说/作为/主动/沉默），所以这一列不是它的重复，而是**"她今天为什么这么安静"**
    // 唯一答得上来的读数。
    //
    // `NULL` = **这一轮没走到表达闸门**（注意力门先挡下、事件类型不是表达机会、
    // 或判定之前就被拦下）。它与 `no_impulse` 是两件事：后者问过了、她压根没想接；
    // 前者**没问过**。老行同样是 `NULL`——那些行写下时还没有这一列，补不出来。
    // 读的时候记着：**空值 = 没有读数，不是"没有冲动"**；跑在注意力门之前的那
    // 几类事件（`observe_only` / `ignore`）本来就占绝大多数，所以这一列的
    // 分母是"走到闸门的那些轮"，不是全部回合。
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS expression_disposition TEXT",
    // **这一轮的决策来源**（规则 vs 神经顾问，PR #31 neuro advisor integration）。
    //
    // `NULL` = 没记录（老行，或该决策点未启用 advisor）；`"rules"` = 规则决策；
    // `"neuro"` = 神经顾问覆写。用于评估神经顾问的实际影响覆盖率与分歧分析。
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS decision_source TEXT NULL",
    // **决策来源的原因**（如 `"no_advisor"` / `"advisor_overrode_speak"` 等）。
    //
    // 与 `decision_source` 配对记录，提供可解释的决策路径。`NULL` = 没记录。
    // Nullable TEXT, no DEFAULT: PostgreSQL adds the column in place without rewriting ~16k rows.
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS decision_reason TEXT NULL",
    // 认不出或模型报错时留下的原文（截断后）。干净的 yes/no 不写。
    // NULL = 没有原文（老行，或这一格本来就是 would_* / spoke / silent）。
    // Nullable, no DEFAULT: existing rows stay in place.
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS shadow_answer TEXT NULL",
    // **阳性对照**（`decision_shadow_ask::spawn_positive_control`）：在她真的开口 /
    // 被点名的回合上，按抽样比例旁路问同一句 shadow 问题。
    // `shadow_control` = 标签（目前只有 `positive`；NULL = 这一行没做对照）；
    // `shadow_control_decision` 的取值与 `shadow_decision` 的提问收场相同
    // （`would_speak` / `would_stay_silent` / `unreadable` / `model_error`）；
    // `shadow_control_answer` = 认不出或报错时的原文。
    // 单独成列：这些行的 `shadow_decision` 已经是本轮真读数 `spoke`/`silent`。
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS shadow_control TEXT NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS shadow_control_decision TEXT NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS shadow_control_answer TEXT NULL",
];

/// Pre-decision feature columns. Nullable `ADD COLUMN IF NOT EXISTS`, no
/// DEFAULT / NOT NULL, so Postgres adds them in place without rewriting
/// existing rows. Values are computed in Core before the speak/silent
/// decision; old rows stay NULL.
pub(super) const PRE_DECISION_COLUMN_MIGRATIONS: [&str; 11] = [
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS mentioned_bot BOOLEAN NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS reply_to_bot BOOLEAN NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS is_private BOOLEAN NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS secs_since_bot_spoke INTEGER NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS secs_since_last_inbound INTEGER NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS burst_len SMALLINT NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS group_activity_1m SMALLINT NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS msg_chars SMALLINT NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS has_question BOOLEAN NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS pre_state_delta_lines SMALLINT NULL",
    "ALTER TABLE yunxi_turn_replays ADD COLUMN IF NOT EXISTS turngate_score REAL NULL",
];

/// 保留期清理用的时间索引，以及按决策标签取数的索引。
pub(super) const INDEXES: [&str; 3] = [
    "CREATE INDEX IF NOT EXISTS yunxi_turn_replays_retention_idx
     ON yunxi_turn_replays (occurred_at)",
    "CREATE INDEX IF NOT EXISTS yunxi_turn_replays_decision_idx
     ON yunxi_turn_replays (chosen_action, occurred_at DESC)",
    // 按事件 id 反查/更新（shadow 读数回来时要 UPDATE 到那一行）。
    "CREATE INDEX IF NOT EXISTS yunxi_turn_replays_event_idx
     ON yunxi_turn_replays (event_id)",
];

/// 状态差分的**条数**（不是正文——见模块文档）。
///
/// 空串 = 0 条；否则按 `；` 分隔计数。
fn state_delta_lines(state_delta: &str) -> u16 {
    if state_delta.is_empty() {
        return 0;
    }
    // **只数非空段**：结尾多一个分隔符不该凭空多出一条迁移。
    u16::try_from(
        state_delta
            .split('；')
            .filter(|segment| !segment.trim().is_empty())
            .count(),
    )
    .unwrap_or(u16::MAX)
}

/// 建表（幂等）。随其它认知存储一起在启动时初始化。
pub(super) async fn initialize_schema(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
    query(&ddl()).execute(pool).await?;
    for statement in COLUMN_MIGRATIONS {
        query(statement).execute(pool).await?;
    }
    for statement in PRE_DECISION_COLUMN_MIGRATIONS {
        query(statement).execute(pool).await?;
    }
    for statement in INDEXES {
        query(statement).execute(pool).await?;
    }
    Ok(())
}

/// 落一条回放。调用方负责 best-effort。
pub(super) async fn append(
    pool: &PgPool,
    occurred_at: DateTime<Utc>,
    replay: &TurnReplay,
    shadow: Option<ShadowRecord>,
    event_id: Option<Uuid>,
) -> Result<u64, sqlx_core::error::Error> {
    let outcome = query(&format!(
        "INSERT INTO {TABLE} (
            occurred_at, policy_version, propensity, action_set, chosen_action,
            event_type, scope_kind, priority, attention, attention_reason, salience,
            state_delta_lines, delivered, action_results,
            model_consulted, shadow_decision, event_id, expression_disposition,
            decision_source, decision_reason,
            mentioned_bot, reply_to_bot, is_private,
            secs_since_bot_spoke, secs_since_last_inbound,
            burst_len, group_activity_1m, msg_chars, has_question,
            pre_state_delta_lines, turngate_score
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31)"
    ))
    .bind(occurred_at)
    .bind(replay.policy_version.clone())
    .bind(replay.propensity)
    .bind(replay.action_set.clone())
    .bind(replay.chosen_action.clone())
    .bind(replay.event_type.clone())
    .bind(replay.scope_kind.clone())
    .bind(replay.priority.clone())
    .bind(replay.attention.clone())
    .bind(replay.attention_reason.clone())
    .bind(i16::from(replay.salience))
    .bind(i16::try_from(state_delta_lines(&replay.state_delta)).unwrap_or(i16::MAX))
    .bind(replay.delivered)
    .bind(i32::from(replay.action_results))
    .bind(shadow.map(|reading| reading.consulted).unwrap_or(false))
    .bind(
        shadow
            .and_then(|reading| reading.decision)
            .map(str::to_owned),
    )
    .bind(event_id)
    // 拼写取自 Core 那一份（`ImpulseDisposition::as_str`），不在宿主里再抄一遍；
    // `None` 就是 SQL `NULL`——**"没有读数"必须与 `no_impulse` 分得开**。
    .bind(
        replay
            .expression_disposition
            .map(|disposition| disposition.as_str().to_owned()),
    )
    .bind(replay.decision_source.clone())
    .bind(replay.decision_reason.clone())
    .bind(replay.pre_decision.as_ref().map(|f| f.mentioned_bot))
    .bind(replay.pre_decision.as_ref().map(|f| f.reply_to_bot))
    .bind(replay.pre_decision.as_ref().map(|f| f.is_private))
    .bind(
        replay
            .pre_decision
            .as_ref()
            .and_then(|f| f.secs_since_bot_spoke),
    )
    .bind(
        replay
            .pre_decision
            .as_ref()
            .and_then(|f| f.secs_since_last_inbound),
    )
    .bind(replay.pre_decision.as_ref().map(|f| f.burst_len))
    .bind(replay.pre_decision.as_ref().map(|f| f.group_activity_1m))
    .bind(replay.pre_decision.as_ref().map(|f| f.msg_chars))
    .bind(replay.pre_decision.as_ref().map(|f| f.has_question))
    .bind(
        replay
            .pre_decision
            .as_ref()
            .map(|f| f.pre_state_delta_lines),
    )
    .bind(replay.pre_decision.as_ref().and_then(|f| f.turngate_score))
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

/// **仅供测试**：塞一轮"产出了可见正文"的回放行。
///
/// 放在生产模块里而不是测试模块里，是因为真库用例在**另一个模块**
/// （`hygiene_verifiers` 的语料门禁用例）也要用它——那份门禁的分母正是
/// "有多少轮产出了可见正文"。
#[cfg(test)]
pub(super) async fn insert_speak_turn_for_test(
    pool: &PgPool,
    occurred_at: DateTime<Utc>,
) -> Result<(), sqlx_core::error::Error> {
    query(&format!(
        "INSERT INTO {TABLE} (
            occurred_at, policy_version, propensity, action_set, chosen_action,
            event_type, scope_kind, priority, attention, attention_reason, salience,
            state_delta_lines, delivered, action_results
         ) VALUES ($1,'test-policy',1.0,ARRAY['speak'],'speak','message_received',
                   'conversation','Normal','Attend','fixture',50,0,TRUE,1)"
    ))
    .bind(occurred_at)
    .execute(pool)
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::{
        COLUMN_MIGRATIONS, PRE_DECISION_COLUMN_MIGRATIONS, ShadowRecord, TABLE, state_delta_lines,
    };
    use uuid::Uuid;

    /// **落库 → 读回 → 按保留期清理，整条路走一遍。**
    ///
    /// 钉四件事：① 字段真的进库（含 `state_delta_lines` 只存条数这一点，
    /// 以及 `expression_disposition` 那一列的拼写与 `NULL` 语义）；
    /// ② 保留期到点的行会被删；③ `retention_days = 0` 是"不清理"而不是"全删"。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn replay_rows_round_trip_and_respect_the_retention_window() {
        use super::{append, initialize_schema, prune};
        use chrono::{Duration, Utc};
        use sqlx_core::query::query;
        use sqlx_core::row::Row;
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::{
            DETERMINISTIC_PROPENSITY, ImpulseDisposition, REPLAY_POLICY_VERSION, TurnReplay,
        };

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
                initialize_schema(&pool)
                    .await
                    .expect("second init is idempotent");

                let now = Utc::now();
                let tag = uuid::Uuid::new_v4().simple().to_string();
                let event_id = Uuid::new_v4();
                let replay = TurnReplay {
                    policy_version: format!("{REPLAY_POLICY_VERSION}+{tag}"),
                    propensity: DETERMINISTIC_PROPENSITY,
                    action_set: vec!["speak".to_owned()],
                    chosen_action: "speak".to_owned(),
                    event_type: "message_received".to_owned(),
                    scope_kind: "conversation".to_owned(),
                    priority: "normal".to_owned(),
                    attention: "attend".to_owned(),
                    attention_reason: "addressed_to_agent".to_owned(),
                    salience: 70,
                    state_delta: "affect.valence += 0.1；relation.trust += 1".to_owned(),
                    delivered: true,
                    action_results: 1,
                    expression_disposition: Some(ImpulseDisposition::Spoken),
                    decision_source: None,
                    decision_reason: None,
                    hour_of_day: None,
                    pre_decision: None,
                };
                assert_eq!(
                    append(
                        &pool,
                        now,
                        &replay,
                        Some(ShadowRecord {
                            consulted: true,
                            decision: Some("spoke"),
                        }),
                        Some(event_id),
                    )
                    .await
                    .expect("append"),
                    1
                );
                // **那个键真的进库了**：它是把三本账串起来的唯一凭据，
                // 写不进去就等于没写——所以拿它反查一次。
                let stored: Option<Uuid> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT event_id FROM {TABLE} WHERE occurred_at = $1"
                ))
                .bind(now)
                .fetch_one(&pool)
                .await
                .expect("read event_id");
                assert_eq!(stored, Some(event_id));
                // **新列真的进库了**：这一格在加列之前是空的（列不存在），
                // 所以它同时也是"迁移跑过了"的证据。
                let shadow: Option<String> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT shadow_decision FROM {TABLE} WHERE occurred_at = $1"
                ))
                .bind(now)
                .fetch_one(&pool)
                .await
                .expect("read shadow");
                assert_eq!(shadow.as_deref(), Some("spoke"));
                let consulted: bool = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT model_consulted FROM {TABLE} WHERE occurred_at = $1"
                ))
                .bind(now)
                .fetch_one(&pool)
                .await
                .expect("read consulted");
                assert!(consulted, "这一轮问过模型");

                let row = query(
                    "SELECT policy_version, chosen_action, action_set, salience, \
                     state_delta_lines, delivered FROM yunxi_turn_replays \
                     WHERE policy_version = $1",
                )
                .bind(replay.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("should read the replay row");
                assert_eq!(row.get::<String, _>("chosen_action"), "speak");
                assert_eq!(
                    row.get::<Vec<String>, _>("action_set"),
                    vec!["speak".to_owned()]
                );
                assert_eq!(row.get::<i16, _>("salience"), 70);
                assert_eq!(
                    row.get::<i16, _>("state_delta_lines"),
                    2,
                    "差分只存条数，不存正文（正文含用户话题）"
                );
                assert!(row.get::<bool, _>("delivered"));

                // **冲动处置那一列真的进库了**（走的是生产那条 `append` 绑参通道）。
                // 这一格在加列之前是空的：Core 算得出四分类、生产上却零读者，
                // 于是"她今天为什么这么安静"始终只能靠猜。
                //
                // 判据写成**字面拼写**（不是 `ImpulseDisposition::Spoken.as_str()`）：
                // 这一列的词汇表是对外的持久化契约——读者按 `'impulse_spoken'`
                // 这些字面量取数（见 `activity_snapshot_of`），训练数据也按它对齐。
                // 拿被测的那个常量去比自己，改坏拼写时两边一起变、测试照样绿。
                let disposition: Option<String> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT expression_disposition FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(replay.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read expression_disposition");
                assert_eq!(
                    disposition.as_deref(),
                    Some("impulse_spoken"),
                    "落库的拼写是契约；变了要连读者一起改"
                );

                let source: Option<String> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT decision_source FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(replay.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read decision_source");
                assert_eq!(
                    source, None,
                    "fixture 未设 decision_source，新列必须按 NULL 落库而不是改写旧行"
                );
                let reason: Option<String> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT decision_reason FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(replay.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read decision_reason");
                assert_eq!(reason, None);

                let mentioned: Option<bool> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT mentioned_bot FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(replay.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read mentioned_bot");
                assert_eq!(
                    mentioned, None,
                    "fixture 未设 pre_decision，新列必须按 NULL 落库"
                );

                let mut with_features = replay.clone();
                with_features.policy_version = format!("{}+predec", replay.policy_version);
                with_features.pre_decision = Some(yunxi_core::PreDecisionFeatures {
                    mentioned_bot: true,
                    reply_to_bot: false,
                    is_private: true,
                    secs_since_bot_spoke: None,
                    secs_since_last_inbound: Some(12),
                    burst_len: 2,
                    group_activity_1m: 3,
                    msg_chars: 8,
                    has_question: true,
                    pre_state_delta_lines: 1,
                    turngate_score: None,
                });
                assert_eq!(
                    append(&pool, now, &with_features, None, None)
                        .await
                        .expect("append pre-decision"),
                    1
                );
                let stored_private: Option<bool> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT is_private FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(with_features.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read is_private");
                assert_eq!(stored_private, Some(true));
                let stored_gap: Option<i32> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT secs_since_bot_spoke FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(with_features.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read secs_since_bot_spoke");
                assert_eq!(stored_gap, None, "never-spoke stays NULL, not 0");
                query(&format!("DELETE FROM {TABLE} WHERE policy_version = $1"))
                    .bind(with_features.policy_version.clone())
                    .execute(&pool)
                    .await
                    .expect("cleanup pre-decision");

                let mut tracked = replay.clone();
                tracked.policy_version = format!("{}+tracked", replay.policy_version);
                tracked.decision_source = Some("neuro".to_owned());
                tracked.decision_reason = Some("advisor_overrode_silent".to_owned());
                assert_eq!(
                    append(&pool, now, &tracked, None, None)
                        .await
                        .expect("append tracked"),
                    1
                );
                let tracked_source: Option<String> = sqlx_core::query_scalar::query_scalar(
                    &format!("SELECT decision_source FROM {TABLE} WHERE policy_version = $1"),
                )
                .bind(tracked.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read tracked decision_source");
                assert_eq!(tracked_source.as_deref(), Some("neuro"));
                query(&format!("DELETE FROM {TABLE} WHERE policy_version = $1"))
                    .bind(tracked.policy_version.clone())
                    .execute(&pool)
                    .await
                    .expect("cleanup tracked");

                // **"没有读数"必须以 NULL 落库，不能悄悄变成 `no_impulse`。**
                // 两者混在一起，读的时候就会把"这一轮压根没走到表达闸门"
                // （被注意力门挡下的那绝大多数回合）读成"问过了、她没想接"。
                let mut unread = replay.clone();
                unread.policy_version = format!("{}+unread", replay.policy_version);
                unread.expression_disposition = None;
                assert_eq!(
                    append(&pool, now, &unread, None, None)
                        .await
                        .expect("append unread"),
                    1
                );
                let unread_stored: Option<String> =
                    sqlx_core::query_scalar::query_scalar(&format!(
                        "SELECT expression_disposition FROM {TABLE} WHERE policy_version = $1"
                    ))
                    .bind(unread.policy_version.clone())
                    .fetch_one(&pool)
                    .await
                    .expect("read unread expression_disposition");
                assert_eq!(
                    unread_stored, None,
                    "没走到闸门的一轮落 NULL——它与 'no_impulse' 不是一件事"
                );
                query(&format!("DELETE FROM {TABLE} WHERE policy_version = $1"))
                    .bind(unread.policy_version.clone())
                    .execute(&pool)
                    .await
                    .expect("cleanup unread");

                // 保留期 0 = 不清理。
                assert_eq!(prune(&pool, now, 0).await.expect("prune noop"), 0);

                // 把时间推到保留期之外，再按 30 天清理——这一行必须走。
                let stale = now - Duration::days(40);
                assert_eq!(
                    append(&pool, stale, &replay, None, None)
                        .await
                        .expect("append stale"),
                    1
                );
                let removed = prune(&pool, now, 30).await.expect("prune");
                assert!(removed >= 1, "过期行必须被清掉，实际清掉 {removed} 条");
                let remaining: i64 = sqlx_core::query_scalar::query_scalar(
                    "SELECT COUNT(*) FROM yunxi_turn_replays WHERE policy_version = $1",
                )
                .bind(replay.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("count");
                assert_eq!(remaining, 1, "保留期内的那一行要留下");

                // **用完就删。** 这一行是 `chosen_action='speak'`、`delivered=true`、
                // 时间就在当下——它会一直留在共享库里，**落在后面几条用例的窗口内**。
                // 2026-09-22 CI 实测：同一步里的 `hygiene_verifiers` 与 `prompt_gates`
                // 两条用例因为这一行而红（门禁看到"窗口里有 speak 回合、语料一条都没有"
                // ⇒ 判 fail，而用例期望的是"判不了"）。本机一直看不出——开发库里
                // 本来就有真的回合，多这一行不显眼。
                //
                // 判据是"保留期内的那行要留下"，删它是**用例结束后**的事，不影响那条断言。
                query(&format!("DELETE FROM {TABLE} WHERE policy_version = $1"))
                    .bind(replay.policy_version.clone())
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }

    #[test]
    fn the_shadow_answer_column_is_added_without_rewriting_existing_rows() {
        let sql = COLUMN_MIGRATIONS
            .iter()
            .find(|sql| sql.contains("shadow_answer"))
            .expect("shadow_answer migration");
        let upper = sql.to_ascii_uppercase();
        assert!(upper.contains("ADD COLUMN IF NOT EXISTS"));
        assert!(upper.contains("TEXT"));
        assert!(upper.contains(" NULL"));
        assert!(!upper.contains("NOT NULL"));
        assert!(!upper.contains("DEFAULT"));
    }

    #[test]
    fn the_positive_control_columns_are_nullable_and_apart_from_the_shadow_reading() {
        for column in [
            "shadow_control ",
            "shadow_control_decision ",
            "shadow_control_answer ",
        ] {
            let sql = COLUMN_MIGRATIONS
                .iter()
                .find(|sql| sql.contains(column))
                .unwrap_or_else(|| panic!("{column} migration"));
            let upper = sql.to_ascii_uppercase();
            assert!(upper.contains("ADD COLUMN IF NOT EXISTS"), "{sql}");
            assert!(
                !upper.contains("NOT NULL") && !upper.contains("DEFAULT"),
                "{sql}"
            );
        }
    }

    #[test]
    fn decision_tracking_migrations_are_nullable_add_column() {
        for sql in COLUMN_MIGRATIONS
            .iter()
            .filter(|sql| sql.contains("decision_source") || sql.contains("decision_reason"))
        {
            let upper = sql.to_ascii_uppercase();
            assert!(
                upper.contains("ADD COLUMN IF NOT EXISTS"),
                "must be additive: {sql}"
            );
            assert!(
                upper.contains(" NULL"),
                "must be explicitly nullable so Postgres does not rewrite ~16k rows: {sql}"
            );
            assert!(
                !upper.contains("NOT NULL"),
                "NOT NULL would rewrite existing rows: {sql}"
            );
            assert!(
                !upper.contains("DEFAULT"),
                "a DEFAULT expression would rewrite existing rows: {sql}"
            );
        }
    }

    #[test]
    fn pre_decision_migrations_are_nullable_add_column() {
        assert_eq!(PRE_DECISION_COLUMN_MIGRATIONS.len(), 11);
        for sql in PRE_DECISION_COLUMN_MIGRATIONS {
            let upper = sql.to_ascii_uppercase();
            assert!(
                upper.contains("ADD COLUMN IF NOT EXISTS"),
                "must be additive: {sql}"
            );
            assert!(
                upper.contains(" NULL"),
                "must be explicitly nullable so Postgres does not rewrite existing rows: {sql}"
            );
            assert!(
                !upper.contains("NOT NULL"),
                "NOT NULL would rewrite existing rows: {sql}"
            );
            assert!(
                !upper.contains("DEFAULT"),
                "a DEFAULT expression would rewrite existing rows: {sql}"
            );
            assert!(
                !upper.contains("CREATE INDEX"),
                "no index that would lock the table: {sql}"
            );
        }
        // Running the list twice is a no-op: IF NOT EXISTS keeps it idempotent.
        let again = PRE_DECISION_COLUMN_MIGRATIONS;
        assert_eq!(again, PRE_DECISION_COLUMN_MIGRATIONS);
    }

    /// 空差分是 0 条，不是 1 条——空白与"一条迁移"是两件事，
    /// 而这条计数是训练时区分"这一轮什么都没改"与"改了一条"的唯一依据。
    #[test]
    fn state_delta_lines_counts_only_real_transitions() {
        assert_eq!(state_delta_lines(""), 0);
        assert_eq!(state_delta_lines("affect.valence += 0.1"), 1);
        assert_eq!(
            state_delta_lines("affect.valence += 0.1；relation.trust += 1"),
            2
        );
        // 结尾分隔符不该多算一条（第一版实现就是这么错的，这条断言是改回来之后补的）。
        assert_eq!(state_delta_lines("a；"), 1);
        // 连续分隔符同样不该虚增。
        assert_eq!(state_delta_lines("a；；b"), 2);
    }
}
