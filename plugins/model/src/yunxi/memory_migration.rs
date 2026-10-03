//! legacy 记忆库的**离线**迁移与留档工具（`yunxi-memory-migrate`）。
//!
//! **现状（2026-09-16 之后）**：生产上那批 `kovi_bot_*` 记忆表已经归档并 `DROP`
//! （见 `docs/legacy-memory-retirement-runbook.md`），所以这个模块**不是运行时路径**
//! ——它只在离线二进制里被调用，不影响任何线上行为。留着有两个理由：
//!
//! 1. 它是那次不可逆操作的可审计依据：`yunxi_memory_migration_batches` /
//!    `_items` 两张账本记录了"哪条旧记忆搬到了哪个新 id"，而回放（`rollback`）与
//!    再校验（`validate`）需要这套代码；
//! 2. `bot-state` 与 `export-unowned` 在新部署上仍有意义（Core 空表时搬状态、
//!    归档留档）。
//!
//! **`export-unowned` 的清单守卫是"这一个实例"的实测值**（记忆 55 / 档案 8，见
//! `UNOWNED_PROFILES` 的注释）。换一个部署实例，这两个数字几乎一定不同——那时要
//! 先实测再改常量，**不要**为了让它跑起来去调宽守卫。

//! Explicit, non-destructive migration of legacy QQ memories into Memory v2.
//!
//! The runtime keeps the legacy table as a compatibility source. This module
//! is intentionally an offline service: every invocation processes one
//! bounded, auditable batch and never deletes a legacy row.

use super::legacy_payload::{BotPersonalityPayload, MemoryEntry, MemoryType};
use super::owner_lock;
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, SecondsFormat, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgPool, PgPoolOptions, Postgres};
use std::env;
use std::fs;
use std::path::PathBuf;
use uuid::Uuid;
use yunxi_core::{ConversationId, MemoryDraft, MemoryKind, MemoryScope, PersonId};

pub(crate) const DEFAULT_BATCH_SIZE: i64 = 500;
pub(crate) const MAX_BATCH_SIZE: i64 = 2_000;
const MIGRATION_VERSION: &str = "memory-v2-legacy-qq-v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackfillOptions {
    pub(crate) dry_run: bool,
    pub(crate) batch_size: i64,
    pub(crate) cursor: Option<String>,
}

impl Default for BackfillOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            batch_size: DEFAULT_BATCH_SIZE,
            cursor: None,
        }
    }
}

