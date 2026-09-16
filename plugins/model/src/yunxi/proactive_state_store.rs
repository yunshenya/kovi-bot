//! 主动消息的**持久化限频账本**：全局冷却、每日上限、目标冷却、决策间隔。
//!
//! 为什么必须落库：这类状态不能放在普通记忆里——记忆达到容量上限时会被清理，
//! 也不能只放进程内（`bridge.rs` 的 `candidate_cooldown_secs` 就是进程内的），
//! 否则服务重启后冷却与"今天已经发过几条"一起归零，她会在重启后立刻再打扰一次。
//!
//! 表结构照搬 legacy 的 `kovi_bot_proactive_state`（原值照搬迁移，见
//! `memory_migration` 的 `bot-state` 子命令），只把 `state_key` 这串
//! `proactive:<scope>[:<id>]` 拆成 `(scope, scope_id)` 两列：字符串键在库里没法按
//! 作用域查询（"这个群还有没有冷却"要 `LIKE` 猜），而作用域是这张表唯一的谓词维度。
//! 编码在 [`encode_state_key`]／[`decode_state_key`] 里成对存在，并有用例钉住往返。

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;

/// 主动消息的持久化限频状态（与 legacy 一一对应）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProactiveState {
    pub last_decision_at: Option<DateTime<Local>>,
    pub last_sent_at: Option<DateTime<Local>>,
    pub day_key: String,
    pub daily_sent_count: u32,
}

impl ProactiveState {
    /// 指定日期那天已经主动发出了几条。
    ///
    /// `day_key` 不匹配就是 0：跨天时不能把昨天的计数算进今天（legacy 的写路径靠
    /// `CASE WHEN day_key = EXCLUDED.day_key` 达成同一件事，这里是读侧的同口径）。
    #[must_use]
    pub fn daily_count_for(&self, day_key: &str) -> u32 {
        if self.day_key == day_key {
            self.daily_sent_count
        } else {
            0
        }
    }
}

/// 全局作用域在库里的 `scope_id` 占位值。
///
/// **为什么不用 NULL**：这张表的主键是 `(scope, scope_id)`，而 PostgreSQL 的唯一
/// 约束默认把 NULL 当作互不相同——`(global, NULL)` 可以插进去无数行，`ON CONFLICT`
/// 也匹配不上，于是"全局只有一个冷却账本"这条不变量**根本不被数据库保证**（真机上
/// 第一次试就是这个报错）。用一个 QQ 号**不可能取到**的负数当占位，主键就是真的主键，
/// 也不必满仓写 `IS NOT DISTINCT FROM`。QQ 号恒为正，`i64::MIN` 不会撞上任何真实
/// 用户/群。（备选是 PG15+ 的 `NULLS NOT DISTINCT`，但 CI 之外还有更老的部署，
/// 不必要地抬高数据库版本门槛。）
pub const GLOBAL_SCOPE_ID: i64 = i64::MIN;

/// 一个限频状态键。
///
/// 三种作用域就是 legacy 那三种键形状：`proactive:global`、`proactive:<scope>:<id>`
/// （`group` / `private` / `main_admin`）。`scope_id` 对 `global` 为 [`GLOBAL_SCOPE_ID`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProactiveStateKey {
    pub scope: String,
    pub scope_id: Option<i64>,
}

impl ProactiveStateKey {
    #[must_use]
    pub fn new(scope: impl Into<String>, scope_id: Option<i64>) -> Self {
        Self {
            scope: scope.into(),
            scope_id,
        }
    }

    /// 落库用的 `scope_id`：`None`（全局）映到 [`GLOBAL_SCOPE_ID`]。
    #[must_use]
    pub fn storage_scope_id(&self) -> i64 {
        self.scope_id.unwrap_or(GLOBAL_SCOPE_ID)
    }

    /// 还原成 legacy 的字符串键（日志用）。
    #[cfg(test)]
    #[must_use]
    pub fn to_key(&self) -> String {
        match self.scope_id {
            Some(id) => format!("proactive:{}:{}", self.scope, id),
            None => format!("proactive:{}", self.scope),
        }
    }
}

