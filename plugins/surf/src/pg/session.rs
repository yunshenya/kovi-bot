// SPDX-License-Identifier: GPL-3.0-only
//! One process's surf inbound session: load the Postgres write-back caches,
//! run [`crate::inbound::Host`], flush at the end of the turn.
//!
//! A wake arms `pendingWakeDueAt`. P6 drains held sends when the host asks,
//! and a parked wait is resumed after the caller drops the session lock.
//! [`Session::pump`] (the adapter waits out `batchWindowMs`, then calls it)
//! assembles the prompt and stores it on the conversation.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, TimeZone, Utc};
use sqlx_core::query::query;
use sqlx_core::query_as::query_as;
use sqlx_core::query_scalar::query_scalar;
use sqlx_core::row::Row;
use sqlx_core::types::Json;
use sqlx_postgres::PgPool;

use super::stamps;
use crate::agent::{self, AgentOptions, Completer, LoopOutcome, ParkedLoop};
use crate::config_stamps::{Reconcile, StampBook};
use crate::export;
use crate::inbound::{Host, HostCfg, TurnReport};
use crate::js::Val;
use crate::loops;
use crate::memory_fold::{self, flat_memory_paths};
use crate::persona::RolePack;
use crate::pg::{self, PgMemoryCardStore};
use crate::qq_port::QqPort;
use crate::rng::Rng;
use crate::runtime::InboundMessage;
use crate::slang::normalize_slang_entry;
use crate::social::export_conversation;
use crate::sticker::ensure_sticker_index;

pub struct Session {
    pub host: Host,
    pool: PgPool,
    memory: PgMemoryCardStore,
    wake_cursor: String,
    audit_id: Option<i64>,
    ledger_id: Option<i64>,
}

/// 工作线程只能产生候选结果，提交和发布都由持有当前会话的调用者执行。
pub struct MemoryMaintenance {
    memory: PgMemoryCardStore,
    prompt: memory_fold::MemoryPrompts,
    started_at: f64,
}

impl Session {
    /// 同时借出 `host` 与记忆归档。
    ///
    /// 工具循环需要两者（`qq_memory_search` 会查全量档案），而它们同属一个
    /// 结构体，分开借会冲突；借两个不相交字段是安全的。
    pub fn host_and_memory(&mut self) -> (&mut Host, &mut PgMemoryCardStore) {
        (&mut self.host, &mut self.memory)
    }

    pub async fn open(
        pool: PgPool,
        pack: RolePack,
        rng: Box<dyn Rng + Send + Sync>,
    ) -> Result<Self, sqlx_core::Error> {
        pg::migrate(&pool).await?;
        let character = pack.id.clone();
        let mut memory = PgMemoryCardStore::load(pool.clone(), &character).await?;
        let mut records = load_records(&pool, &character).await?;
        let now = now_fallback();
        // 记录表是全量事实，卡片只是被 `maxRecords` 截断的窗口：先按归档表补齐
        // 没进过档的记录，否则它们永远轮不到归档（线上 9,180 条只归档了 4,611 条）。
        let known = memory.archived_ids().clone();
        let paths = memory_fold::flat_memory_paths();
        let backfilled =
            crate::memory_card::backfill_full_archive(&mut memory, &paths, &records, &known, now);
        if backfilled > 0 {
            tracing::info!("surf: 归档补齐 {backfilled} 条记录表里没进过档的记录");
        }
        // 归档标记只活在卡片里，卡片被截断就丢；折叠前按归档表补回来，
        // 否则每次启动都会把整张卡重新归档一遍。
        memory.stamp_archived(&mut records, &crate::memory_card::iso(now));
        let prompt = memory_fold::merge_with_prompts(&mut memory, &records, now);
        memory.flush().await?;
        let mut cfg = HostCfg::from_pack(&pack);
        load_mode(&pool, &mut cfg).await?;
        load_blocks(&pool, &mut cfg).await?;
        // 账本按自然日汇总；把日键一起绑上，之后每次读闸都会先跨天滚动
        // （`HostCfg::daily_cost`），进程跨零点长跑不会把昨天的花费带进今天。
        let daily_cost = daily_qq_cost(&pool, now).await?;
        cfg.seed_daily_cost(now, daily_cost);
        let mut host = Host::new(pack, cfg, rng);
        let deep = crate::pg::memory_deep::load(&pool, &character).await?;
        host.facts = deep.facts;
        host.style_cards = deep.styles;
        host.distill_through = deep.checkpoints;
        host.memory_prompt = prompt.global;
        host.memory_prompts = prompt.by_scope;
        host.slang_entries = load_slang(&pool).await?;
        host.stickers = load_stickers(&pool).await?;
        let (indexed, changed) = ensure_sticker_index(&host.stickers);
        host.stickers = indexed;
        if changed {
            save_stickers(&pool, &host.stickers).await?;
        }
        host.initial_prompts = load_initial_prompts(&pool).await?;
        if let Some(state) = load_purpose(&pool, &character).await? {
            host.purpose_state = state;
        }
        host.group_speakers = load_group_speakers(&pool).await?;
        host.plans = super::plan::load(&pool).await?;
        host.plans_dirty = crate::plan::recover_interrupted(&mut host.plans, now);
        host.greeting_sent_date = load_greeting_date(&pool).await?;
        host.schedules = crate::schedule::book_from_rows(&host.plans);
        // 自查窗口是宿主投的固定骨架：缺了就补，已有的保留原状态。
        let owner = host.cfg.owner_qq.trim().to_string();
        if !owner.is_empty()
            && crate::plan::seed_checkins(
                &mut host.plans,
                &format!("private:{owner}"),
                now_fallback(),
            )
        {
            host.plans_dirty = true;
        }
        Ok(Self {
            host,
            pool,
            memory,
            wake_cursor: String::new(),
            audit_id: None,
            ledger_id: None,
        })
    }

    /// 确认任务状态时只提交任务，不让无关的后台写入影响是否开始执行。
    pub async fn save_plans(&mut self) -> Result<(), sqlx_core::Error> {
        if self.host.plans_dirty {
            super::plan::store(&self.pool, &self.host.plans).await?;
            self.host.plans_dirty = false;
        }
        Ok(())
    }

    /// Persist purpose state, reminder receipts, greeting date, and slang rows
    /// touched by a background pass.
    pub async fn save_background(&mut self) -> Result<(), sqlx_core::Error> {
        // routine 行先于 plans 落库：它们本身就是 plans 的一部分。
        self.save_schedules().await?;
        if self.host.purpose_dirty {
            save_purpose(
                &self.pool,
                &self.host.cfg.character_id,
                &self.host.purpose_state,
            )
            .await?;
            self.host.purpose_dirty = false;
        }
        self.save_plans().await?;
        if self.host.greeting_dirty {
            save_greeting(
                &self.pool,
                &self.host.greeting_sent_date,
                self.host.greeting_retry_delay_ms,
            )
            .await?;
            self.host.greeting_dirty = false;
        }
        if self.host.slang_dirty {
            save_slang(&self.pool, &self.host.slang_entries).await?;
            self.host.slang_dirty = false;
        }
        Ok(())
    }