impl BackfillOptions {
    fn validate(self) -> Result<Self> {
        ensure!(
            (1..=MAX_BATCH_SIZE).contains(&self.batch_size),
            "batch-size must be between 1 and {MAX_BATCH_SIZE}"
        );
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemoryMigrationCommand {
    Backfill(BackfillOptions),
    Validate {
        batch_id: Option<Uuid>,
    },
    Rollback {
        batch_id: Uuid,
        dry_run: bool,
    },
    /// 档案类数据（用户档案 / 群档案 / 会话摘要）的迁移，见 [`ProfileBackfillReport`]。
    Profiles {
        dry_run: bool,
    },
    /// **她自己的状态**的迁移：legacy 的人格行 + 主动限频状态行 → Core 的两张新表。
    ///
    /// 与 `profiles` 同一套规矩（幂等、只读 legacy、不编造），但有一条额外的硬要求：
    /// **原值照搬、不许重置**。`proactive:global` 迁的时候可能已经是"今天已发 3 条"，
    /// 写成默认值就直接漏掉当天的上限与冷却。
    BotState {
        dry_run: bool,
    },
    /// 把**没有归属**的 legacy 数据导出留档到受限目录（口径 1）。
    ///
    /// 只读；不删任何东西。见 [`UnownedExportReport`]。
    ExportUnowned {
        directory: String,
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct BackfillReport {
    pub(crate) batch_id: Uuid,
    pub(crate) dry_run: bool,
    pub(crate) source_rows: u64,
    pub(crate) inserted_rows: u64,
    pub(crate) would_insert_rows: u64,
    pub(crate) already_present_rows: u64,
    pub(crate) mismatched_rows: u64,
    pub(crate) unresolved_rows: u64,
    pub(crate) invalid_rows: u64,
    pub(crate) comparison_rows: u64,
    pub(crate) content_hash: String,
    pub(crate) comparison_hash: String,
    pub(crate) cursor_start: Option<String>,
    pub(crate) cursor_end: Option<String>,
    pub(crate) has_more: bool,
}

/// 档案类数据迁移的报告。
///
/// 三样都要报「迁了 / 已存在 / 没归属 / 非法」四个数：退役 legacy 库是不可逆动作，
/// 动手之前必须能回答"有没有东西没搬过去"。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) struct ProfileBackfillReport {
    pub(crate) user_profiles_migrated: u64,
    pub(crate) user_profiles_existing: u64,
    pub(crate) user_profiles_unresolved: u64,
    pub(crate) user_profiles_invalid: u64,
    pub(crate) group_profiles_migrated: u64,
    pub(crate) group_profiles_existing: u64,
    pub(crate) group_profiles_unresolved: u64,
    pub(crate) group_profiles_invalid: u64,
    pub(crate) summaries_migrated: u64,
    pub(crate) summaries_existing: u64,
    pub(crate) summaries_unresolved: u64,
    pub(crate) summaries_invalid: u64,
}

impl ProfileBackfillReport {
    #[must_use]
    pub(crate) fn has_gaps(&self) -> bool {
        self.user_profiles_unresolved
            + self.user_profiles_invalid
            + self.group_profiles_unresolved
            + self.group_profiles_invalid
            + self.summaries_unresolved
            + self.summaries_invalid
            > 0
    }
}

/// "她自己的状态"迁移的报告。
///
/// 人格行与主动状态行**都要报"迁了没"**：前者决定她此刻的心情与三个水位，
/// 后者决定今天还能不能主动开口；两样漏掉一样，线上都是"她变了个人"。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) struct BotStateMigrationReport {
    pub(crate) personality_migrated: bool,
    pub(crate) personality_existing: bool,
    pub(crate) personality_missing: bool,
    pub(crate) proactive_states_migrated: u64,
    pub(crate) proactive_states_skipped_newer: u64,
    pub(crate) proactive_states_unparsable: u64,
}

impl BotStateMigrationReport {
    #[must_use]
    pub(crate) fn has_gaps(&self) -> bool {
        self.personality_missing || self.proactive_states_unparsable > 0
    }
}

/// 无归属数据导出的报告。
///
/// `memory_rows + profile_rows` 就是"这次留档了多少条"。三个计数**必须**与
/// §1.4 的清单对得上（55 + 9）：对不上说明口径漂了，导出会 fail-closed 而不是
/// 让你拿一份看起来完整、实际少了东西的档。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) struct UnownedExportReport {
    pub(crate) directory: String,
    pub(crate) memories_path: Option<String>,
    pub(crate) profiles_path: Option<String>,
    pub(crate) manifest_path: Option<String>,
    /// 全部 legacy 记忆行数（含可归属的）。用来证明"我们看过全表"。
    pub(crate) memory_rows_scanned: u64,
    /// 导出的无归属记忆行数。
    pub(crate) memory_rows: u64,
    pub(crate) memory_rows_unresolved: u64,
    pub(crate) memory_rows_invalid: u64,
    /// 全部 legacy 用户档案行数。
    pub(crate) profile_rows_scanned: u64,
    pub(crate) profile_rows: u64,
    pub(crate) profile_rows_resolved: u64,
    pub(crate) memory_content_hash: String,
    pub(crate) profile_content_hash: String,
    pub(crate) manifest_hash: String,
    pub(crate) dry_run: bool,
}

/// 一行 legacy 档案渲染成记忆正文的上限。
///
/// 与 `data_minimization` 同一口径：迁移不是"原样搬"，正文要收口——档案本来就是
/// 给人看的一小段摘要，几千字的情绪史没有迁移价值，还会挤占每轮召回的预算。
const PROFILE_CONTENT_CHARS: usize = 400;

/// §1.4 的清单：无归属记忆的条数。
///
/// 写死在代码里是**刻意的**：导出留档与"退役后丢弃"之间只隔一次人工确认，如果导出
/// 时口径悄悄变了（少了几条、或者多出几条），数量对不上要能立刻拦住——一份看起来
/// 完整、实际缺项的档比没有档更危险。口径若真的变了，改这个常量并说明原因。
const UNOWNED_MEMORY_ROWS: u64 = 55;
/// §1.4 的清单：无归属用户档案的份数。
///
/// **应为 8，不是文档里写的 9。** 2026-09-16 在生产实测：迁移器、`profiles --dry-run`
/// 的 `user_profiles_unresolved`、以及直接查库（139 总数 − 131 可归属）三条独立路径
/// 都给出 8，且列出的 8 个 QQ 号**没有任何一个**有 `yunxi_external_identities` 映射。
/// 文档那个 9 多半是写下之后又有一份补上了身份映射（`profiles` 会报 `migrated: 1`）。
///
/// 这个守卫的价值就在于它**拒绝了一个错数字**——把 9 当真会让留档永远跑不起来，
/// 而为了跑起来去改守卫（而不是改数据）正是它要防的事。实测值以运行迁移器的
/// 报告为准；数据再变就重新实测，不要凭记忆填。
const UNOWNED_PROFILES: u64 = 8;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ValidationReport {
    pub(crate) batch_id: Uuid,
    pub(crate) audited_rows: u64,
    pub(crate) matching_rows: u64,
    pub(crate) missing_rows: u64,
    pub(crate) changed_rows: u64,
    pub(crate) content_hash: String,
    pub(crate) comparison_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RollbackReport {
    pub(crate) batch_id: Uuid,
    pub(crate) dry_run: bool,
    pub(crate) deleted_rows: u64,
    pub(crate) skipped_changed_rows: u64,
    pub(crate) already_rolled_back: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct MemoryMigrationService {
    pool: PgPool,
    bot_state_store: std::sync::Arc<super::bot_state::PostgresBotStateStore>,
    proactive_state_store:
        std::sync::Arc<super::proactive_state_store::PostgresProactiveStateStore>,
}

impl MemoryMigrationService {
    pub(crate) fn new(
        pool: PgPool,
        bot_state_store: std::sync::Arc<super::bot_state::PostgresBotStateStore>,
        proactive_state_store: std::sync::Arc<
            super::proactive_state_store::PostgresProactiveStateStore,
        >,
    ) -> Self {
        Self {
            pool,
            bot_state_store,
            proactive_state_store,
        }
    }

    /// 把 legacy 的**档案类数据**搬进 Core：用户档案、群档案、会话摘要。
    ///
    /// 这三样是 `kovi_bot_memories` 之外**没有迁移目标**的数据（旧版管理器与后台
    /// "记忆"页在用）。退役 legacy 库之前必须先把它们搬过去，否则一删就永久丢失——
    /// 139 份用户档案是几个月的相处记录。
    ///
    /// 与记忆迁移同一套规矩：**幂等**（按 legacy 主键派生确定性 UUID +
    /// `ON CONFLICT DO NOTHING`，可重复跑）、**不编造归属**（QQ 号解析不出人/群的行
    /// 只记录不迁移）、**不改 legacy**（只读）。
    pub(crate) async fn backfill_profiles(&self, dry_run: bool) -> Result<ProfileBackfillReport> {
        let mut report = ProfileBackfillReport::default();
        let mut transaction = self.pool.begin().await?;

        // ---- 用户档案：QQ 号 → person 作用域 ----
        let rows = query("SELECT user_id, payload, updated_at FROM kovi_bot_user_profiles")
            .fetch_all(&mut *transaction)
            .await
            .context("read legacy kovi_bot_user_profiles")?;
        for row in rows {
            let user_id: i64 = row.try_get("user_id")?;
            let payload: Value = row.try_get("payload")?;
            let occurred_at: DateTime<Utc> = row.try_get("updated_at")?;
            match resolve_scope(&mut transaction, LegacyScopeHint::Person(user_id)).await? {
                None => report.user_profiles_unresolved += 1,
                Some(scope) => {
                    let content = render_user_profile(user_id, &payload);
                    let id = deterministic_profile_id("legacy-user-profile", user_id);
                    let inserted = upsert_profile_memory(
                        &mut transaction,
                        id,
                        scope,
                        MemoryKind::Profile,
                        &content,
                        PROFILE_IMPORTANCE,
                        &["legacy_user_profile"],
                        occurred_at,
                        dry_run,
                    )
                    .await?;
                    if inserted {
                        report.user_profiles_migrated += 1;
                    } else {
                        report.user_profiles_existing += 1;
                    }
                }
            }
        }

        // ---- 群档案：群号 → conversation 作用域 ----
        let rows = query("SELECT group_id, payload, updated_at FROM kovi_bot_group_profiles")
            .fetch_all(&mut *transaction)
            .await
            .context("read legacy kovi_bot_group_profiles")?;
        for row in rows {
            let group_id: i64 = row.try_get("group_id")?;
            let payload: Value = row.try_get("payload")?;
            let occurred_at: DateTime<Utc> = row.try_get("updated_at")?;
            match resolve_scope(&mut transaction, LegacyScopeHint::Group(group_id)).await? {
                None => report.group_profiles_unresolved += 1,
                Some(scope) => {
                    let content = render_group_profile(group_id, &payload);
                    let id = deterministic_profile_id("legacy-group-profile", group_id);
                    let inserted = upsert_profile_memory(
                        &mut transaction,
                        id,
                        scope,
                        MemoryKind::Profile,
                        &content,
                        PROFILE_IMPORTANCE,
                        &["legacy_group_profile"],
                        occurred_at,
                        dry_run,
                    )
                    .await?;
                    if inserted {
                        report.group_profiles_migrated += 1;
                    } else {
                        report.group_profiles_existing += 1;
                    }
                }
            }
        }

        // ---- 会话摘要：summary_key（`private:QQ` / `group:群号`）→ 对应作用域 ----
        let rows =
            query("SELECT summary_key, summary, updated_at FROM kovi_bot_conversation_summaries")
                .fetch_all(&mut *transaction)
                .await
                .context("read legacy kovi_bot_conversation_summaries")?;
        for row in rows {
            let key: String = row.try_get("summary_key")?;
            let summary: String = row.try_get("summary")?;
            let occurred_at: DateTime<Utc> = row.try_get("updated_at")?;
            let summary = summary.trim();
            if summary.is_empty() {
                report.summaries_invalid += 1;
                continue;
            }
            let hint = match parse_summary_key(&key) {
                Some(hint) => hint,
                None => {
                    report.summaries_invalid += 1;
                    continue;
                }
            };
            match resolve_scope(&mut transaction, hint).await? {
                None => report.summaries_unresolved += 1,
                Some(scope) => {
                    let id = deterministic_profile_id("legacy-summary", key.as_str());
                    let content = format!(
                        "[会话摘要] {}",
                        truncate_chars(summary, PROFILE_CONTENT_CHARS)
                    );
                    let inserted = upsert_profile_memory(
                        &mut transaction,
                        id,
                        scope,
                        MemoryKind::Conversation,
                        &content,
                        SUMMARY_IMPORTANCE,
                        &["legacy_summary"],
                        occurred_at,
                        dry_run,
                    )
                    .await?;
                    if inserted {
                        report.summaries_migrated += 1;
                    } else {
                        report.summaries_existing += 1;
                    }
                }
            }
        }

        if dry_run {
            transaction.rollback().await?;
        } else {
            transaction.commit().await?;
        }
        Ok(report)
    }

    /// **她自己的状态**：legacy 的人格行 + 主动限频状态行 → Core 的两张新表。
    ///
    /// 三条口径（用户明确指定）：
    /// 1. **原值照搬，不许重置**——主动状态里的 `day_key` / `daily_sent_count` /
    ///    `last_sent_at` 是"今天还能不能开口"的唯一依据，写成默认值等于放她当天
    ///    再打扰一遍；
    /// 2. 冲突按 `updated_at` 取新者——迁移是幂等的，重跑不会把 Core 里更新的状态
    ///    推回去；
    /// 3. 只读 legacy，不删不改。
    pub(crate) async fn migrate_bot_state(&self, dry_run: bool) -> Result<BotStateMigrationReport> {
        let mut report = BotStateMigrationReport::default();
        let mut transaction = self.pool.begin().await?;

        // ---- 人格行：`kovi_bot_personality` 只有 id = 1 一行 ----
        let personality_row =
            query("SELECT payload, updated_at FROM kovi_bot_personality WHERE id = 1")
                .fetch_optional(&mut *transaction)
                .await
                .context("read legacy kovi_bot_personality")?;
        match personality_row {
            None => report.personality_missing = true,
            Some(row) => {
                let payload: Value = row.try_get("payload")?;
                let legacy_updated_at: DateTime<Utc> = row.try_get("updated_at")?;
                // 旧行可能缺字段（更早的版本没有 `personality_traits`）：交给 serde
                // 默认值补，而不是让整次迁移失败——少一个装饰字段不该拦住退役。
                let legacy: BotPersonalityPayload = serde_json::from_value(payload)
                    .context("legacy personality payload 解析失败")?;
                let state = super::bot_state::BotPersonality {
                    current_mood: legacy.current_mood,
                    mood_intensity: legacy.mood_intensity,
                    energy_level: legacy.energy_level,
                    social_confidence: legacy.social_confidence,
                    curiosity_level: legacy.curiosity_level,
                    last_mood_change: legacy.last_mood_change,
                    personality_traits: legacy.personality_traits,
                }
                .bounded();
                let switched = if dry_run {
                    self.bot_state_would_overwrite(legacy_updated_at).await?
                } else {
                    self.bot_state_store
                        .upsert_from_legacy(&state, legacy_updated_at)
                        .await?
                };
                if switched {
                    report.personality_migrated = true;
                } else {
                    report.personality_existing = true;
                }
            }
        }

        // ---- 主动限频状态行：逐行原值照搬 ----
        let rows = query(
            "SELECT state_key, last_decision_at, last_sent_at, day_key, daily_sent_count, updated_at
             FROM kovi_bot_proactive_state ORDER BY state_key",
        )
        .fetch_all(&mut *transaction)
        .await
        .context("read legacy kovi_bot_proactive_state")?;
        for row in rows {
            let raw_key: String = row.try_get("state_key")?;
            let Some(key) = super::proactive_state_store::decode_state_key(&raw_key) else {
                // 解析不出作用域的键不猜（同 §1.4 的口径）：只记数，让人来看。
                report.proactive_states_unparsable += 1;
                continue;
            };
            let state = super::proactive_state_store::ProactiveState {
                last_decision_at: row
                    .try_get::<Option<DateTime<Utc>>, _>("last_decision_at")?
                    .map(|value| value.with_timezone(&chrono::Local)),
                last_sent_at: row
                    .try_get::<Option<DateTime<Utc>>, _>("last_sent_at")?
                    .map(|value| value.with_timezone(&chrono::Local)),
                day_key: row.try_get("day_key")?,
                daily_sent_count: u32::try_from(row.try_get::<i32, _>("daily_sent_count")?)
                    .unwrap_or_default(),
            };
            let legacy_updated_at: DateTime<Utc> = row.try_get("updated_at")?;
            let switched = if dry_run {
                self.proactive_state_would_overwrite(&key, legacy_updated_at)
                    .await?
            } else {
                self.proactive_state_store
                    .upsert_from_legacy(&key, &state, legacy_updated_at)
                    .await?
            };
            if switched {
                report.proactive_states_migrated += 1;
            } else {
                report.proactive_states_skipped_newer += 1;
            }
        }

        if dry_run {
            transaction.rollback().await?;
        } else {
            transaction.commit().await?;
        }
        Ok(report)
    }

    /// dry-run 版：Core 那行是否会被 legacy 覆盖（`updated_at` 更旧就写）。
    async fn bot_state_would_overwrite(&self, legacy_updated_at: DateTime<Utc>) -> Result<bool> {
        let current: Option<DateTime<Utc>> =
            query_scalar::<Postgres, DateTime<Utc>>("SELECT updated_at FROM yunxi_bot_state")
                .fetch_optional(&self.pool)
                .await?;
        Ok(current.is_none_or(|current| current < legacy_updated_at))
    }

    async fn proactive_state_would_overwrite(
        &self,
        key: &super::proactive_state_store::ProactiveStateKey,
        legacy_updated_at: DateTime<Utc>,
    ) -> Result<bool> {
        let current: Option<DateTime<Utc>> = query_scalar::<Postgres, DateTime<Utc>>(
            "SELECT updated_at FROM yunxi_proactive_states
             WHERE scope = $1 AND scope_id = $2",
        )
        .bind(&key.scope)
        .bind(key.storage_scope_id())
        .fetch_optional(&self.pool)
        .await?;
        Ok(current.is_none_or(|current| current < legacy_updated_at))
    }

    /// 口径 1：把**没有归属**的 legacy 数据导出留档到受限目录。
    ///
    /// "没有归属"用的是与 `backfill`／`profiles` **同一套**判定：记忆走
    /// `classify_scope` → `resolve_scope`，档案走 QQ → person 解析。这是刻意的——
    /// 导出集必须与迁移时"没能搬过去"的那批逐条一致，否则留的档不是那份数据。
    ///
    /// 输出三个文件（都在同一个受限目录里）：
    /// - `unowned_memories.jsonl`：每行一条记忆（原文 + 它为什么没归属）；
    /// - `unowned_user_profiles.jsonl`：每行一份用户档案原文；
    /// - `manifest.json`：计数、两批内容的 sha256、以及生成时间。
    ///
    /// 这几个文件是**用户数据**：目录以 0700、文件以 0600 落盘，路径**不进日志**
    /// （报告里只回显目录，由人决定往哪看）。整次导出只读 legacy，不删任何东西。
    pub(crate) async fn export_unowned(
        &self,
        directory: &str,
        dry_run: bool,
    ) -> Result<UnownedExportReport> {
        let directory = export_directory(PathBuf::from(directory))?;
        let mut report = UnownedExportReport {
            directory: directory.to_string_lossy().into_owned(),
            dry_run,
            ..UnownedExportReport::default()
        };

        let mut transaction = self.pool.begin().await?;
        let mut memory_lines: Vec<Value> = Vec::new();
        let mut memory_hashes: Vec<String> = Vec::new();
        let rows = query(
            "SELECT id, subject_id, scope_type, context, occurred_at, importance, payload
             FROM kovi_bot_memories ORDER BY id",
        )
        .fetch_all(&mut *transaction)
        .await
        .context("read legacy kovi_bot_memories for export")?;
        for row in rows {
            report.memory_rows_scanned += 1;
            let legacy_id: String = row.try_get("id")?;
            let parsed = parse_legacy_row(&row);
            let reason = match &parsed {
                Err(error) => {
                    report.memory_rows_invalid += 1;
                    format!("invalid: {error}")
                }
                Ok(legacy) => match classify_scope(
                    legacy.scope_type.as_deref(),
                    &legacy.context,
                    legacy.subject_id,
                )? {
                    None => "unclassified".to_string(),
                    Some(hint) => match resolve_scope(&mut transaction, hint).await? {
                        None => "unresolved".to_string(),
                        Some(_) => continue,
                    },
                },
            };
            report.memory_rows_unresolved += 1;
            let digest = match &parsed {
                Ok(legacy) => source_hash(legacy),
                Err(error) => hash_text(&format!("invalid:{legacy_id}:{error}")),
            };
            memory_hashes.push(format!("{legacy_id}:{digest}:{reason}"));
            memory_lines.push(serde_json::json!({
                "kind": "memory",
                "legacy_id": legacy_id,
                "subject_id": row.try_get::<Option<i64>, _>("subject_id")?,
                "scope_type": row.try_get::<Option<String>, _>("scope_type")?,
                "context": row.try_get::<String, _>("context")?,
                "occurred_at": row.try_get::<DateTime<Utc>, _>("occurred_at")?,
                "importance": row.try_get::<i16, _>("importance")?,
                "payload": row.try_get::<Value, _>("payload")?,
                "reason": reason,
            }));
        }

        let mut profile_lines: Vec<Value> = Vec::new();
        let mut profile_hashes: Vec<String> = Vec::new();
        let rows = query(
            "SELECT user_id, payload, updated_at FROM kovi_bot_user_profiles ORDER BY user_id",
        )
        .fetch_all(&mut *transaction)
        .await
        .context("read legacy kovi_bot_user_profiles for export")?;
        for row in rows {
            report.profile_rows_scanned += 1;
            let user_id: i64 = row.try_get("user_id")?;
            if resolve_scope(&mut transaction, LegacyScopeHint::Person(user_id))
                .await?
                .is_some()
            {
                report.profile_rows_resolved += 1;
                continue;
            }
            let payload: Value = row.try_get("payload")?;
            let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
            let digest = hash_text(&format!(
                "{user_id}|{}|{}",
                updated_at.to_rfc3339_opts(SecondsFormat::Nanos, true),
                payload,
            ));
            profile_hashes.push(format!("{user_id}:{digest}"));
            profile_lines.push(serde_json::json!({
                "kind": "user_profile",
                "user_id": user_id,
                "updated_at": updated_at,
                "payload": payload,
                "reason": "unresolved",
            }));
        }
        transaction.rollback().await?;

        report.memory_rows = u64::try_from(memory_lines.len()).unwrap_or(u64::MAX);
        report.profile_rows = u64::try_from(profile_lines.len()).unwrap_or(u64::MAX);
        report.memory_content_hash = aggregate_hash(&memory_hashes);
        report.profile_content_hash = aggregate_hash(&profile_hashes);

        unowned_counts_match_checklist(report.memory_rows, report.profile_rows)?;
        if dry_run {
            return Ok(report);
        }

        let manifest = serde_json::json!({
            "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            "source": "kovi_bot_memories / kovi_bot_user_profiles（无归属行）",
            "why": "§1.4：解析不出 person/conversation 归属；迁移器的口径是不编造归属",
            "memory_rows_scanned": report.memory_rows_scanned,
            "memory_rows": report.memory_rows,
            "memory_rows_invalid": report.memory_rows_invalid,
            "profile_rows_scanned": report.profile_rows_scanned,
            "profile_rows": report.profile_rows,
            "memory_content_hash": report.memory_content_hash,
            "profile_content_hash": report.profile_content_hash,
        });
        fs::create_dir_all(&directory)?;
        restrict_directory(&directory)?;
        let memories_path = directory.join("unowned_memories.jsonl");
        let profiles_path = directory.join("unowned_user_profiles.jsonl");
        let manifest_path = directory.join("manifest.json");
        write_restricted(&memories_path, &jsonl(&memory_lines)?)?;
        write_restricted(&profiles_path, &jsonl(&profile_lines)?)?;
        let manifest_text = format!("{}\n", serde_json::to_string_pretty(&manifest)?);
        write_restricted(&manifest_path, &manifest_text)?;

        report.manifest_hash = hash_text(&manifest_text);
        report.memories_path = Some(memories_path.to_string_lossy().into_owned());
        report.profiles_path = Some(profiles_path.to_string_lossy().into_owned());
        report.manifest_path = Some(manifest_path.to_string_lossy().into_owned());
        Ok(report)
    }

    pub(crate) async fn initialize_schema(&self) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        for statement in [
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_memory_migration_batches (
                id UUID PRIMARY KEY,
                migration_version TEXT NOT NULL,
                mode TEXT NOT NULL CHECK (mode IN ('backfill', 'dry_run')),
                status TEXT NOT NULL CHECK (status IN ('running', 'completed', 'rolled_back')),
                batch_size INTEGER NOT NULL CHECK (batch_size > 0),
                cursor_start TEXT,
                cursor_end TEXT,
                source_rows BIGINT NOT NULL DEFAULT 0 CHECK (source_rows >= 0),
                inserted_rows BIGINT NOT NULL DEFAULT 0 CHECK (inserted_rows >= 0),
                mismatched_rows BIGINT NOT NULL DEFAULT 0 CHECK (mismatched_rows >= 0),
                unresolved_rows BIGINT NOT NULL DEFAULT 0 CHECK (unresolved_rows >= 0),
                invalid_rows BIGINT NOT NULL DEFAULT 0 CHECK (invalid_rows >= 0),
                content_hash TEXT NOT NULL DEFAULT '',
                comparison_hash TEXT NOT NULL DEFAULT '',
                rolled_back_rows BIGINT NOT NULL DEFAULT 0 CHECK (rolled_back_rows >= 0),
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                completed_at TIMESTAMPTZ
            )
            "#,
            r#"
            CREATE TABLE IF NOT EXISTS yunxi_memory_migration_items (
                batch_id UUID NOT NULL REFERENCES yunxi_memory_migration_batches(id) ON DELETE CASCADE,
                legacy_id TEXT NOT NULL,
                target_id UUID,
                source_hash TEXT NOT NULL,
                target_hash TEXT,
                action TEXT NOT NULL CHECK (action IN (
                    'inserted', 'would_insert', 'already_present', 'mismatched',
                    'unresolved', 'invalid'
                )),
                inserted BOOLEAN NOT NULL DEFAULT FALSE,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                PRIMARY KEY (batch_id, legacy_id)
            )
            "#,
            "CREATE INDEX IF NOT EXISTS yunxi_memory_migration_items_target_idx
             ON yunxi_memory_migration_items (target_id)",
        ] {
            query(statement).execute(&mut *transaction).await?;
        }
        // Older installations may have created the ledger before the
        // insertion provenance bit was added. Keep the upgrade additive and
        // default old rows to unproven so cleanup remains fail-closed.
        query(
            "ALTER TABLE yunxi_memory_migration_items
             ADD COLUMN IF NOT EXISTS inserted BOOLEAN NOT NULL DEFAULT FALSE",
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub(crate) async fn backfill(&self, options: BackfillOptions) -> Result<BackfillReport> {
        let options = options.validate()?;
        self.initialize_schema().await?;
        let batch_id = Uuid::new_v4();
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        owner_lock::lock_memory_maintenance(&mut transaction).await?;
        let mode = if options.dry_run {
            "dry_run"
        } else {
            "backfill"
        };
        if !options.dry_run {
            query(
                "INSERT INTO yunxi_memory_migration_batches
                    (id, migration_version, mode, status, batch_size, cursor_start)
                 VALUES ($1, $2, $3, 'running', $4, $5)",
            )
            .bind(batch_id)
            .bind(MIGRATION_VERSION)
            .bind(mode)
            .bind(i32::try_from(options.batch_size).unwrap_or(i32::MAX))
            .bind(options.cursor.as_deref())
            .execute(&mut *transaction)
            .await?;
        }

        let rows = query(
            "SELECT id, subject_id, scope_type, context, occurred_at, importance, payload
             FROM kovi_bot_memories
             WHERE ($1::TEXT IS NULL OR id > $1)
             ORDER BY id
             LIMIT $2",
        )
        .bind(options.cursor.as_deref())
        .bind(options.batch_size)
        .fetch_all(&mut *transaction)
        .await
        .context("read legacy kovi_bot_memories")?;

        let mut report = BackfillReport {
            batch_id,
            dry_run: options.dry_run,
            source_rows: 0,
            inserted_rows: 0,
            would_insert_rows: 0,
            already_present_rows: 0,
            mismatched_rows: 0,
            unresolved_rows: 0,
            invalid_rows: 0,
            comparison_rows: 0,
            content_hash: String::new(),
            comparison_hash: String::new(),
            cursor_start: options.cursor.clone(),
            cursor_end: None,
            has_more: rows.len() as i64 == options.batch_size,
        };
        let mut content_parts = Vec::with_capacity(rows.len());
        let mut comparison_parts = Vec::with_capacity(rows.len());

        for row in rows {
            report.source_rows += 1;
            let legacy_id = row.try_get::<String, _>("id")?;
            report.cursor_end = Some(legacy_id.clone());
            let parsed = parse_legacy_row(&row);
            let (source_hash, action, target_id, target_hash, inserted) = match parsed {
                Err(error) => {
                    report.invalid_rows += 1;
                    let source_hash = hash_text(&format!("invalid:{legacy_id}:{error}"));
                    (source_hash, "invalid", None, None, false)
                }
                Ok(legacy) => {
                    let source_hash = source_hash(&legacy);
                    match classify_scope(
                        legacy.scope_type.as_deref(),
                        &legacy.context,
                        legacy.subject_id,
                    )? {
                        None => {
                            report.unresolved_rows += 1;
                            (source_hash, "unresolved", None, None, false)
                        }
                        Some(scope_hint) => match resolve_scope(&mut transaction, scope_hint)
                            .await?
                        {
                            None => {
                                report.unresolved_rows += 1;
                                (source_hash, "unresolved", None, None, false)
                            }
                            Some(scope) => match legacy_draft(&legacy, scope) {
                                None => {
                                    report.invalid_rows += 1;
                                    (source_hash, "invalid", None, None, false)
                                }
                                Some(draft) => {
                                    let target_id = deterministic_target_id(&legacy.id);
                                    let expected_hash = draft_hash(scope, &draft);
                                    let existing =
                                        fetch_target(&mut transaction, target_id).await?;
                                    if let Some(existing) = existing {
                                        let actual_hash = target_hash(&existing);
                                        report.comparison_rows += 1;
                                        if actual_hash == expected_hash {
                                            report.already_present_rows += 1;
                                            (
                                                source_hash,
                                                "already_present",
                                                Some(target_id),
                                                Some(actual_hash),
                                                false,
                                            )
                                        } else {
                                            report.mismatched_rows += 1;
                                            (
                                                source_hash,
                                                "mismatched",
                                                Some(target_id),
                                                Some(actual_hash),
                                                false,
                                            )
                                        }
                                    } else if options.dry_run {
                                        report.would_insert_rows += 1;
                                        (
                                            source_hash,
                                            "would_insert",
                                            Some(target_id),
                                            Some(expected_hash),
                                            false,
                                        )
                                    } else {
                                        insert_target(&mut transaction, target_id, scope, &draft)
                                            .await?;
                                        report.inserted_rows += 1;
                                        report.comparison_rows += 1;
                                        (
                                            source_hash,
                                            "inserted",
                                            Some(target_id),
                                            Some(expected_hash),
                                            true,
                                        )
                                    }
                                }
                            },
                        },
                    }
                }
            };
            content_parts.push(format!("{legacy_id}:{source_hash}"));
            comparison_parts.push(format!(
                "{legacy_id}:{action}:{}",
                target_hash.as_deref().unwrap_or("-")
            ));
            if !options.dry_run {
                query(
                    "INSERT INTO yunxi_memory_migration_items
                        (batch_id, legacy_id, target_id, source_hash, target_hash, action, inserted)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (batch_id, legacy_id) DO UPDATE SET
                        target_id = EXCLUDED.target_id, source_hash = EXCLUDED.source_hash,
                        target_hash = EXCLUDED.target_hash, action = EXCLUDED.action,
                        inserted = EXCLUDED.inserted",
                )
                .bind(batch_id)
                .bind(&legacy_id)
                .bind(target_id)
                .bind(&source_hash)
                .bind(target_hash)
                .bind(action)
                .bind(inserted)
                .execute(&mut *transaction)
                .await?;
            }
        }
        report.content_hash = aggregate_hash(&content_parts);
        report.comparison_hash = aggregate_hash(&comparison_parts);
        if !options.dry_run {
            query(
                "UPDATE yunxi_memory_migration_batches
                 SET status = 'completed', cursor_end = $2, source_rows = $3,
                     inserted_rows = $4, mismatched_rows = $5, unresolved_rows = $6,
                     invalid_rows = $7, content_hash = $8, comparison_hash = $9,
                     completed_at = NOW()
                 WHERE id = $1",
            )
            .bind(batch_id)
            .bind(report.cursor_end.as_deref())
            .bind(i64::try_from(report.source_rows).unwrap_or(i64::MAX))
            .bind(i64::try_from(report.inserted_rows).unwrap_or(i64::MAX))
            .bind(i64::try_from(report.mismatched_rows).unwrap_or(i64::MAX))
            .bind(i64::try_from(report.unresolved_rows).unwrap_or(i64::MAX))
            .bind(i64::try_from(report.invalid_rows).unwrap_or(i64::MAX))
            .bind(&report.content_hash)
            .bind(&report.comparison_hash)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(report)
    }

    pub(crate) async fn validate(&self, batch_id: Option<Uuid>) -> Result<ValidationReport> {
        self.initialize_schema().await?;
        let batch_id = match batch_id {
            Some(batch_id) => batch_id,
            None => query_scalar::<Postgres, Uuid>(
                "SELECT id FROM yunxi_memory_migration_batches
                 WHERE status = 'completed' ORDER BY completed_at DESC, id DESC LIMIT 1",
            )
            .fetch_optional(&self.pool)
            .await?
            .context("no completed memory migration batch")?,
        };
        let rows = query(
            "SELECT legacy_id, target_id, source_hash, target_hash
             FROM yunxi_memory_migration_items WHERE batch_id = $1 ORDER BY legacy_id",
        )
        .bind(batch_id)
        .fetch_all(&self.pool)
        .await?;
        ensure!(
            !rows.is_empty(),
            "memory migration batch has no audited rows"
        );
        let mut report = ValidationReport {
            batch_id,
            audited_rows: 0,
            matching_rows: 0,
            missing_rows: 0,
            changed_rows: 0,
            content_hash: String::new(),
            comparison_hash: String::new(),
        };
        let mut content_parts = Vec::with_capacity(rows.len());
        let mut comparison_parts = Vec::with_capacity(rows.len());
        for row in rows {
            let legacy_id = row.try_get::<String, _>("legacy_id")?;
            let source_hash = row.try_get::<String, _>("source_hash")?;
            let expected_target_hash = row.try_get::<Option<String>, _>("target_hash")?;
            let target_id = row.try_get::<Option<Uuid>, _>("target_id")?;
            let actual = match target_id {
                Some(target_id) => fetch_target_from_pool(&self.pool, target_id).await?,
                None => None,
            };
            let actual_hash = actual.as_ref().map(target_hash);
            report.audited_rows += 1;
            if expected_target_hash.is_some() && actual.is_none() {
                report.missing_rows += 1;
            } else if expected_target_hash == actual_hash {
                report.matching_rows += 1;
            } else {
                report.changed_rows += 1;
            }
            content_parts.push(format!("{legacy_id}:{source_hash}"));
            comparison_parts.push(format!(
                "{legacy_id}:{}:{}",
                expected_target_hash.as_deref().unwrap_or("-"),
                actual_hash.as_deref().unwrap_or("-")
            ));
        }
        report.content_hash = aggregate_hash(&content_parts);
        report.comparison_hash = aggregate_hash(&comparison_parts);
        Ok(report)
    }

    pub(crate) async fn rollback(&self, batch_id: Uuid, dry_run: bool) -> Result<RollbackReport> {
        self.initialize_schema().await?;
        let mut transaction = self.pool.begin().await?;
        owner_lock::lock_memory_maintenance(&mut transaction).await?;
        let status = query_scalar::<Postgres, String>(
            "SELECT status FROM yunxi_memory_migration_batches WHERE id = $1 FOR UPDATE",
        )
        .bind(batch_id)
        .fetch_optional(&mut *transaction)
        .await?
        .context("memory migration batch not found")?;
        if status == "rolled_back" {
            transaction.commit().await?;
            return Ok(RollbackReport {
                batch_id,
                dry_run,
                deleted_rows: 0,
                skipped_changed_rows: 0,
                already_rolled_back: true,
            });
        }
        let rows = query(
            "SELECT target_id, target_hash FROM yunxi_memory_migration_items
             WHERE batch_id = $1 AND inserted = TRUE AND target_id IS NOT NULL
             ORDER BY legacy_id",
        )
        .bind(batch_id)
        .fetch_all(&mut *transaction)
        .await?;
        let mut report = RollbackReport {
            batch_id,
            dry_run,
            deleted_rows: 0,
            skipped_changed_rows: 0,
            already_rolled_back: false,
        };
        for row in rows {
            let target_id = row.try_get::<Uuid, _>("target_id")?;
            let expected = row.try_get::<Option<String>, _>("target_hash")?;
            let Some(actual) = fetch_target(&mut transaction, target_id).await? else {
                continue;
            };
            if expected.as_deref() != Some(target_hash(&actual).as_str()) {
                report.skipped_changed_rows += 1;
                continue;
            }
            if !dry_run {
                query("DELETE FROM yunxi_memories WHERE id = $1")
                    .bind(target_id)
                    .execute(&mut *transaction)
                    .await?;
                report.deleted_rows += 1;
            }
        }
        if !dry_run {
            query(
                "UPDATE yunxi_memory_migration_batches
                 SET status = 'rolled_back', rolled_back_rows = $2, completed_at = NOW()
                 WHERE id = $1",
            )
            .bind(batch_id)
            .bind(i64::try_from(report.deleted_rows).unwrap_or(i64::MAX))
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(report)
    }
}

pub(crate) async fn run_cli(args: Vec<String>) -> Result<String> {
    let command = parse_cli_args(&args)?;
    let database_url =
        env::var("DATABASE_URL").context("DATABASE_URL is required for yunxi-memory-migrate")?;
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&database_url)
        .await?;
    let bot_state_store =
        std::sync::Arc::new(super::bot_state::PostgresBotStateStore::new(pool.clone()));
    let proactive_state_store = std::sync::Arc::new(
        super::proactive_state_store::PostgresProactiveStateStore::new(pool.clone()),
    );
    // 两张目标表可能还没建（`yunxi::initialize` 只跑在 bot 进程里），迁移器自己保证。
    bot_state_store.initialize_schema().await?;
    proactive_state_store.initialize_schema().await?;
    let service = MemoryMigrationService::new(pool, bot_state_store, proactive_state_store);
    let value = match command {
        MemoryMigrationCommand::Backfill(options) => {
            serde_json::to_value(service.backfill(options).await?)?
        }
        MemoryMigrationCommand::Validate { batch_id } => {
            serde_json::to_value(service.validate(batch_id).await?)?
        }
        MemoryMigrationCommand::Rollback { batch_id, dry_run } => {
            serde_json::to_value(service.rollback(batch_id, dry_run).await?)?
        }
        MemoryMigrationCommand::Profiles { dry_run } => {
            let report = service.backfill_profiles(dry_run).await?;
            if report.has_gaps() {
                // 退役 legacy 库是不可逆的：有东西没搬过去就必须吵一次。
                eprintln!(
                    "[WARN] 有 legacy 档案没能归属到人/群：用户档案未迁移 {} 条、非法 {} 条；群档案 {} / {}；会话摘要 {} / {}",
                    report.user_profiles_unresolved,
                    report.user_profiles_invalid,
                    report.group_profiles_unresolved,
                    report.group_profiles_invalid,
                    report.summaries_unresolved,
                    report.summaries_invalid,
                );
            }
            serde_json::to_value(report)?
        }
        MemoryMigrationCommand::BotState { dry_run } => {
            let report = service.migrate_bot_state(dry_run).await?;
            if report.has_gaps() {
                // 状态缺一项就会改变线上的行为（她此刻的心情 / 今天还能不能开口），
                // 所以这两条都要吵一次。
                eprintln!(
                    "[WARN] 她自己的状态没能完整迁移：legacy 人格行{}；主动状态键解析不出作用域 {} 条",
                    if report.personality_missing {
                        "缺失"
                    } else {
                        "存在"
                    },
                    report.proactive_states_unparsable,
                );
            }
            serde_json::to_value(report)?
        }
        MemoryMigrationCommand::ExportUnowned { directory, dry_run } => {
            serde_json::to_value(service.export_unowned(&directory, dry_run).await?)?
        }
    };
    Ok(serde_json::to_string_pretty(&value)?)
}

pub(crate) fn parse_cli_args(args: &[String]) -> Result<MemoryMigrationCommand> {
    let command = args.first().map(String::as_str).unwrap_or("backfill");
    let mut dry_run = false;
    let mut batch_size = DEFAULT_BATCH_SIZE;
    let mut cursor = None;
    let mut batch_id = None;
    let mut directory = None;
    let mut index = usize::from(!args.is_empty());
    while index < args.len() {
        let argument = &args[index];
        let (key, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(key, value)| (key, Some(value)));
        match key {
            "--dry-run" => dry_run = true,
            "--batch-size" => {
                batch_size = parse_i64(
                    inline.or_else(|| args.get(index + 1).map(String::as_str)),
                    "batch-size",
                )?
            }
            "--cursor" => {
                cursor = Some(parse_string(
                    inline.or_else(|| args.get(index + 1).map(String::as_str)),
                    "cursor",
                )?)
            }
            "--batch-id" => {
                batch_id = Some(parse_uuid(
                    inline.or_else(|| args.get(index + 1).map(String::as_str)),
                    "batch-id",
                )?)
            }
            "--directory" => {
                directory = Some(parse_string(
                    inline.or_else(|| args.get(index + 1).map(String::as_str)),
                    "directory",
                )?)
            }
            "--help" | "-h" => bail!(usage()),
            _ => bail!("unknown migration argument {argument}\n{}", usage()),
        }
        if inline.is_none()
            && matches!(
                key,
                "--batch-size" | "--cursor" | "--batch-id" | "--directory"
            )
        {
            index += 1;
        }
        index += 1;
    }
    match command {
        "backfill" => BackfillOptions {
            dry_run,
            batch_size,
            cursor,
        }
        .validate()
        .map(MemoryMigrationCommand::Backfill),
        "validate" => Ok(MemoryMigrationCommand::Validate { batch_id }),
        "rollback" => Ok(MemoryMigrationCommand::Rollback {
            batch_id: batch_id.context("rollback requires --batch-id")?,
            dry_run,
        }),
        "profiles" => Ok(MemoryMigrationCommand::Profiles { dry_run }),
        "bot-state" => Ok(MemoryMigrationCommand::BotState { dry_run }),
        "export-unowned" => Ok(MemoryMigrationCommand::ExportUnowned {
            directory: directory.context(
                "export-unowned requires --directory（绝对路径；导出的是用户数据，别落进仓库或日志目录）",
            )?,
            dry_run,
        }),
        _ => bail!("unknown migration command {command}\n{}", usage()),
    }
}

fn usage() -> &'static str {
    "usage: yunxi-memory-migrate [backfill|validate|rollback|profiles|bot-state|export-unowned] \
     [--dry-run] [--batch-size N] [--cursor LEGACY_ID] [--batch-id UUID] [--directory ABS_PATH]"
}

fn parse_i64(value: Option<&str>, name: &str) -> Result<i64> {
    value
        .context(format!("{name} requires a value"))?
        .parse::<i64>()
        .with_context(|| format!("{name} must be an integer"))
}

fn parse_uuid(value: Option<&str>, name: &str) -> Result<Uuid> {
    Uuid::parse_str(value.context(format!("{name} requires a value"))?)
        .with_context(|| format!("{name} must be a UUID"))
}

fn parse_string(value: Option<&str>, name: &str) -> Result<String> {
    let value = value.context(format!("{name} requires a value"))?;
    ensure!(!value.is_empty(), "{name} must not be empty");
    Ok(value.to_owned())
}

#[derive(Debug, Clone)]
struct LegacyMemory {
    id: String,
    subject_id: Option<i64>,
    scope_type: Option<String>,
    context: String,
    entry: MemoryEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyScopeHint {
    Person(i64),
    Group(i64),
    Conversation(ConversationId),
    Global,
}

#[derive(Debug, Clone)]
struct TargetMemory {
    scope_kind: String,
    scope_id: Option<Uuid>,
    kind: String,
    content: String,
    importance: i16,
    tags: Value,
    occurred_at: DateTime<Utc>,
}

fn parse_legacy_row(row: &sqlx_postgres::PgRow) -> Result<LegacyMemory> {
    let id = row.try_get::<String, _>("id")?;
    let payload = row.try_get::<Value, _>("payload")?;
    let entry: MemoryEntry = serde_json::from_value(payload)
        .with_context(|| format!("legacy memory payload {id} is invalid"))?;
    let context = row.try_get::<String, _>("context")?;
    Ok(LegacyMemory {
        id,
        subject_id: row.try_get("subject_id")?,
        scope_type: row.try_get("scope_type")?,
        context,
        entry,
    })
}

fn classify_scope(
    scope_type: Option<&str>,
    context: &str,
    subject_id: Option<i64>,
) -> Result<Option<LegacyScopeHint>> {
    if let Some(value) = context.strip_prefix("yunxi_direct_chat:") {
        return Ok(Some(LegacyScopeHint::Conversation(
            ConversationId::from_uuid(
                Uuid::parse_str(value).context("invalid direct conversation id")?,
            ),
        )));
    }
    if context == "yunxi_global:" || scope_type == Some("global") {
        return Ok(Some(LegacyScopeHint::Global));
    }
    let kind = scope_type.or_else(|| {
        if context == "private"
            || context.starts_with("private_")
            || context.starts_with("proactive_private_")
        {
            Some("private")
        } else if context == "group"
            || context.starts_with("group_")
            || context.starts_with("proactive_group_")
        {
            Some("group")
        } else {
            None
        }
    });
    match kind {
        Some("private") => Ok(subject_id
            .filter(|value| *value > 0)
            .map(LegacyScopeHint::Person)),
        Some("group") => Ok(subject_id
            .filter(|value| *value > 0)
            .map(LegacyScopeHint::Group)),
        Some("global") => Ok(Some(LegacyScopeHint::Global)),
        Some(_) | None => Ok(None),
    }
}

/// 按字符数截断（本仓各模块各自带一份这个 20 行小工具；`model::traffic` 那份对
/// `yunxi` 不可见，为它开一条跨模块导出不划算）。
fn truncate_chars(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut truncated = value
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    truncated.push('…');
    truncated
}

/// 档案类记忆的重要度：**从 Core 的保护阈值派生**，不另写数字。
///
/// 之所以要高于它：档案是"她认识这个人"的基础，不该像日常对话那样自然老去。以前这里写死
/// 80/70，而 Core 的阈值写死在别处——两边漂开后，档案会开始被按年龄清掉，且没有任何测试
/// 或编译错误会提醒。
const PROFILE_IMPORTANCE: u8 = yunxi_core::MEMORY_PROTECTED_IMPORTANCE.saturating_add(10);
/// 会话摘要的重要度：同样高过保护阈值，但低于档案。
const SUMMARY_IMPORTANCE: u8 = yunxi_core::MEMORY_PROTECTED_IMPORTANCE;

/// 档案/摘要的确定性记忆 id（同一条 legacy 数据永远映到同一个 id，保证可重复跑）。
fn deterministic_profile_id(kind: &str, key: impl std::fmt::Display) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("kovi-{kind}:{key}").as_bytes(),
    )
}

/// 写一条档案类记忆；返回是否真的插入了（`false`＝已经存在）。
#[allow(clippy::too_many_arguments)]
async fn upsert_profile_memory(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
    scope: MemoryScope,
    kind: MemoryKind,
    content: &str,
    importance: u8,
    tags: &[&str],
    occurred_at: DateTime<Utc>,
    dry_run: bool,
) -> Result<bool> {
    let (scope_kind, scope_id) = scope_kind(scope);
    if dry_run {
        let exists = query_scalar::<Postgres, bool>(
            "SELECT EXISTS(SELECT 1 FROM yunxi_memories WHERE id = $1)",
        )
        .bind(id)
        .fetch_one(&mut **transaction)
        .await?;
        return Ok(!exists);
    }
    let affected = query(
        "INSERT INTO yunxi_memories
            (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id)
    .bind(scope_kind)
    .bind(scope_id)
    .bind(kind.as_str())
    .bind(truncate_chars(content, PROFILE_CONTENT_CHARS))
    .bind(i16::from(importance))
    .bind(serde_json::to_value(tags)?)
    .bind(occurred_at)
    .execute(&mut **transaction)
    .await?;
    Ok(affected.rows_affected() > 0)
}

/// 把 legacy 用户档案渲染成一段可读正文。
///
/// **正文里不写这个人的 QQ 号。** 记忆的作用域（person）已经锁定了他，号是冗余的
/// 身份元数据；而档案正文会作为记忆原文进提示词，她会照着念——2026-09-16 生产实测
/// 就是这么把群成员的 QQ 号念出来的（`你是乖呀，QQ 3311951766，那个…`）。口径见
/// `docs/privacy.md`：身份元数据只用最少必要资料。
///
/// payload 解析不出字段时**退回原始 JSON 文本**（截断）：迁移的底线是"别丢"，
/// 而不是"好看"；原始 JSON 里可能带 `user_id`，一并剔掉。
fn render_user_profile(user_id: i64, payload: &Value) -> String {
    let Some(profile) = payload.as_object().and_then(|_| {
        serde_json::from_value::<super::legacy_payload::UserProfile>(payload.clone()).ok()
    }) else {
        return format!(
            "[用户档案]（原始数据）：{}",
            truncate_chars(&strip_own_qq(payload, user_id), PROFILE_CONTENT_CHARS)
        );
    };
    let mut parts = vec![format!("[用户档案] 昵称：{}", profile.nickname.trim())];
    if !profile.personality_traits.is_empty() {
        parts.push(format!("性格：{}", profile.personality_traits.join("、")));
    }
    if !profile.interests.is_empty() {
        parts.push(format!("兴趣：{}", profile.interests.join("、")));
    }
    parts.push(format!("关系亲密度：{}/10", profile.relationship_level));
    parts.push(format!("互动 {} 次", profile.interaction_count));
    let recent_moods: Vec<String> = profile
        .mood_history
        .iter()
        .rev()
        .take(3)
        .map(|mood| format!("{}({})", mood.mood, mood.intensity))
        .collect();
    if !recent_moods.is_empty() {
        parts.push(format!("最近情绪：{}", recent_moods.join("、")));
    }
    truncate_chars(&parts.join("｜"), PROFILE_CONTENT_CHARS)
}

/// 把退回的原始 JSON 正文里这个人自己的 QQ 号剔干净。
///
/// 两步：先按**键**去掉 `user_id`（legacy payload 的顶层字段，与作用域重复），再把
/// 正文里出现的这个号整串换掉——嵌套结构里也可能带号，只删顶层键不够。剔掉的只是
/// 身份号本身：归属由作用域与 `yunxi_external_identities` 保留，没有信息丢失。
fn strip_own_qq(payload: &Value, user_id: i64) -> String {
    let mut payload = payload.clone();
    if let Some(object) = payload.as_object_mut() {
        object.remove("user_id");
    }
    payload
        .to_string()
        .replace(&user_id.to_string(), "[QQ号已隐去]")
}

/// 把 legacy 群档案渲染成一段可读正文（解析不出就退回原始 JSON）。
fn render_group_profile(group_id: i64, payload: &Value) -> String {
    let Some(profile) = payload.as_object().and_then(|_| {
        serde_json::from_value::<super::legacy_payload::GroupProfile>(payload.clone()).ok()
    }) else {
        return format!(
            "[群档案] 群 {group_id}（原始数据）：{}",
            truncate_chars(&payload.to_string(), PROFILE_CONTENT_CHARS)
        );
    };
    let mut parts = vec![format!("[群档案] 群 {group_id}")];
    let name = profile.group_name.trim();
    if !name.is_empty() {
        parts.push(format!("名称：{name}"));
    }
    if !profile.group_personality.trim().is_empty() {
        parts.push(format!("群性格：{}", profile.group_personality.trim()));
    }
    if !profile.conversation_topics.is_empty() {
        parts.push(format!(
            "常聊话题：{}",
            profile.conversation_topics.join("、")
        ));
    }
    parts.push(format!("活跃 {}/10", profile.activity_level));
    parts.push(format!("活跃成员 {} 人", profile.active_members.len()));
    truncate_chars(&parts.join("｜"), PROFILE_CONTENT_CHARS)
}

/// 解析 legacy 的 `summary_key`：`private:QQ` / `group:群号`。
fn parse_summary_key(key: &str) -> Option<LegacyScopeHint> {
    let (kind, id) = key.split_once(':')?;
    let id: i64 = id.trim().parse().ok()?;
    match kind.trim() {
        "private" => Some(LegacyScopeHint::Person(id)),
        "group" => Some(LegacyScopeHint::Group(id)),
        _ => None,
    }
}

async fn resolve_scope(
    transaction: &mut Transaction<'_, Postgres>,
    hint: LegacyScopeHint,
) -> Result<Option<MemoryScope>> {
    match hint {
        LegacyScopeHint::Global => Ok(Some(MemoryScope::Global)),
        LegacyScopeHint::Conversation(id) => {
            let exists = query_scalar::<Postgres, bool>(
                "SELECT EXISTS(SELECT 1 FROM yunxi_conversations WHERE id = $1)",
            )
            .bind(id.into_uuid())
            .fetch_one(&mut **transaction)
            .await?;
            Ok(exists.then_some(MemoryScope::Conversation(id)))
        }
        LegacyScopeHint::Person(subject_id) => {
            let ids = query_scalar::<Postgres, Uuid>(
                "SELECT person_id FROM yunxi_external_identities WHERE platform = 'qq' AND external_id = $1 LIMIT 2",
            )
            .bind(subject_id.to_string())
            .fetch_all(&mut **transaction)
            .await?;
            Ok((ids.len() == 1).then(|| MemoryScope::Person(PersonId::from_uuid(ids[0]))))
        }
        LegacyScopeHint::Group(group_id) => {
            let ids = query_scalar::<Postgres, Uuid>(
                "SELECT external.conversation_id
                 FROM yunxi_external_conversations AS external
                 JOIN yunxi_conversations AS conversation ON conversation.id = external.conversation_id
                 WHERE external.platform = 'qq' AND external.external_id = $1
                   AND conversation.kind = 'group' LIMIT 2",
            )
            .bind(format!("group:{group_id}"))
            .fetch_all(&mut **transaction)
            .await?;
            Ok((ids.len() == 1)
                .then(|| MemoryScope::Conversation(ConversationId::from_uuid(ids[0]))))
        }
    }
}

fn legacy_draft(legacy: &LegacyMemory, scope: MemoryScope) -> Option<MemoryDraft> {
    let kind = match legacy.entry.memory_type {
        MemoryType::Conversation => MemoryKind::Conversation,
        MemoryType::UserProfile | MemoryType::GroupInfo => MemoryKind::Profile,
        MemoryType::Event if legacy.context.ends_with("|yunxi_kind=fact") => MemoryKind::Fact,
        MemoryType::Event => MemoryKind::Event,
        MemoryType::Preference => MemoryKind::Preference,
        MemoryType::Emotion => MemoryKind::Emotion,
    };
    let importance = u16::from(legacy.entry.importance)
        .saturating_mul(10)
        .min(100) as u8;
    let occurred_at = postgres_timestamp_precision(legacy.entry.timestamp.with_timezone(&Utc));
    MemoryDraft::new(scope, kind, legacy.entry.content.clone(), occurred_at)
        .ok()?
        .with_importance(importance)
        .ok()?
        .with_tags(legacy.entry.tags.clone())
        .ok()
}

fn postgres_timestamp_precision(value: DateTime<Utc>) -> DateTime<Utc> {
    let nanoseconds = value.nanosecond();
    value
        .with_nanosecond(nanoseconds - nanoseconds % 1_000)
        .expect("microsecond-aligned nanoseconds are valid")
}

fn deterministic_target_id(legacy_id: &str) -> Uuid {
    Uuid::parse_str(legacy_id)
        .unwrap_or_else(|_| Uuid::new_v5(&Uuid::NAMESPACE_URL, legacy_id.as_bytes()))
}

fn source_hash(legacy: &LegacyMemory) -> String {
    let entry = serde_json::to_string(&legacy.entry).unwrap_or_default();
    hash_text(&format!(
        "{}|{}|{}|{}|{}",
        legacy.id,
        legacy
            .subject_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string()),
        legacy.scope_type.as_deref().unwrap_or("-"),
        legacy.context,
        entry,
    ))
}

fn draft_hash(scope: MemoryScope, draft: &MemoryDraft) -> String {
    let (kind, scope_id) = scope_kind(scope);
    hash_text(&format!(
        "{}|{}|{}|{}|{}|{}|{}",
        kind,
        scope_id.map_or_else(|| "-".to_owned(), |id| id.to_string()),
        draft.kind(),
        draft.importance(),
        serde_json::to_string(draft.tags()).unwrap_or_default(),
        draft
            .occurred_at()
            .to_rfc3339_opts(SecondsFormat::Nanos, true),
        draft.content(),
    ))
}

fn target_hash(target: &TargetMemory) -> String {
    hash_text(&format!(
        "{}|{}|{}|{}|{}|{}|{}",
        target.scope_kind,
        target
            .scope_id
            .map_or_else(|| "-".to_owned(), |id| id.to_string()),
        target.kind,
        target.importance,
        target.tags,
        target
            .occurred_at
            .to_rfc3339_opts(SecondsFormat::Nanos, true),
        target.content,
    ))
}

fn hash_text(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn aggregate_hash(parts: &[String]) -> String {
    let mut sorted = parts.to_vec();
    sorted.sort_unstable();
    hash_text(&sorted.join("\n"))
}

fn scope_kind(scope: MemoryScope) -> (&'static str, Option<Uuid>) {
    match scope {
        MemoryScope::Person(id) => ("person", Some(id.into_uuid())),
        MemoryScope::Conversation(id) => ("conversation", Some(id.into_uuid())),
        MemoryScope::Global => ("global", None),
    }
}

async fn insert_target(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
    scope: MemoryScope,
    draft: &MemoryDraft,
) -> Result<()> {
    let (scope_kind, scope_id) = scope_kind(scope);
    query(
        "INSERT INTO yunxi_memories
            (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id)
    .bind(scope_kind)
    .bind(scope_id)
    .bind(draft.kind().as_str())
    .bind(draft.content())
    .bind(i16::from(draft.importance()))
    .bind(serde_json::to_value(draft.tags())?)
    .bind(draft.occurred_at())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn fetch_target(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<Option<TargetMemory>> {
    let Some(row) = query(
        "SELECT scope_kind, scope_id, kind, content, importance, tags, occurred_at
         FROM yunxi_memories WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **transaction)
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(TargetMemory {
        scope_kind: row.try_get("scope_kind")?,
        scope_id: row.try_get("scope_id")?,
        kind: row.try_get("kind")?,
        content: row.try_get("content")?,
        importance: row.try_get("importance")?,
        tags: row.try_get("tags")?,
        occurred_at: row.try_get("occurred_at")?,
    }))
}

async fn fetch_target_from_pool(pool: &PgPool, id: Uuid) -> Result<Option<TargetMemory>> {
    let Some(row) = query(
        "SELECT scope_kind, scope_id, kind, content, importance, tags, occurred_at
         FROM yunxi_memories WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(TargetMemory {
        scope_kind: row.try_get("scope_kind")?,
        scope_id: row.try_get("scope_id")?,
        kind: row.try_get("kind")?,
        content: row.try_get("content")?,
        importance: row.try_get("importance")?,
        tags: row.try_get("tags")?,
        occurred_at: row.try_get("occurred_at")?,
    }))
}

/// 导出目录必须是绝对路径：这几个文件是用户数据，落到仓库或日志目录里是事故。
fn export_directory(directory: PathBuf) -> Result<PathBuf> {
    ensure!(
        directory.is_absolute(),
        "导出目录必须是绝对路径（避免落到仓库或日志目录里）"
    );
    Ok(directory)
}

/// §1.4 的清单就是 55 条记忆 + 9 份档案。数量对不上意味着口径漂了：这时候宁可
/// 不导出，也不要留一份"看起来完整、实际少了东西"的档——退役是不可逆的。
fn unowned_counts_match_checklist(memories: u64, profiles: u64) -> Result<()> {
    ensure!(
        memories == UNOWNED_MEMORY_ROWS && profiles == UNOWNED_PROFILES,
        "无归属数据与 §1.4 的清单不符：记忆 {memories} 条（预期 {UNOWNED_MEMORY_ROWS}）、\
         档案 {profiles} 份（预期 {UNOWNED_PROFILES}）。口径可能已漂移，先查清再导出。",
    );
    Ok(())
}

/// JSONL：一行一个 JSON 对象，末尾带换行（`jq`/`wc -l` 都能直接用）。
fn jsonl(values: &[Value]) -> Result<String> {
    let mut out = String::new();
    for value in values {
        out.push_str(&serde_json::to_string(value)?);
        out.push('\n');
    }
    Ok(out)
}

/// 目录收到 0700（只有属主能进）。这是用户数据的落地目录，不是缓存。
fn restrict_directory(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("设置导出目录权限失败: {}", path.display()))?;
    }
    Ok(())
}

/// 文件收到 0600 并写入。
///
/// 先建后收权限再写内容：反过来的话，内容会在一个权限更宽的文件里短暂存在过。
fn write_restricted(path: &std::path::Path, contents: &str) -> Result<()> {
    fs::write(path, contents).with_context(|| format!("写入导出文件失败: {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("设置导出文件权限失败: {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BackfillOptions, LegacyScopeHint, MemoryMigrationCommand, PROFILE_CONTENT_CHARS,
        UNOWNED_MEMORY_ROWS, UNOWNED_PROFILES, aggregate_hash, classify_scope,
        deterministic_profile_id, deterministic_target_id, export_directory, parse_cli_args,
        parse_summary_key, postgres_timestamp_precision, render_user_profile, restrict_directory,
        unowned_counts_match_checklist, write_restricted,
    };
    use crate::yunxi::legacy_payload::{MemoryEntry, MemoryType};
    use chrono::Utc;
    use sqlx_core::query::query;
    use sqlx_core::query_scalar::query_scalar;
    use sqlx_postgres::Postgres;
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

    #[test]
    fn scope_classification_preserves_private_group_and_direct_boundaries() {
        assert!(matches!(
            classify_scope(Some("private"), "private_chat", Some(42)).expect("scope"),
            Some(LegacyScopeHint::Person(42))
        ));
        assert!(matches!(
            classify_scope(Some("group"), "group_chat", Some(43)).expect("scope"),
            Some(LegacyScopeHint::Group(43))
        ));
        let conversation_id = Uuid::new_v4();
        assert!(matches!(
            classify_scope(None, &format!("yunxi_direct_chat:{conversation_id}"), None)
                .expect("scope"),
            Some(LegacyScopeHint::Conversation(_))
        ));
        assert!(matches!(
            classify_scope(Some("global"), "yunxi_global:", None).expect("scope"),
            Some(LegacyScopeHint::Global)
        ));
    }

    /// 会话摘要的 key 只有两种形状；别的形状一律不编归属。
    #[test]
    fn only_the_two_known_summary_key_shapes_are_accepted() {
        for (key, expected) in [
            (
                "private:3052405886",
                Some(LegacyScopeHint::Person(3052405886)),
            ),
            ("group:641996763", Some(LegacyScopeHint::Group(641996763))),
            ("private:", None),
            ("channel:1", None),
            ("private:abc", None),
            ("", None),
        ] {
            assert_eq!(parse_summary_key(key), expected, "key={key}");
        }
    }

    /// 档案渲染：字段进正文；解析不出结构就**退回原始 JSON**（迁移的底线是别丢）。
    #[test]
    fn a_profile_renders_into_a_bounded_readable_line() {
        let payload = serde_json::json!({
            "user_id": 3052405886_i64,
            "nickname": "云深不知处",
            "personality_traits": ["安静", "爱开玩笑"],
            "interests": ["咖啡", "半夜说话"],
            "relationship_level": 8,
            "last_interaction": "2026-09-16T12:00:00+08:00",
            "interaction_count": 421,
            "last_private_interaction": null,
            "mood_history": [
                {"mood": "开心", "intensity": 7, "timestamp": "2026-09-16T11:00:00+08:00", "trigger": "通话"}
            ]
        });
        let rendered = render_user_profile(3052405886, &payload);
        assert!(rendered.contains("云深不知处"));
        assert!(rendered.contains("关系亲密度：8/10"));
        assert!(rendered.contains("互动 421 次"));
        assert!(rendered.chars().count() <= PROFILE_CONTENT_CHARS);
        // 正文里不许出现这个人的号：她会照念记忆原文（2026-09-16 线上把群成员的
        // QQ 号念了出来，根因就是这里的抬头带了号）。
        assert!(
            !rendered.contains("3052405886"),
            "档案正文不该带 QQ 号：{rendered}"
        );

        // 结构对不上（字段被改过、或者是别的 JSON）：原文照搬，不丢；号要剔掉，
        // 顶层 `user_id` 与嵌套里出现的号都不例外。
        let raw = serde_json::json!({
            "unexpected": "shape",
            "user_id": 1234567890_i64,
            "nested": {"user_id": 1234567890_i64},
        });
        let rendered = render_user_profile(1234567890, &raw);
        assert!(rendered.contains("原始数据"), "应退回原始 JSON：{rendered}");
        assert!(rendered.contains("unexpected"));
        assert!(
            !rendered.contains("1234567890"),
            "原始 JSON 里的号该被剔掉：{rendered}"
        );
    }

    /// 确定性 id：同一条 legacy 数据永远映到同一个 id（可重复跑、可对账）。
    #[test]
    fn profile_memory_ids_are_stable_and_distinct() {
        assert_eq!(
            deterministic_profile_id("legacy-user-profile", 1_i64),
            deterministic_profile_id("legacy-user-profile", 1_i64)
        );
        assert_ne!(
            deterministic_profile_id("legacy-user-profile", 1_i64),
            deterministic_profile_id("legacy-user-profile", 2_i64)
        );
        assert_ne!(
            deterministic_profile_id("legacy-user-profile", 1_i64),
            deterministic_profile_id("legacy-group-profile", 1_i64)
        );
    }

    #[test]
    fn target_ids_and_aggregate_hashes_are_stable() {
        let id = deterministic_target_id("legacy-1");
        assert_eq!(id, deterministic_target_id("legacy-1"));
        assert_ne!(id, deterministic_target_id("legacy-2"));
        assert_eq!(
            aggregate_hash(&["b:2".to_owned(), "a:1".to_owned()]),
            aggregate_hash(&["a:1".to_owned(), "b:2".to_owned()])
        );
    }

    #[test]
    fn postgres_timestamp_precision_discards_submicrosecond_nanoseconds() {
        let timestamp = chrono::DateTime::<Utc>::from_timestamp(1_700_000_000, 123_456_789)
            .expect("fixed timestamp");

        assert_eq!(
            postgres_timestamp_precision(timestamp).timestamp_subsec_nanos(),
            123_456_000
        );
    }

    #[test]
    fn cli_parser_requires_explicit_rollback_batch_and_bounds_batches() {
        let args = vec![
            "backfill".to_owned(),
            "--dry-run".to_owned(),
            "--batch-size".to_owned(),
            "10".to_owned(),
        ];
        assert!(matches!(
            parse_cli_args(&args).expect("parse"),
            MemoryMigrationCommand::Backfill(BackfillOptions {
                dry_run: true,
                batch_size: 10,
                ..
            })
        ));
        assert!(parse_cli_args(&["rollback".to_owned()]).is_err());
        assert!(parse_cli_args(&["backfill".to_owned(), "--batch-size=2001".to_owned()]).is_err());
    }

    /// 新子命令必须能被解析出来，且 `export-unowned` **必须**显式给目录——
    /// 导出的是用户数据，不允许有"默认落到某处"的行为。
    #[test]
    fn cli_parser_wires_the_bot_state_and_export_commands() {
        assert_eq!(
            parse_cli_args(&["bot-state".to_owned()]).expect("bot-state"),
            MemoryMigrationCommand::BotState { dry_run: false }
        );
        assert_eq!(
            parse_cli_args(&["bot-state".to_owned(), "--dry-run".to_owned()]).expect("dry"),
            MemoryMigrationCommand::BotState { dry_run: true }
        );
        assert_eq!(
            parse_cli_args(&[
                "export-unowned".to_owned(),
                "--directory".to_owned(),
                "/var/lib/kovi/retired".to_owned(),
            ])
            .expect("export-unowned"),
            MemoryMigrationCommand::ExportUnowned {
                directory: "/var/lib/kovi/retired".to_owned(),
                dry_run: false,
            }
        );
        assert_eq!(
            parse_cli_args(&[
                "export-unowned".to_owned(),
                "--directory=/var/lib/kovi/retired".to_owned(),
                "--dry-run".to_owned(),
            ])
            .expect("inline directory"),
            MemoryMigrationCommand::ExportUnowned {
                directory: "/var/lib/kovi/retired".to_owned(),
                dry_run: true,
            }
        );
        let error = parse_cli_args(&["export-unowned".to_owned()]).expect_err("缺目录必须报错");
        assert!(error.to_string().contains("--directory"), "{error}");
    }

    /// 无归属清单的常量必须与**实测**一致；改它必须是有意识的动作。
    ///
    /// 档案那一项在 2026-09-16 由 9 改成 8（生产实测，见常量的注释）。这条用例是那次
    /// 修正的护栏：数字被改动时测试会提醒你去重新实测，而不是顺手把守卫调宽。
    #[test]
    fn the_unowned_checklist_matches_the_handover_document() {
        assert_eq!(UNOWNED_MEMORY_ROWS, 55);
        assert_eq!(UNOWNED_PROFILES, 8);
    }

    /// 限定权限这两个动作在 unix 上是"能不能把用户数据放对地方"的关键；
    /// 在非 unix 上是 no-op。这里至少钉住"文件确实按给定内容落盘"。
    #[test]
    fn restricted_writes_land_the_exact_bytes() {
        let directory =
            std::env::temp_dir().join(format!("kovi-export-perms-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&directory).expect("create temp export dir");
        restrict_directory(&directory).expect("restrict dir");
        let path = directory.join("sample.jsonl");
        write_restricted(&path, "{\"a\":1}\n").expect("write restricted");
        assert_eq!(fs::read_to_string(&path).expect("read back"), "{\"a\":1}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "导出文件必须是属主可读写");
            let dir_mode = fs::metadata(&directory)
                .expect("stat dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "导出目录必须只有属主能进");
        }
        fs::remove_dir_all(&directory).expect("cleanup");
    }

    /// 相对路径必须被拒绝：导出的是用户数据，落进仓库或日志目录是事故。
    ///
    /// 直接测真正的守卫函数，而不是复述 `PathBuf::is_absolute`——后者是恒真断言
    /// （上一轮就踩过"绿而无效"的断言，比红色更难发现）。
    #[test]
    fn export_directory_must_be_absolute() {
        assert!(export_directory(PathBuf::from("/var/lib/kovi/retired")).is_ok());
        for relative in ["retired", "./retired", "logs/retired", ""] {
            let error = export_directory(PathBuf::from(relative)).expect_err("相对路径必须被拒");
            assert!(error.to_string().contains("绝对路径"), "{error}");
        }
    }

    /// 数量对不上清单时必须拦住：留一份缺项的档比不留档更危险。
    #[test]
    fn unowned_counts_must_match_the_handover_checklist() {
        assert!(unowned_counts_match_checklist(55, 8).is_ok());
        for (memories, profiles) in [(54, 8), (56, 8), (55, 7), (55, 9), (0, 0)] {
            let error =
                unowned_counts_match_checklist(memories, profiles).expect_err("与清单不符必须报错");
            let message = error.to_string();
            assert!(message.contains("§1.4"), "{message}");
        }
    }

    /// 主动状态迁移必须**原值照搬**：`day_key` / `daily_sent_count` / `last_sent_at`
    /// 是"今天还能不能开口"的唯一依据，写成默认值等于放她当天再打扰一遍。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn bot_state_migration_copies_legacy_values_verbatim_and_is_idempotent() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("connect postgres");
                let bot_store = std::sync::Arc::new(
                    crate::yunxi::bot_state::PostgresBotStateStore::new(pool.clone()),
                );
                let proactive_store = std::sync::Arc::new(
                    crate::yunxi::proactive_state_store::PostgresProactiveStateStore::new(
                        pool.clone(),
                    ),
                );
                bot_store.initialize_schema().await.expect("bot state schema");
                proactive_store
                    .initialize_schema()
                    .await
                    .expect("proactive schema");
                let service = super::MemoryMigrationService::new(
                    pool.clone(),
                    std::sync::Arc::clone(&bot_store),
                    std::sync::Arc::clone(&proactive_store),
                );

                // **legacy 表要自己建。** 这张表是上线前的旧程序建的，今天没有任何
                // 代码会创建它——所以此前这条用例只能在"恰好跑过旧程序"的库上通过，
                // 在全新库（以及 CI 的干净容器）上第一步就 `42P01` 挂掉。而它又不在
                // CI 的门禁名单里，于是**没有人跑过它，也就没有人发现**。
                // 用例自己把夹具建出来，才是自足的。
                query(
                    "CREATE TABLE IF NOT EXISTS kovi_bot_proactive_state (
                        state_key TEXT PRIMARY KEY,
                        last_decision_at TIMESTAMPTZ,
                        last_sent_at TIMESTAMPTZ,
                        day_key TEXT,
                        daily_sent_count INTEGER NOT NULL DEFAULT 0,
                        updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
                    )",
                )
                .execute(&pool)
                .await
                .expect("create legacy fixture table");
                // 迁移会**逐张读**这些旧表，缺一张就整趟失败。判据是迁移自己的
                // SELECT：列名与它读的完全一致，够用即可——这里是夹具，不是 schema 正本。
                for ddl in [
                    "CREATE TABLE IF NOT EXISTS kovi_bot_personality (
                        id INTEGER PRIMARY KEY, payload JSONB NOT NULL,
                        updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
                    )",
                    "CREATE TABLE IF NOT EXISTS kovi_bot_user_profiles (
                        user_id BIGINT PRIMARY KEY, payload JSONB NOT NULL,
                        updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
                    )",
                    "CREATE TABLE IF NOT EXISTS kovi_bot_group_profiles (
                        group_id BIGINT PRIMARY KEY, payload JSONB NOT NULL,
                        updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
                    )",
                    "CREATE TABLE IF NOT EXISTS kovi_bot_conversation_summaries (
                        summary_key TEXT PRIMARY KEY, summary TEXT NOT NULL,
                        updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
                    )",
                ] {
                    query(ddl)
                        .execute(&pool)
                        .await
                        .expect("create legacy fixture table");
                }

                // 这条键就用线上真实存在的那个：迁移的意义全在"当天已发几条"上。
                let key = "proactive:global";
                query("DELETE FROM yunxi_proactive_states WHERE scope = 'global' AND scope_id IS NULL")
                    .execute(&pool)
                    .await
                    .expect("clean core fixture");
                query("DELETE FROM kovi_bot_proactive_state WHERE state_key = $1")
                    .bind(key)
                    .execute(&pool)
                    .await
                    .expect("clean legacy fixture");
                let sent_at = Utc::now() - chrono::Duration::minutes(5);
                let day_key = sent_at.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string();
                query(
                    "INSERT INTO kovi_bot_proactive_state
                        (state_key, last_decision_at, last_sent_at, day_key, daily_sent_count)
                     VALUES ($1, NULL, $2, $3, 3)",
                )
                .bind(key)
                .bind(sent_at)
                .bind(&day_key)
                .execute(&pool)
                .await
                .expect("insert legacy proactive fixture");

                let report = service.migrate_bot_state(false).await.expect("migrate");
                assert!(report.proactive_states_migrated >= 1, "{report:?}");
                assert_eq!(report.proactive_states_unparsable, 0);

                let decoded = crate::yunxi::proactive_state_store::decode_state_key(key)
                    .expect("key decodes");
                let state = proactive_store
                    .load(&decoded)
                    .await
                    .expect("load")
                    .expect("core row exists");
                assert_eq!(state.day_key, day_key);
                assert_eq!(state.daily_sent_count, 3, "当天已发条数必须原值照搬");
                assert!(state.last_sent_at.is_some());

                // 幂等：重跑不会把 `daily_sent_count` 再 +1（那是 `record` 的语义，
                // 不是迁移的语义）。
                let repeat = service.migrate_bot_state(false).await.expect("migrate again");
                assert_eq!(repeat.proactive_states_migrated, 0, "{repeat:?}");
                let after = proactive_store
                    .load(&decoded)
                    .await
                    .expect("load")
                    .expect("core row exists");
                assert_eq!(after.daily_sent_count, 3);

                query("DELETE FROM yunxi_proactive_states WHERE scope = 'global' AND scope_id IS NULL")
                    .execute(&pool)
                    .await
                    .expect("cleanup core");
                query("DELETE FROM kovi_bot_proactive_state WHERE state_key = $1")
                    .bind(key)
                    .execute(&pool)
                    .await
                    .expect("cleanup legacy");
            });
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn postgres_backfill_is_idempotent_and_rollback_keeps_legacy_rows() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("connect postgres");
                let suffix = Uuid::new_v4().simple().to_string();
                let person_id = Uuid::new_v4();
                let subject_id = 9_000_000_000_000_i64
                    + i64::from(Uuid::new_v4().as_bytes()[0]);
                let memory_id = format!("migration-fixture-{suffix}");
                query("CREATE TABLE IF NOT EXISTS kovi_bot_memories (
                    id TEXT PRIMARY KEY, subject_id BIGINT, scope_type TEXT,
                    context TEXT NOT NULL, occurred_at TIMESTAMPTZ NOT NULL,
                    importance SMALLINT NOT NULL, payload JSONB NOT NULL
                )")
                .execute(&pool)
                .await
                .expect("create legacy fixture");
                // **三张目标表必须委托给各自的 store 建，不能在这里手写第二份。**
                //
                // 2026-10-03 全量评审 §8.2：这里原有一份手写 DDL，与正本
                // （`identity_store.rs` / `memory_store.rs`）**连的是同一个 DATABASE_URL**
                // 且两边都是 `CREATE TABLE IF NOT EXISTS` ⇒ 谁先跑谁定形状。而它已经漂移：
                // `yunxi_external_identities` 缺 `created_at`、两列 `COLLATE "C"`、
                // 两条 CHECK 与外键；`yunxi_memories` 缺 `subject`/`source`、
                // `tags` 缺 DEFAULT、缺五条 CHECK。CI 里 identity/memory 用例排在前面，
                // 正本先建、夹具变成空操作，所以漂移被顺序掩盖；单跑本用例会把库
                // 塑造成错的形状，且再无修复路径（CREATE 是空操作，`created_at`
                // 从来没有过 ALTER）。
                //
                // 与 AGENTS.md §1.0 同一条规矩：**让第二份不存在，而不是记得同时改两处。**
                // 正本里的 `initialize_schema` 是幂等的，且会做列迁移与校验。
                let identity_store = std::sync::Arc::new(
                    crate::yunxi::identity_store::PostgresIdentityStore::new(pool.clone()),
                );
                identity_store
                    .initialize_schema()
                    .await
                    .expect("identity schema");
                crate::yunxi::memory_store::PostgresMemoryStore::new(
                    std::sync::Arc::clone(&identity_store),
                    pool.clone(),
                )
                .initialize_schema()
                .await
                .expect("memory schema");
                // 判据固化：这三列只存在于正本，旧夹具那份 DDL 里没有它们。
                // 谁把夹具改回手写 DDL，这条就会红（干净的 CI 库上必现）。
                for column in ["created_at", "subject", "source"] {
                    let table = if column == "created_at" {
                        "yunxi_external_identities"
                    } else {
                        "yunxi_memories"
                    };
                    let present = query_scalar::<Postgres, i64>(
                        "SELECT COUNT(*) FROM information_schema.columns
                         WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2",
                    )
                    .bind(table)
                    .bind(column)
                    .fetch_one(&pool)
                    .await
                    .expect("read column fixture");
                    assert_eq!(
                        present, 1,
                        "{table}.{column} 缺失：目标表必须由 store 的 initialize_schema 建，\
                         不能在用例里手写第二份 DDL（评审 §8.2）"
                    );
                }
                query("INSERT INTO yunxi_persons (id) VALUES ($1) ON CONFLICT DO NOTHING")
                    .bind(person_id)
                    .execute(&pool)
                    .await
                    .expect("insert person fixture");
                query("INSERT INTO yunxi_external_identities (platform, external_id, person_id)
                       VALUES ('qq', $1, $2) ON CONFLICT DO NOTHING")
                    .bind(subject_id.to_string())
                    .bind(person_id)
                    .execute(&pool)
                    .await
                    .expect("insert identity fixture");
                let entry = MemoryEntry {
                    id: memory_id.clone(),
                    content: "migration fixture".to_owned(),
                    timestamp: chrono::DateTime::<Utc>::from_timestamp(
                        1_700_000_000,
                        123_456_789,
                    )
                    .expect("fixed submicrosecond timestamp")
                    .with_timezone(&chrono::Local),
                    memory_type: MemoryType::Event,
                    importance: 7,
                    tags: vec!["fixture".to_owned()],
                    context: "private_chat".to_owned(),
                    subject_id: Some(subject_id),
                };
                query("INSERT INTO kovi_bot_memories
                    (id, subject_id, scope_type, context, occurred_at, importance, payload)
                    VALUES ($1, $2, 'private', 'private_chat', $3, 7, $4)
                    ON CONFLICT (id) DO UPDATE SET payload = EXCLUDED.payload")
                    .bind(&memory_id)
                    .bind(entry.subject_id)
                    .bind(entry.timestamp.with_timezone(&Utc))
                    .bind(serde_json::to_value(&entry).expect("encode fixture"))
                    .execute(&pool)
                    .await
                    .expect("insert legacy fixture");
                // The shared integration database can contain unrelated legacy
                // rows. Start just before this fixture and process one row so
                // report counters describe this test's fixture only.
                let fixture_cursor = query_scalar::<Postgres, String>(
                    "SELECT id FROM kovi_bot_memories
                     WHERE id < $1 ORDER BY id DESC LIMIT 1",
                )
                .bind(&memory_id)
                .fetch_optional(&pool)
                .await
                .expect("read fixture cursor");
                let fixture_options = BackfillOptions {
                    batch_size: 1,
                    cursor: fixture_cursor,
                    ..BackfillOptions::default()
                };
                let service = super::MemoryMigrationService::new(
                    pool.clone(),
                    std::sync::Arc::new(
                        crate::yunxi::bot_state::PostgresBotStateStore::new(pool.clone()),
                    ),
                    std::sync::Arc::new(
                        crate::yunxi::proactive_state_store::PostgresProactiveStateStore::new(
                            pool.clone(),
                        ),
                    ),
                );
                let report = service
                    .backfill(fixture_options.clone())
                    .await
                    .expect("backfill fixture");
                assert_eq!(report.inserted_rows, 1);
                let repeat = service
                    .backfill(fixture_options)
                    .await
                    .expect("repeat backfill fixture");
                assert_eq!(repeat.already_present_rows, 1);
                assert_eq!(repeat.mismatched_rows, 0);
                let validation = service.validate(Some(report.batch_id)).await.expect("validate fixture");
                assert_eq!(validation.matching_rows, 1);
                assert_eq!(validation.changed_rows, 0);
                let rollback = service.rollback(report.batch_id, false).await.expect("rollback fixture");
                assert_eq!(rollback.deleted_rows, 1);
                assert_eq!(rollback.skipped_changed_rows, 0);
                let legacy_count = query_scalar::<Postgres, i64>(
                    "SELECT COUNT(*) FROM kovi_bot_memories WHERE id = $1",
                )
                .bind(&memory_id)
                .fetch_one(&pool)
                .await
                .expect("legacy row survives");
                assert_eq!(legacy_count, 1);
                query("DELETE FROM kovi_bot_memories WHERE id = $1").bind(&memory_id).execute(&pool).await.ok();
                query("DELETE FROM yunxi_external_identities WHERE platform = 'qq' AND external_id = $1").bind(subject_id.to_string()).execute(&pool).await.ok();
                query("DELETE FROM yunxi_persons WHERE id = $1").bind(person_id).execute(&pool).await.ok();
            });
    }
}