/// 解析 legacy 的字符串键。`global` 之外必须带一个整数 id，否则解析失败——
/// 解析不出就不猜（同迁移器的口径），调用方按"没有这个键"处理。
///
/// 只有 `global` 可以不带 id：`proactive:group` 这种残缺形状会被拒绝，而不是被当成
/// 一个"没有 id 的 group"。
#[must_use]
pub fn decode_state_key(value: &str) -> Option<ProactiveStateKey> {
    let rest = value.strip_prefix("proactive:")?;
    match rest.split_once(':') {
        None => (rest == "global").then(|| ProactiveStateKey::new(rest, None)),
        Some((scope, id)) => id
            .parse::<i64>()
            .ok()
            .filter(|id| *id != GLOBAL_SCOPE_ID)
            .map(|id| ProactiveStateKey::new(scope, Some(id))),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PostgresProactiveStateStore {
    pool: PgPool,
}

impl PostgresProactiveStateStore {
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        // 列与 legacy 表逐列对应（只多拆了一个 scope 维度），迁移才能原值照搬。
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_proactive_states (
                scope TEXT NOT NULL,
                -- 全局行用 `GLOBAL_SCOPE_ID` 占位而不是 NULL：见该常量的注释。
                scope_id BIGINT NOT NULL,
                last_decision_at TIMESTAMPTZ,
                last_sent_at TIMESTAMPTZ,
                day_key TEXT NOT NULL DEFAULT '',
                daily_sent_count INTEGER NOT NULL DEFAULT 0 CHECK (daily_sent_count >= 0),
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (scope, scope_id)
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub(crate) async fn load(
        &self,
        key: &ProactiveStateKey,
    ) -> anyhow::Result<Option<ProactiveState>> {
        let Some(row) = query(
            "SELECT last_decision_at, last_sent_at, day_key, daily_sent_count
             FROM yunxi_proactive_states
             WHERE scope = $1 AND scope_id = $2",
        )
        .bind(&key.scope)
        .bind(key.storage_scope_id())
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(state_from_row(&row)?))
    }

    /// 记录一次主动决策和/或成功发送；所有键在**同一事务**里写入。
    ///
    /// 与 legacy 同语义：
    /// - `decision_key` 只推 `last_decision_at`（限制模型决策频率）；
    /// - `sent_keys` 同时更新 `last_sent_at` 与当日计数（跨天则计数重置为 1）。
    ///
    /// 分开写会让"重启后立刻又发一条"变成可能：全局键与目标键必须一起生效。
    pub(crate) async fn record(
        &self,
        decision_key: Option<&ProactiveStateKey>,
        sent_keys: &[ProactiveStateKey],
        occurred_at: DateTime<Local>,
    ) -> anyhow::Result<()> {
        let day_key = occurred_at.format("%Y-%m-%d").to_string();
        let mut unique_sent: Vec<&ProactiveStateKey> = Vec::with_capacity(sent_keys.len());
        for key in sent_keys {
            if !unique_sent.contains(&key) {
                unique_sent.push(key);
            }
        }
        let mut transaction = self.pool.begin().await?;
        if let Some(key) = decision_key {
            query(
                "INSERT INTO yunxi_proactive_states
                    (scope, scope_id, last_decision_at, day_key, daily_sent_count)
                 VALUES ($1, $2, $3, '', 0)
                 ON CONFLICT (scope, scope_id) DO UPDATE SET
                    last_decision_at = EXCLUDED.last_decision_at,
                    updated_at = NOW()",
            )
            .bind(&key.scope)
            .bind(key.storage_scope_id())
            .bind(occurred_at)
            .execute(&mut *transaction)
            .await?;
        }
        for key in unique_sent {
            query(
                "INSERT INTO yunxi_proactive_states
                    (scope, scope_id, last_sent_at, day_key, daily_sent_count)
                 VALUES ($1, $2, $3, $4, 1)
                 ON CONFLICT (scope, scope_id) DO UPDATE SET
                    last_sent_at = EXCLUDED.last_sent_at,
                    day_key = EXCLUDED.day_key,
                    daily_sent_count = CASE
                        WHEN yunxi_proactive_states.day_key = EXCLUDED.day_key
                            THEN yunxi_proactive_states.daily_sent_count + 1
                        ELSE 1
                    END,
                    updated_at = NOW()",
            )
            .bind(&key.scope)
            .bind(key.storage_scope_id())
            .bind(occurred_at)
            .bind(&day_key)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// 迁移用：把一个 legacy 状态键整行**原样**写进 Core 表（含计数与冷却时间）。
    ///
    /// 与 `record` 的区别：`record` 是"现在发生了一次发送"的增量语义，会把计数 +1；
    /// 迁移是"这行历史上就是这样"，必须逐值照搬。**不许重置**——`proactive:global`
    /// 迁移时可能已经是"今天已发 3 条"，写成默认值就漏掉了当天上限。
    ///
    /// 冲突时不覆盖更近的 Core 状态（按 `updated_at` 取新者）。
    #[allow(dead_code)] // 由离线迁移子命令调用；二进制与 lib 分开编译时 lib 侧看不到
    pub(crate) async fn upsert_from_legacy(
        &self,
        key: &ProactiveStateKey,
        state: &ProactiveState,
        legacy_updated_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let affected = query(
            "INSERT INTO yunxi_proactive_states
                (scope, scope_id, last_decision_at, last_sent_at, day_key, daily_sent_count,
                 updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (scope, scope_id) DO UPDATE SET
                last_decision_at = EXCLUDED.last_decision_at,
                last_sent_at = EXCLUDED.last_sent_at,
                day_key = EXCLUDED.day_key,
                daily_sent_count = EXCLUDED.daily_sent_count,
                updated_at = EXCLUDED.updated_at
             WHERE yunxi_proactive_states.updated_at < EXCLUDED.updated_at",
        )
        .bind(&key.scope)
        .bind(key.storage_scope_id())
        .bind(state.last_decision_at)
        .bind(state.last_sent_at)
        .bind(&state.day_key)
        .bind(i32::try_from(state.daily_sent_count).unwrap_or(i32::MAX))
        .bind(legacy_updated_at)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }
}

fn state_from_row(row: &sqlx_postgres::PgRow) -> anyhow::Result<ProactiveState> {
    Ok(ProactiveState {
        last_decision_at: row
            .try_get::<Option<DateTime<Utc>>, _>("last_decision_at")?
            .map(|value| value.with_timezone(&Local)),
        last_sent_at: row
            .try_get::<Option<DateTime<Utc>>, _>("last_sent_at")?
            .map(|value| value.with_timezone(&Local)),
        day_key: row.try_get("day_key")?,
        daily_sent_count: u32::try_from(row.try_get::<i32, _>("daily_sent_count")?)
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::{ProactiveState, ProactiveStateKey, decode_state_key};

    /// 线上真实存在的键形状都必须能解析回来（迁移按这些键搬）。
    #[test]
    fn every_production_state_key_round_trips() {
        for raw in [
            "proactive:global",
            "proactive:main_admin:3052405886",
            "proactive:private:3052405886",
            "proactive:group:641996763",
        ] {
            let key = decode_state_key(raw).expect("线上键形状应当解析成功");
            assert_eq!(key.to_key(), raw, "解码再编码必须回到原样");
        }
    }

    #[test]
    fn unparsable_keys_are_rejected_instead_of_guessed() {
        for raw in [
            "global",
            "proactive",
            "proactive:group:",
            "proactive:group:abc",
            "",
        ] {
            assert_eq!(decode_state_key(raw), None, "{raw} 不该被猜出一个归属");
        }
    }

    #[test]
    fn globals_have_no_scope_id_and_named_scopes_do() {
        assert_eq!(
            decode_state_key("proactive:global"),
            Some(ProactiveStateKey::new("global", None))
        );
        assert_eq!(
            decode_state_key("proactive:group:641996763"),
            Some(ProactiveStateKey::new("group", Some(641996763)))
        );
    }

    /// 跨天时昨天的计数不算今天：否则重启后当天上限会被历史计数误判成已达上限。
    #[test]
    fn daily_count_is_scoped_to_the_day_key() {
        let state = ProactiveState {
            day_key: "2026-09-16".to_string(),
            daily_sent_count: 3,
            ..ProactiveState::default()
        };
        assert_eq!(state.daily_count_for("2026-09-16"), 3);
        assert_eq!(state.daily_count_for("2026-09-17"), 0);
    }
}