    /// 把内存里的 routine 覆盖书投影成 `surf_plans` 的两行。
    ///
    /// 这两行是**唯一持久化位置**：`scheduled_tasks` 改完书之后由这里落库，
    /// 启动时用 [`crate::schedule::book_from_rows`] 还原。owner 还没解析出来
    /// （启动早期）时保留 `dirty`，等下一拍再写。
    pub async fn save_schedules(&mut self) -> Result<(), sqlx_core::Error> {
        let owner = self.host.cfg.owner_qq.trim().to_string();
        if owner.is_empty() {
            return Ok(());
        }
        let now = now_fallback();
        let key = format!("private:{owner}");
        // 自查行与 routine 行一样是宿主投影：owner 解析出来之后补齐。
        if crate::plan::seed_checkins(&mut self.host.plans, &key, now) {
            self.host.plans_dirty = true;
        }
        let has_rows = self.host.plans.iter().any(crate::plan::is_routine);
        if !self.host.schedules_dirty && has_rows {
            return Ok(());
        }
        let rows = crate::schedule::routine_rows(
            &self.host.schedules,
            &key,
            &self.host.cfg.greeting_hhmm,
            now,
        );
        self.host
            .plans
            .retain(|plan| !crate::plan::is_routine(plan));
        self.host.plans.extend(rows);
        self.host.plans_dirty = true;
        self.host.schedules_dirty = false;
        Ok(())
    }

    pub fn memory_records(&self, now: f64) -> Val {
        let paths = flat_memory_paths();
        crate::memory_card::load_memory_card(&self.memory, &paths, now)
            .map(|card| card.get("records").clone())
            .unwrap_or_else(|| Val::Arr(vec![]))
    }

    pub async fn flush_conversation(&mut self, key: &str) -> Result<(), sqlx_core::Error> {
        self.flush_key(key).await
    }

    /// 选出本轮应当蒸馏的会话窗口。只读会话状态，不调模型、不写库。
    ///
    /// 条件：没有正在跑的回合、距上次发起至少 5 分钟、积压至少 20 条新消息。
    /// 每次最多两个会话，避免一个 tick 里连续调多次模型。
    pub fn distill_due(&mut self, now: f64) -> Vec<crate::deep_memory::DistillWindow> {
        let mut out = Vec::new();
        let budget = self.host.cfg.token_guard.max_daily_cost_cny;
        if budget > 0.0 && self.host.cfg.daily_cost(now) >= budget {
            return out;
        }
        let keys: Vec<String> = self.host.conversations.keys().cloned().collect();
        for key in keys {
            if out.len() >= 2 {
                break;
            }
            let Some(st) = self.host.conversations.get(&key) else {
                continue;
            };
            if st.get("agentBusy").is_true() || st.get("pendingWait").is_object() {
                continue;
            }
            let through = self.host.distill_through.get(&key).copied().unwrap_or(0);
            let last = self.host.distill_at.get(&key).copied().unwrap_or(0.0);
            if !crate::pg::memory_deep::due(last, now) {
                continue;
            }
            let mut messages = Vec::new();
            for message in st.get("recentMessages").as_array().unwrap_or(&[]) {
                let seq = message.get("seq").to_number();
                if !seq.is_finite() || seq <= through as f64 {
                    continue;
                }
                let text = message
                    .get("plain")
                    .or(message.get("text"))
                    .to_string_or_empty();
                let text = text.trim().to_string();
                if text.is_empty() {
                    continue;
                }
                messages.push(crate::deep_memory::WindowMessage {
                    seq: seq as i64,
                    message_id: message.get("messageId").to_string_or_empty(),
                    sender: message.get("sender").to_string_or_empty(),
                    user_id: message.get("userId").to_string_or_empty(),
                    text,
                    is_self: message.get("isSelf").is_true(),
                    at: message.get("time").to_number(),
                });
            }
            if messages.len() < 20 {
                continue;
            }
            if messages.len() > 40 {
                messages = messages.split_off(messages.len() - 40);
            }
            let existing = self.host.facts.get(&key).cloned().unwrap_or_default();
            out.push(crate::deep_memory::DistillWindow {
                scope_key: key.clone(),
                messages,
                existing,
            });
            self.host.distill_at.insert(key, now);
        }
        out
    }

    /// 把一次校验过的蒸馏结果写进库与进程内缓存。只有全部写成功才推进 checkpoint。
    pub async fn apply_distill(
        &mut self,
        window: &crate::deep_memory::DistillWindow,
        output: &crate::deep_memory::ValidatedDistill,
        now: f64,
    ) -> Result<(), sqlx_core::Error> {
        let Some(first) = window.messages.iter().map(|msg| msg.seq).min() else {
            return Ok(());
        };
        let through = window.max_seq();
        let character = self.host.cfg.character_id.clone();
        let mut tx = self.pool.begin().await?;
        if !super::memory_deep::advance_checkpoint(
            &mut *tx,
            &character,
            &window.scope_key,
            first,
            through,
        )
        .await?
        {
            tx.rollback().await?;
            // 可能上次提交成功但连接中断、回执丢失。此时也要同步内存，
            // 否则下一轮仍会选到同一窗口。
            if self
                .host
                .distill_through
                .get(&window.scope_key)
                .copied()
                .unwrap_or(0)
                < first
            {
                let deep = super::memory_deep::load(&self.pool, &character).await?;
                self.host.facts = deep.facts;
                self.host.style_cards = deep.styles;
                self.host.distill_through = deep.checkpoints;
            }
            return Ok(());
        }
        let mut facts = self
            .host
            .facts
            .get(&window.scope_key)
            .cloned()
            .unwrap_or_default();
        for new in &output.facts {
            match crate::deep_memory::plan_fact(new, &facts, || {
                uuid::Uuid::new_v4().simple().to_string()
            }) {
                crate::deep_memory::FactAction::Insert(id) => {
                    let mut fact =
                        crate::deep_memory::MemoryFact::from_new(new, id, &window.scope_key, now);
                    fact.id = super::memory_deep::insert_fact(&mut *tx, &character, &fact).await?;
                    facts.push(fact);
                }
                crate::deep_memory::FactAction::Reinforce { index, .. } => {
                    if let Some(fact) = facts.get_mut(index) {
                        crate::deep_memory::reinforce(fact, new, now);
                        if !super::memory_deep::update_fact(&mut *tx, &character, fact).await? {
                            fact.id =
                                super::memory_deep::insert_fact(&mut *tx, &character, fact).await?;
                        }
                    }
                }
            }
        }
        if facts.len() > 4000 {
            facts.sort_by(|left, right| {
                right
                    .last_seen_at
                    .partial_cmp(&left.last_seen_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            facts.truncate(4000);
        }

        // 表达卡只从群里学、只在群里用；私聊的措辞不搬到群聊。
        let mut cards = self.host.style_cards.clone();
        let styles = if window.scope_key.starts_with("group:") {
            crate::deep_memory::observed_styles(window, &output.styles, &cards)
        } else {
            Vec::new()
        };
        if !styles.is_empty() {
            // 已在本事务拿到会话检查点锁，按库内最新证据累计，不能用另一个会话的旧缓存覆盖。
            let mut group =
                super::memory_deep::load_styles(&mut *tx, &character, Some(&window.scope_key))
                    .await?;
            let mut changed = HashSet::new();
            for new in &styles {
                let key = crate::deep_memory::dedupe_key(&new.style, "style");
                let index = group
                    .iter()
                    .position(|card| crate::deep_memory::dedupe_key(&card.style, "style") == key)
                    .unwrap_or_else(|| {
                        group.push(crate::deep_memory::StyleCard {
                            id: uuid::Uuid::new_v4().simple().to_string(),
                            scope_key: window.scope_key.clone(),
                            situation: new.situation.clone(),
                            style: new.style.clone(),
                            evidence: Vec::new(),
                            mentions: 1,
                            last_seen_at: now,
                        });
                        group.len() - 1
                    });
                let card = &mut group[index];
                let before = card.evidence.len();
                card.reinforce(new, now);
                if card.evidence.len() > before {
                    changed.insert(index);
                }
            }
            for index in changed {
                let card = &mut group[index];
                card.id = super::memory_deep::upsert_style(&mut *tx, &character, card).await?;
            }
            cards.retain(|card| card.scope_key != window.scope_key);
            cards.extend(group);
        }
        if cards.len() > 500 {
            cards.sort_by(|left, right| {
                right
                    .last_seen_at
                    .partial_cmp(&left.last_seen_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            cards.truncate(500);
        }
        tx.commit().await?;
        self.host.facts.insert(window.scope_key.clone(), facts);
        self.host.style_cards = cards;
        self.host
            .distill_through
            .insert(window.scope_key.clone(), through);
        Ok(())
    }

    /// Message ids that this bot successfully sent, according to the send
    /// audit stream. History catch-up uses this to tell her own sends from
    /// self messages produced by another client on the same QQ account.
    pub async fn bot_sent_message_ids(
        &self,
        ids: &[String],
    ) -> Result<HashSet<String>, sqlx_core::Error> {
        let numeric: Vec<i64> = ids
            .iter()
            .filter_map(|id| id.trim().parse::<i64>().ok())
            .collect();
        if numeric.is_empty() {
            return Ok(HashSet::new());
        }
        // `messageId` is stored as a JSON number, which Postgres renders as
        // `1645893124.0`; compare numerically and return the canonical text.
        let rows: Vec<(String,)> = query_as(
            "SELECT DISTINCT (((payload->>'messageId')::numeric)::bigint)::text
               FROM surf_audit_events
              WHERE stream = 'sends'
                AND payload->>'status' = 'sent'
                AND payload->>'messageId' ~ '^-?[0-9]+(\\.0)?$'
                AND ((payload->>'messageId')::numeric)::bigint = ANY($1)",
        )
        .bind(&numeric)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Ensure one conversation is in memory, loading it from Postgres if this
    /// process has not seen it yet. Used by the workshop watcher after a restart
    /// so a completed background job can still wake the owner with a valid token.
    pub async fn ensure_conversation(&mut self, key: &str, now: f64) -> bool {
        if self.host.conversations.contains_key(key) {
            return true;
        }
        match load_conversation(&self.pool, key).await {
            Ok(Some(st)) => {
                self.host.restore_conversation(key, st, now);
                true
            }
            Ok(None) => false,
            Err(error) => {
                tracing::warn!("surf: 加载会话 {key} 失败: {error}");
                false
            }
        }
    }

    /// Like [`Self::ensure_conversation`], but creates an empty conversation
    /// only when the row truly does not exist. Background wakes need this: a
    /// fresh process has an empty host map, and creating a blank state for a
    /// conversation that *does* exist in Postgres means the next flush writes
    /// that blank `runtime` over the stored history (2026-11-06: the 08:00
    /// greeting wiped the owner's private chat).
    ///
    /// A row that exists but cannot be decoded is left untouched and reported
    /// as `false`: overwriting it would be worse than skipping one wake.
    pub async fn ensure_conversation_loaded(&mut self, key: &str, now: f64) -> bool {
        if self.host.conversations.contains_key(key) {
            return true;
        }
        match load_conversation(&self.pool, key).await {
            Ok(None) => {
                self.host.conv_mut(key);
                true
            }
            Ok(Some(st)) => {
                self.host.restore_conversation(key, st, now);
                true
            }
            Err(error) => {
                tracing::warn!("surf: 加载会话 {key} 失败: {error}");
                false
            }
        }
    }

    /// Load the conversations a background tick may wake before it plans
    /// anything. Purpose outreach and morning greetings run before any inbound
    /// message has hydrated the owner's private chat; creating a blank state
    /// there would overwrite the stored history on the first flush. Due
    /// reminders are hydrated too: they can point at any conversation.
    pub async fn hydrate_background_conversations(&mut self, now: f64) {
        if let Err(error) = self.restore_due_wakes(now).await {
            tracing::warn!("surf: 载入到期唤醒失败，下一轮重试: {error}");
        }
        let mut keys: Vec<String> = Vec::new();
        if let Some(key) = loops::owner_key(&self.host) {
            keys.push(key);
        }
        if let Some(key) = loops::greeting_key(&self.host) {
            keys.push(key);
        }
        // 她自己的安排：到点要叫醒/要发提醒的会话先载入。提醒可以指向任意会话，
        // 任务目前只会是主人私聊；规则写在一起，以后有别的来源不用再猜。
        for plan in &self.host.plans {
            if plan.get("status").as_str() == Some(crate::plan::STATUS_PLANNED)
                && plan.get("dueAt").to_number() <= now
            {
                let key = plan.get("key").to_string_or_empty();
                if !key.is_empty() && self.host.key_allowed(&key) {
                    keys.push(key);
                }
            }
        }
        keys.sort();
        keys.dedup();
        for key in keys {
            if !self.ensure_conversation_loaded(&key, now).await {
                tracing::warn!("surf: 后台唤醒加载会话 {key} 失败，本轮跳过");
            }
        }
    }

    /// 重启丢失进程内的定时器。按键分页取回到期快照，已加载、损坏或被
    /// 屏蔽的行不会长期挡住下一页。内存中有更新时不再用库里的旧值覆盖。
    async fn restore_due_wakes(&mut self, now: f64) -> Result<(), sqlx_core::Error> {
        const PAGE: i64 = 64;
        let rows: Vec<(String, Json<serde_json::Value>)> = query_as(
            "SELECT key, runtime FROM surf_conversations
             WHERE key > $1 AND (
                (COALESCE(runtime->>'pendingWakeReason', '') <> ''
                 AND runtime->'pendingWakeDueAt' > '0'::jsonb
                 AND runtime->'pendingWakeDueAt' <= $2::jsonb)
                OR (COALESCE(runtime->>'rateRetryReason', '') <> ''
                    AND runtime->'rateRetryDueAt' > '0'::jsonb
                    AND runtime->'rateRetryDueAt' <= $2::jsonb))
             ORDER BY key LIMIT $3",
        )
        .bind(&self.wake_cursor)
        .bind(Json(now))
        .bind(PAGE)
        .fetch_all(&self.pool)
        .await?;
        self.wake_cursor = if rows.len() == PAGE as usize {
            rows.last().expect("full page").0.clone()
        } else {
            String::new()
        };
        for (key, Json(value)) in rows {
            if !self.host.key_allowed(&key) || self.host.conversations.contains_key(&key) {
                continue;
            }
            match decode_conversation(&key, &value) {
                Ok(st) => {
                    self.host.restore_conversation(&key, st, now);
                }
                Err(error) => tracing::warn!("surf: 到期唤醒跳过损坏的会话 {key}: {error}"),
            }
        }
        Ok(())
    }

    /// 只在到期时创建副本。调用者必须先释放会话锁再等待工作线程。
    pub async fn start_memory_maintenance(
        &mut self,
        now: f64,
    ) -> Result<Option<tokio::task::JoinHandle<MemoryMaintenance>>, sqlx_core::Error> {
        if !loops::memory_maintenance_due(&self.host, now) {
            return Ok(None);
        }
        self.memory.flush().await?;
        let Some(mut memory) = self.memory.maintenance_snapshot() else {
            return Ok(None);
        };
        Ok(Some(tokio::task::spawn_blocking(move || {
            let prompt = loops::run_memory_maintenance(&mut memory, now);
            MemoryMaintenance {
                memory,
                prompt,
                started_at: now,
            }
        })))
    }

    /// 并发写卡或更换会话会使结果失效。下次 tick 重新尝试，不推进维护时间。
    pub async fn finish_memory_maintenance(
        &mut self,
        mut result: MemoryMaintenance,
    ) -> Result<bool, sqlx_core::Error> {
        if !self.memory.accepts_maintenance(&result.memory)
            || !loops::memory_maintenance_due(&self.host, result.started_at)
        {
            return Ok(false);
        }
        result.memory.flush().await?;
        self.memory.adopt_maintenance(result.memory);
        loops::publish_memory_maintenance(&mut self.host, result.prompt, result.started_at);
        Ok(true)
    }

    pub async fn handle(
        &mut self,
        msg: &InboundMessage,
        now: f64,
    ) -> Result<TurnReport, sqlx_core::Error> {
        let key = msg.key();
        if !self.host.conversations.contains_key(&key)
            && let Some(st) = load_conversation(&self.pool, &key).await?
        {
            self.host.restore_conversation(&key, st, now);
        }
        let previous_seq = self
            .host
            .conversations
            .get(&key)
            .map(|st| st.get("lastUnreadSeq").to_number() as i64);
        let report = self.host.handle_message(msg, &mut self.memory, now);
        // 只有入站命令实际移除了已加载的会话，才把删除传播到库里。
        if let Some(seq) = previous_seq
            && !self.host.conversations.contains_key(&key)
        {
            self.reset_conversation(&key, seq).await?;
        } else {
            self.flush_key(&key).await?;
        }
        self.memory.flush().await?;
        self.flush_side().await?;
        Ok(report)
    }

    /// Compare the adopted config stamps with disk and persist `config-stamps`
    /// when memory and disk agree and the document is behind. A file edit since
    /// adopt is returned and not written.
    pub async fn reconcile_config_stamps(
        &self,
        adopted: &StampBook,
        disk: &StampBook,
    ) -> Result<Reconcile, sqlx_core::Error> {
        let stored = stamps::load_config_stamps(&self.pool).await?;
        let decision = crate::config_stamps::reconcile(adopted, disk, &stored);
        if let Reconcile::PersistDisk = decision {
            stamps::store_config_stamps(&self.pool, disk).await?;
        }
        Ok(decision)
    }

    /// Re-read the block list (`surf_block_list`) onto this session.
    pub async fn reload_access(&mut self) -> Result<(), sqlx_core::Error> {
        self.host.cfg.deny_groups.clear();
        self.host.cfg.deny_private.clear();
        load_blocks(&self.pool, &mut self.host.cfg).await
    }

    /// Fold `surf_memory_records` into the card again and refresh the prompt block.
    pub async fn reload_memory(&mut self, now: f64) -> Result<(), sqlx_core::Error> {
        let mut records = load_records(&self.pool, &self.host.cfg.character_id).await?;
        self.memory
            .stamp_archived(&mut records, &crate::memory_card::iso(now));
        let prompt = memory_fold::merge_with_prompts(&mut self.memory, &records, now);
        self.memory.flush().await?;
        self.host.memory_prompt = prompt.global;
        self.host.memory_prompts = prompt.by_scope;
        Ok(())
    }

    pub async fn insert_memory_record(
        &mut self,
        record: &Val,
        now: f64,
    ) -> Result<(), sqlx_core::Error> {
        let id = record.get("id").to_string_or_empty();
        let scope = record.get("scope").to_string_or_empty();
        let scope = if scope.is_empty() {
            "qq"
        } else {
            scope.as_str()
        };
        let importance = record.get("importance").to_number().clamp(1.0, 100.0) as i16;
        let created = ms_to_dt(now).unwrap_or_else(Utc::now);
        query(
            "INSERT INTO surf_memory_records (
                character_id, id, scope, text, importance, clarity, pinned, owner_related,
                created_at, record, origin
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'surf')
             ON CONFLICT (character_id, id) DO UPDATE SET record = EXCLUDED.record, text = EXCLUDED.text",
        )
        .bind(&self.host.cfg.character_id)
        .bind(&id)
        .bind(scope)
        .bind(record.get("text").to_string_or_empty())
        .bind(importance)
        .bind(record.get("clarity").to_string_or_empty())
        .bind(record.get("pinned").is_true())
        .bind(record.get("source").to_string_or_empty().contains("owner"))
        .bind(created)
        .bind(Json(record.to_json()))
        .execute(&self.pool)
        .await?;
        self.reload_memory(now).await
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn note_ledger(&mut self, line: Val) -> Result<(), sqlx_core::Error> {
        self.host.ledger.push(line);
        self.flush_side().await
    }

    /// Run the agent loop for a stored wake prompt, then flush tool state.
    /// When `deliver_outbound` is set, held sends are drained before the flush.
    /// A [`LoopOutcome::Parked`] wait must be resumed with [`Self::resume_agent`]
    /// after the caller drops the session lock.
    pub async fn run_agent<C: Completer, Q: QqPort>(
        &mut self,
        key: &str,
        prompt: &str,
        completer: &mut C,
        qq: &mut Q,
        now: f64,
    ) -> Result<LoopOutcome, sqlx_core::Error> {
        let outcome = agent::run(
            &mut self.host,
            &mut self.memory,
            key,
            prompt,
            completer,
            qq,
            now,
            AgentOptions::default(),
        )
        .await;
        self.flush_agent(key).await?;
        Ok(outcome)
    }

    pub async fn resume_agent<C: Completer, Q: QqPort>(
        &mut self,
        parked: ParkedLoop,
        completer: &mut C,
        qq: &mut Q,
        now: f64,
    ) -> Result<LoopOutcome, sqlx_core::Error> {
        let key = parked.key.clone();
        let outcome =
            agent::resume(&mut self.host, &mut self.memory, parked, completer, qq, now).await;
        self.flush_agent(&key).await?;
        Ok(outcome)
    }

    /// 回合落库：**只写、不删**。
    ///
    /// 只有入站 `/reset` 会删除会话和初始提示词，由 [`Self::handle`] 自己落库。回合这边
    /// 遇到"内存里没有"只可能是两种情况：会话从没载入过（重启后游戏事件抢在后台
    /// 水合之前进来，2026-12-11 评审发现），或者回合中途被入站 `/reset` 清掉、库里
    /// 已经删过。两种都不该在这里再删一次。
    pub async fn flush_agent(&mut self, key: &str) -> Result<(), sqlx_core::Error> {
        if self.host.conversations.contains_key(key) {
            self.flush_key(key).await?;
        } else {
            tracing::warn!("surf: 回合落库时会话 {key} 不在内存里，跳过会话写入（不删除库里的行）");
        }
        self.flush_side().await?;
        if self.host.slang_dirty {
            save_slang(&self.pool, &self.host.slang_entries).await?;
            self.host.slang_dirty = false;
        }
        if self.host.stickers_dirty {
            save_stickers(&self.pool, &self.host.stickers).await?;
            self.host.stickers_dirty = false;
        }
        // 回合里改过 routine 覆盖（`scheduled_tasks`）就先投影再落盘。
        self.save_schedules().await?;
        self.save_plans().await?;
        upsert_session(&self.pool, key).await?;
        Ok(())
    }

    pub async fn pump(&mut self, now: f64) -> Result<Vec<TurnReport>, sqlx_core::Error> {
        let reports = self.host.pump(now);
        let keys: Vec<String> = reports.iter().map(|r| r.key.clone()).collect();
        for key in keys {
            self.flush_key(&key).await?;
        }
        self.flush_side().await?;
        Ok(reports)
    }

    /// surfcore-shaped documents for the parity harness.
    pub fn documents(&self) -> Documents {
        let convs: Vec<(String, Val)> = self
            .host
            .conversations
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        Documents {
            social_v2: export::social_v2_document(self.host.cfg.paused, &convs),
            slang: export::slang_document(&self.host.slang_entries),
            stickers: export::stickers_document(&self.host.stickers),
            memory_prompt: self.host.memory_prompt.clone(),
        }
    }

    /// 旧窗口可能仍在模型端。重置与序号下界原子提交，保留提取过的事实；
    /// 新消息从下界之后开始，旧窗口的结果会被检查点拦下。
    async fn reset_conversation(&mut self, key: &str, seq: i64) -> Result<(), sqlx_core::Error> {
        let mut tx = self.pool.begin().await?;
        let through = seq.max(self.host.distill_through.get(key).copied().unwrap_or(0));
        super::memory_deep::save_checkpoint(&mut *tx, &self.host.cfg.character_id, key, through)
            .await?;
        query("DELETE FROM surf_conversations WHERE key = $1")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        query("DELETE FROM surf_initial_prompts WHERE key = $1")
            .bind(key)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.host.initial_prompts.remove(key);
        self.host.distill_through.insert(key.to_owned(), through);
        self.host.distill_at.remove(key);
        Ok(())
    }

    async fn flush_key(&mut self, key: &str) -> Result<(), sqlx_core::Error> {
        let Some(st) = self.host.conversations.get(key) else {
            return Ok(());
        };
        save_conversation(&self.pool, key, st).await?;
        if let Some(text) = self.host.initial_prompts.get(key) {
            query(
                "INSERT INTO surf_initial_prompts (key, text) VALUES ($1, $2)
                 ON CONFLICT (key) DO UPDATE SET text = EXCLUDED.text, updated_at = NOW()",
            )
            .bind(key)
            .bind(text)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    async fn flush_side(&mut self) -> Result<(), sqlx_core::Error> {
        flush_queue(&self.pool, &mut self.host.audits, &mut self.audit_id).await?;
        flush_queue(&self.pool, &mut self.host.ledger, &mut self.ledger_id).await?;
        save_mode(&self.pool, &self.host.cfg).await?;
        Ok(())
    }
}

trait QueuedEvent: Sync {
    const TABLE: &'static str;
    fn insert(
        &self,
        pool: &PgPool,
        id: i64,
    ) -> impl Future<Output = Result<(), sqlx_core::Error>> + Send;
}

impl QueuedEvent for Val {
    const TABLE: &'static str = "surf_token_ledger";

    async fn insert(&self, pool: &PgPool, id: i64) -> Result<(), sqlx_core::Error> {
        insert_ledger(pool, id, self).await
    }
}

/// 队首在提交前保留原位。用表自身的序列预留主键，即使提交回执丢失，
/// 再次写入仍使用同一个 id。永久无效的单行报错隔离，不反复堵塞队尾。
async fn flush_queue<T: QueuedEvent>(
    pool: &PgPool,
    queue: &mut Vec<T>,
    pending_id: &mut Option<i64>,
) -> Result<(), sqlx_core::Error> {
    while let Some(entry) = queue.first() {
        let id = match *pending_id {
            Some(id) => id,
            None => {
                let id = query_scalar("SELECT nextval(pg_get_serial_sequence($1, 'id'))")
                    .bind(T::TABLE)
                    .fetch_one(pool)
                    .await?;
                *pending_id = Some(id);
                id
            }
        };
        let result = entry.insert(pool, id).await;
        if let Err(error) = &result {
            let db = error.as_database_error();
            let code = db.and_then(|db| db.code());
            let invalid_stream =
                db.and_then(|db| db.constraint()) == Some("surf_audit_events_stream_check");
            if !matches!(code.as_deref(), Some("22P05" | "22021" | "22003")) && !invalid_stream {
                return result;
            }
            tracing::error!(
                table = T::TABLE,
                id,
                ?code,
                "surf: 隔离无法写入的单条事件，保留后续队列"
            );
        }
        queue.remove(0);
        *pending_id = None;
        result?;
    }
    Ok(())
}

impl QueuedEvent for (&str, Val) {
    const TABLE: &'static str = "surf_audit_events";

    async fn insert(&self, pool: &PgPool, id: i64) -> Result<(), sqlx_core::Error> {
        let (stream, payload) = self;
        let at = ms_to_dt(parse_at(payload.get("at"))).unwrap_or_else(Utc::now);
        query(
            "INSERT INTO surf_audit_events (id, stream, at, payload) VALUES ($1, $2, $3, $4)
           ON CONFLICT (id) DO NOTHING",
        )
        .bind(id)
        .bind(stream)
        .bind(at)
        .bind(Json(payload.to_json()))
        .execute(pool)
        .await?;
        Ok(())
    }
}

pub struct Documents {
    pub social_v2: String,
    pub slang: String,
    pub stickers: String,
    pub memory_prompt: String,
}

fn now_fallback() -> f64 {
    Utc::now().timestamp_millis() as f64
}

fn ms_to_dt(ms: f64) -> Option<DateTime<Utc>> {
    if !ms.is_finite() || ms <= 0.0 {
        return None;
    }
    Utc.timestamp_millis_opt(ms as i64).single()
}

fn parse_at(v: &Val) -> f64 {
    let s = v.to_string_or_empty();
    if s.is_empty() {
        return v.to_number();
    }
    chrono::DateTime::parse_from_rfc3339(&s)
        .map(|t| t.timestamp_millis() as f64)
        .unwrap_or(0.0)
}

async fn load_records(pool: &PgPool, character: &str) -> Result<Vec<Val>, sqlx_core::Error> {
    let rows: Vec<(Json<serde_json::Value>, bool)> = query_as(
        "SELECT record, owner_related FROM surf_memory_records
          WHERE character_id = $1 ORDER BY created_at ASC, id ASC",
    )
    .bind(character)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(Json(v), owner_related)| {
            let mut record = Val::from_json(&v);
            // 记录里的 JSON 不带 owner 标签，只有这一列知道；不打上去，「和主人」
            // 分区就是空的（卡片分区和淘汰豁免都看标签）。
            if owner_related {
                let mut tags: Vec<Val> = record
                    .get("tags")
                    .as_array()
                    .map(|tags| tags.to_vec())
                    .unwrap_or_default();
                if !tags.iter().any(|tag| tag.to_js_string() == "owner") {
                    tags.push(Val::str("owner"));
                    record.set("tags", Val::Arr(tags));
                }
            }
            record
        })
        .collect())
}

/// 群号 → 最近说过话的显示名。代发按人名找群要在**冷启动**也能用，
/// 而会话是懒加载的（`ensure_conversation`），所以这里单独装一份只读索引。
async fn load_group_speakers(
    pool: &PgPool,
) -> Result<HashMap<String, Vec<String>>, sqlx_core::Error> {
    let rows: Vec<(String, Option<String>)> = query_as(
        "SELECT c.key, m->>'sender'
         FROM surf_conversations c
         CROSS JOIN LATERAL jsonb_array_elements(
             CASE WHEN jsonb_typeof(c.runtime->'recentMessages') = 'array'
                  THEN c.runtime->'recentMessages'
                  ELSE '[]'::jsonb END
         ) m
         WHERE c.key LIKE 'group:%'
           AND COALESCE(m->>'isSelf', 'false') <> 'true'",
    )
    .fetch_all(pool)
    .await?;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (key, sender) in rows {
        let Some(sender) = sender else { continue };
        let sender = sender.trim();
        if sender.is_empty() {
            continue;
        }
        let names = out.entry(key).or_default();
        if names.len() < 80 && !names.iter().any(|known| known == sender) {
            names.push(sender.to_string());
        }
    }
    Ok(out)
}

async fn load_conversation(pool: &PgPool, key: &str) -> Result<Option<Val>, sqlx_core::Error> {
    let row: Option<(Json<serde_json::Value>,)> =
        query_as("SELECT runtime FROM surf_conversations WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await?;
    row.map(|(Json(v),)| decode_conversation(key, &v))
        .transpose()
}

fn decode_conversation(key: &str, value: &serde_json::Value) -> Result<Val, sqlx_core::Error> {
    if !value
        .get("wakeConfig")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(sqlx_core::Error::Decode(
            format!("会话 {key} 的 runtime 缺少有效的 wakeConfig，保留原快照").into(),
        ));
    }
    Ok(Val::from_json(value))
}

async fn save_conversation(pool: &PgPool, key: &str, st: &Val) -> Result<(), sqlx_core::Error> {
    let saved = export_conversation(st);
    let wake = Json(st.get("wakeConfig").to_json());
    let closure = Json(if st.get("closure").is_object() {
        st.get("closure").to_json()
    } else {
        serde_json::json!({})
    });
    let topics = Json(st.get("activeTopics").to_json());
    let thoughts = Json(st.get("pendingThoughts").to_json());
    let impressions = Json(st.get("memberImpressions").to_json());
    let bypass = Json(if st.get("fishGuardBypass").is_object() {
        st.get("fishGuardBypass").to_json()
    } else {
        serde_json::json!({})
    });
    query(
        "INSERT INTO surf_conversations (
            key, wake_config, closure, bootstrap_sent, last_wake_reason,
            last_ai_reply_at, last_action_at, last_incoming_at, wake_suspended_until,
            send_failure_streak, last_unread_seq, last_read_through_seq,
            active_topics, pending_thoughts, member_impressions, fish_guard_bypass, runtime
         ) VALUES (
            $1, $2, $3, $4, $5,
            $6, $7, $8, $9,
            $10, $11, $12,
            $13, $14, $15, $16, $17
         )
         ON CONFLICT (key) DO UPDATE SET
            wake_config = EXCLUDED.wake_config,
            closure = EXCLUDED.closure,
            bootstrap_sent = EXCLUDED.bootstrap_sent,
            last_wake_reason = EXCLUDED.last_wake_reason,
            last_ai_reply_at = EXCLUDED.last_ai_reply_at,
            last_action_at = EXCLUDED.last_action_at,
            last_incoming_at = EXCLUDED.last_incoming_at,
            wake_suspended_until = EXCLUDED.wake_suspended_until,
            send_failure_streak = EXCLUDED.send_failure_streak,
            last_unread_seq = EXCLUDED.last_unread_seq,
            last_read_through_seq = EXCLUDED.last_read_through_seq,
            active_topics = EXCLUDED.active_topics,
            pending_thoughts = EXCLUDED.pending_thoughts,
            member_impressions = EXCLUDED.member_impressions,
            fish_guard_bypass = EXCLUDED.fish_guard_bypass,
            runtime = EXCLUDED.runtime,
            updated_at = NOW()",
    )
    .bind(key)
    .bind(wake)
    .bind(closure)
    .bind(st.get("bootstrapSent").is_true())
    .bind({
        let reason = saved.get("lastWakeReason").to_string_or_empty();
        if reason.is_empty() {
            None
        } else {
            Some(reason)
        }
    })
    .bind(ms_to_dt(saved.get("lastAiReplyAt").to_number()))
    .bind(ms_to_dt(saved.get("lastActionAt").to_number()))
    .bind(ms_to_dt(saved.get("lastIncomingAt").to_number()))
    .bind(ms_to_dt(saved.get("wakeSuspendedUntil").to_number()))
    .bind(saved.get("sendFailureStreak").to_number() as i32)
    .bind(saved.get("lastUnreadSeq").to_number() as i64)
    .bind(saved.get("lastReadThroughSeq").to_number() as i64)
    .bind(topics)
    .bind(thoughts)
    .bind(impressions)
    .bind(bypass)
    .bind(Json(st.to_json()))
    .execute(pool)
    .await?;
    Ok(())
}

async fn load_mode(pool: &PgPool, cfg: &mut HostCfg) -> Result<(), sqlx_core::Error> {
    let row: Option<(String, Option<String>, Json<serde_json::Value>)> =
        query_as("SELECT mode, role, payload FROM surf_mode WHERE singleton")
            .fetch_optional(pool)
            .await?;
    if let Some((mode, role, Json(payload))) = row {
        cfg.role_mode = mode;
        if let Some(role) = role.filter(|r| !r.is_empty()) {
            cfg.role_name = role;
        }
        let payload = Val::from_json(&payload);
        let current = payload.get("currentMode").to_string_or_empty();
        if current == "reserved2" || current == "closed-agent" {
            cfg.current_mode = current;
        }
        cfg.paused = payload.get("paused").is_true();
    }
    Ok(())
}

async fn save_mode(pool: &PgPool, cfg: &HostCfg) -> Result<(), sqlx_core::Error> {
    let payload = Json(serde_json::json!({
        "currentMode": cfg.current_mode,
        "paused": cfg.paused,
    }));
    let role: Option<&str> = if cfg.role_name.is_empty() {
        None
    } else {
        Some(cfg.role_name.as_str())
    };
    query(
        "INSERT INTO surf_mode (singleton, mode, role, payload) VALUES (TRUE, $1, $2, $3)
         ON CONFLICT (singleton) DO UPDATE SET mode = EXCLUDED.mode, role = EXCLUDED.role, payload = EXCLUDED.payload, updated_at = NOW()",
    )
    .bind(&cfg.role_mode)
    .bind(role)
    .bind(payload)
    .execute(pool)
    .await?;
    Ok(())
}

/// 黑名单里的一条。对外只读视图，给后台列表与 `HostCfg` 装载共用。
#[derive(Debug, Clone)]
pub struct BlockEntry {
    pub kind: String,
    pub target_id: i64,
    pub note: String,
    pub created_at: Option<DateTime<Utc>>,
}

/// 读整张黑名单（按 kind、号码排序）。
pub async fn block_entries(pool: &PgPool) -> Result<Vec<BlockEntry>, sqlx_core::Error> {
    let rows = query(
        "SELECT kind, target_id, note, created_at FROM surf_block_list ORDER BY kind, target_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| BlockEntry {
            kind: row.try_get("kind").unwrap_or_default(),
            target_id: row.try_get("target_id").unwrap_or(0),
            note: row.try_get("note").unwrap_or_default(),
            created_at: row.try_get("created_at").ok(),
        })
        .collect())
}

/// 写一条黑名单（幂等：同一条只更新备注，保留原 `created_at`）。
/// `kind` 只接受 `group` / `friend`（表上的 CHECK 兜底）。
pub async fn insert_block(
    pool: &PgPool,
    kind: &str,
    target_id: i64,
    note: &str,
) -> Result<(), sqlx_core::Error> {
    query(
        "INSERT INTO surf_block_list (kind, target_id, note) VALUES ($1, $2, $3)
         ON CONFLICT (kind, target_id) DO UPDATE SET note = EXCLUDED.note",
    )
    .bind(kind)
    .bind(target_id)
    .bind(note)
    .execute(pool)
    .await?;
    Ok(())
}

/// 删一条黑名单，返回这一条是否真的存在（后台据此区分 404 与成功）。
pub async fn delete_block(
    pool: &PgPool,
    kind: &str,
    target_id: i64,
) -> Result<bool, sqlx_core::Error> {
    let affected = query("DELETE FROM surf_block_list WHERE kind = $1 AND target_id = $2")
        .bind(kind)
        .bind(target_id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(affected > 0)
}

async fn load_blocks(pool: &PgPool, cfg: &mut HostCfg) -> Result<(), sqlx_core::Error> {
    for entry in block_entries(pool).await? {
        let id = entry.target_id.to_string();
        match entry.kind.as_str() {
            "group" => cfg.deny_groups.push(id),
            // 表上的 CHECK 只允许 friend / group；未知值不猜，按"没这条"处理。
            "friend" => cfg.deny_private.push(id),
            _ => {}
        }
    }
    Ok(())
}

async fn load_slang(pool: &PgPool) -> Result<Vec<Val>, sqlx_core::Error> {
    let rows: Vec<(Json<serde_json::Value>,)> =
        query_as("SELECT payload FROM surf_slang ORDER BY term")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(Json(v),)| normalize_slang_entry(&Val::from_json(&v)))
        .filter(|e| !e.get("content").to_string_or_empty().is_empty())
        .collect())
}

async fn load_stickers(pool: &PgPool) -> Result<Vec<Val>, sqlx_core::Error> {
    let rows: Vec<(Json<serde_json::Value>,)> =
        query_as("SELECT payload FROM surf_stickers ORDER BY number NULLS LAST, id")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(Json(v),)| Val::from_json(&v))
        .collect())
}

async fn save_stickers(pool: &PgPool, entries: &[Val]) -> Result<(), sqlx_core::Error> {
    for entry in entries {
        let id = entry.get("id").to_string_or_empty();
        if id.is_empty() {
            continue;
        }
        let number = entry.get("no").to_number();
        let number = if number > 0.0 && number.is_finite() {
            Some(number as i32)
        } else {
            None
        };
        let status_emotions = Json(entry.get("emotionAlt").to_json());
        query(
            "INSERT INTO surf_stickers (id, number, remark, emotions, payload)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (id) DO UPDATE SET
                number = EXCLUDED.number,
                remark = EXCLUDED.remark,
                emotions = EXCLUDED.emotions,
                payload = EXCLUDED.payload,
                updated_at = NOW()",
        )
        .bind(&id)
        .bind(number)
        .bind(entry.get("desc").to_string_or_empty())
        .bind(status_emotions)
        .bind(Json(entry.to_json()))
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn load_initial_prompts(
    pool: &PgPool,
) -> Result<std::collections::HashMap<String, String>, sqlx_core::Error> {
    let rows: Vec<(String, String)> = query_as("SELECT key, text FROM surf_initial_prompts")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

async fn daily_qq_cost(pool: &PgPool, now: f64) -> Result<f64, sqlx_core::Error> {
    let start = crate::token_guard::local_day_start(now, crate::token_guard::DEFAULT_TZ);
    let at = ms_to_dt(start).unwrap_or_else(Utc::now);
    let cost: f64 = query_scalar(
        "SELECT COALESCE(SUM(cny), 0)::float8 FROM surf_token_ledger WHERE bucket = 'qq' AND at >= $1",
    )
    .bind(at)
    .fetch_one(pool)
    .await?;
    Ok(cost)
}

/// 一条账本行的输入 + 输出 token 数；负数/NaN 归零。
///
/// 之前 `surf_token_daily.payload.tokens` 固定写 0，后台能看到花费却没有 token
/// 数——而这两列本来就来自同一行。
fn ledger_tokens(line: &Val) -> f64 {
    let total = line.get("b").get("input").to_number() + line.get("b").get("output").to_number();
    if total.is_finite() {
        total.max(0.0)
    } else {
        0.0
    }
}

async fn insert_ledger(pool: &PgPool, id: i64, line: &Val) -> Result<(), sqlx_core::Error> {
    let bucket = if line.get("key").to_string_or_empty().starts_with("group:")
        || line.get("key").to_string_or_empty().starts_with("private:")
    {
        "qq"
    } else {
        "other"
    };
    let cny = line.get("cny").to_number();
    let cny = if cny.is_finite() { cny } else { 0.0 };
    let at = ms_to_dt(line.get("t").to_number()).unwrap_or_else(Utc::now);
    let mut tx = pool.begin().await?;
    let inserted = query(
        "INSERT INTO surf_token_ledger (at, bucket, model, input_tokens, output_tokens, cny, payload, id)
         VALUES ($1, $2, $3, $4, $5, $6::float8, $7, $8)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(at)
    .bind(bucket)
    .bind(line.get("model").to_string_or_empty())
    .bind(line.get("b").get("input").to_number() as i64)
    .bind(line.get("b").get("output").to_number() as i64)
    .bind(cny)
    .bind(Json(line.to_json()))
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() == 0 {
        return tx.commit().await;
    }
    let day = export::today_key(line.get("t").to_number());
    let pair = Json(serde_json::json!({ "cost": cny, "tokens": ledger_tokens(line) }));
    query(
        "INSERT INTO surf_token_daily (day, bucket, payload) VALUES ($1::date, $2, $3)
         ON CONFLICT (day, bucket) DO UPDATE SET
            payload = jsonb_build_object(
                'cost', COALESCE((surf_token_daily.payload->>'cost')::float8, 0) + COALESCE(($3::jsonb->>'cost')::float8, 0),
                'tokens', COALESCE((surf_token_daily.payload->>'tokens')::float8, 0) + COALESCE(($3::jsonb->>'tokens')::float8, 0)
            )",
    )
    .bind(&day)
    .bind(bucket)
    .bind(pair)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// `token-usage.jsonl` from the ledger.
pub async fn export_ledger_jsonl(pool: &PgPool) -> Result<String, sqlx_core::Error> {
    let rows: Vec<(Json<serde_json::Value>,)> =
        query_as("SELECT payload FROM surf_token_ledger ORDER BY id")
            .fetch_all(pool)
            .await?;
    let vals: Vec<Val> = rows
        .into_iter()
        .map(|(Json(v),)| Val::from_json(&v))
        .collect();
    Ok(export::jsonl(&vals))
}

async fn save_slang(pool: &PgPool, entries: &[Val]) -> Result<(), sqlx_core::Error> {
    for entry in entries {
        let term = entry.get("content").to_string_or_empty();
        if term.is_empty() {
            continue;
        }
        let status = entry.get("status").to_string_or_empty();
        let status = if matches!(
            status.as_str(),
            "candidate" | "pending" | "confirmed" | "rejected"
        ) {
            status
        } else {
            "candidate".into()
        };
        query(
            "INSERT INTO surf_slang (term, status, payload) VALUES ($1, $2, $3)
             ON CONFLICT (term) DO UPDATE SET status = EXCLUDED.status, payload = EXCLUDED.payload, updated_at = NOW()",
        )
        .bind(&term)
        .bind(status)
        .bind(Json(entry.to_json()))
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn load_purpose(pool: &PgPool, character: &str) -> Result<Option<Val>, sqlx_core::Error> {
    let row: Option<Json<serde_json::Value>> =
        query_scalar("SELECT state FROM surf_purpose_state WHERE character_id = $1")
            .bind(character)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|Json(value)| Val::from_json(&value)))
}

async fn save_purpose(pool: &PgPool, character: &str, state: &Val) -> Result<(), sqlx_core::Error> {
    query(
        "INSERT INTO surf_purpose_state (character_id, state) VALUES ($1, $2)
         ON CONFLICT (character_id) DO UPDATE SET state = EXCLUDED.state, updated_at = NOW()",
    )
    .bind(character)
    .bind(Json(state.to_json()))
    .execute(pool)
    .await?;
    Ok(())
}

async fn load_greeting_date(pool: &PgPool) -> Result<String, sqlx_core::Error> {
    let row: Option<Json<serde_json::Value>> =
        query_scalar("SELECT value FROM surf_documents WHERE name = 'greetings'")
            .fetch_optional(pool)
            .await?;
    Ok(row
        .map(|Json(value)| {
            Val::from_json(&value)
                .get("lastMorningDate")
                .to_string_or_empty()
        })
        .unwrap_or_default())
}

async fn save_greeting(pool: &PgPool, date: &str, retry_ms: f64) -> Result<(), sqlx_core::Error> {
    let value = serde_json::json!({
        "lastMorningDate": date,
        "retryDelayMs": retry_ms,
    });
    query(
        "INSERT INTO surf_documents (name, value) VALUES ('greetings', $1)
         ON CONFLICT (name) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()",
    )
    .bind(Json(value))
    .execute(pool)
    .await?;
    Ok(())
}

async fn upsert_session(pool: &PgPool, key: &str) -> Result<(), sqlx_core::Error> {
    query(
        "INSERT INTO surf_sessions (key, dsh_session_id, policy_signature)
         VALUES ($1, $2, $3)
         ON CONFLICT (key) DO UPDATE SET updated_at = NOW()",
    )
    .bind(key)
    .bind(format!("surf:{key}"))
    .bind("reserved2-qq40")
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ledger_tokens;
    use crate::js::Val;

    /// `surf_token_daily.payload.tokens` 必须来自账本行的 input+output；
    /// 之前固定写 0，后台只能看到花费、看不到 token。
    ///
    /// 变异：把 `insert_ledger` 里的 `ledger_tokens(line)` 改回 `0` ⇒ 本条仍绿
    /// （它测的是纯函数），但汇总接口会退回 0；接线由 `daily_tokens` 的调用点保证。
    #[test]
    fn ledger_tokens_sum_input_and_output() {
        let line = Val::obj().with("b", Val::obj().with("input", 120.0).with("output", 30.0));
        assert_eq!(ledger_tokens(&line), 150.0);
        assert_eq!(ledger_tokens(&Val::obj()), 0.0);
        let negative = Val::obj().with("b", Val::obj().with("input", -5.0).with("output", 2.0));
        assert_eq!(ledger_tokens(&negative), 0.0);
    }
}
