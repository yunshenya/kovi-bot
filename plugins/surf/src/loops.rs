// SPDX-License-Identifier: GPL-3.0-only
//! Background passes for `engine = "surf"`: purpose outreach, due reminders,
//! slang candidates, memory-card maintenance, history catch-up, and (off by
//! default) morning greetings.
//!
//! Nothing here sleeps and nothing here opens a socket. The live adapter calls
//! these under a short session lock, drops the lock for the agent loop and for
//! OneBot, then comes back to record the receipt. `HostCfg::background` stays
//! false on the legacy engine, and every entry point returns without writing.

use std::collections::HashSet;

use crate::fish_guard;
use crate::greeting::{self, GreetingMode};
use crate::history::{self, HistoryConfig, HistorySummary};
use crate::inbound::Host;
use crate::js::Val;
use crate::memory_card::maintain_memory_card;
use crate::memory_fold::{MemoryPrompts, flat_memory_paths};
use crate::outreach;
use crate::purpose_engine::{self, default_purpose_config};
use crate::qq_port::QqPort;
use crate::rollout::RolloutStage;
use crate::slang::{self, ResearchSlang};
use crate::store::memory::MemoryCardStore;
use crate::token_guard::{self, DEFAULT_TZ};
use crate::tools;

/// `setInterval(purposeTick, 60s)` — surfcore `src/bridge.js:11824`.
pub const PURPOSE_TICK_MS: f64 = 60_000.0;
/// Receipt watchdog — surfcore `src/bridge.js:11714`.
pub const PURPOSE_RECEIPT_MS: f64 = 20.0 * 60.0 * 1000.0;
/// Memory-card merge cadence — spec M27, plugin writer every 10 minutes.
pub const MEMORY_MAINTAIN_INTERVAL_MS: f64 = 10.0 * 60.0 * 1000.0;

const MINUTE: f64 = 60_000.0;
const HOUR: f64 = 60.0 * MINUTE;

#[derive(Clone, Debug, PartialEq)]
pub enum PurposeScan {
    /// 主动扫描关闭（`purpose_enabled = false`），或这一轮不适用。
    Off,
    Skip {
        reason: String,
        next_fire_at: f64,
    },
    Deliver {
        key: String,
        prompt: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum PurposeEnd {
    /// The agent turn finished. `text` is the model's last message (the memo).
    Completed { text: String },
    /// The turn stopped without a normal completion.
    Failed { text: String },
    /// The prompt never reached the agent.
    DeliveryFailed,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReminderEffect {
    Fired {
        id: String,
        key: String,
    },
    Cancelled {
        id: String,
        reason: String,
    },
    /// Rate, silence, or a port that does not send. Try again next tick.
    LeftPending {
        id: String,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SlangReport {
    pub key: String,
    pub due: bool,
    pub applied: bool,
    pub added: u32,
    pub updated: u32,
}

#[derive(Clone, Debug)]
pub struct HistoryJob {
    pub key: String,
    pub kind: String,
    pub id: i64,
    pub watermark: f64,
    pub limit: u32,
}

#[derive(Clone, Debug)]
pub struct HistoryApply {
    pub summary: HistorySummary,
    pub batch_wait_ms: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct GreetingDelivery {
    pub key: String,
    pub prompt: String,
    pub catch_up: bool,
}

fn background(host: &Host) -> bool {
    host.cfg.background && host.engine_live() && host.cfg.rollout != RolloutStage::Off
}

/// One purpose decision at `now`. Mutates purpose state on skip and deliver.
/// A run already in flight returns [`PurposeScan::Skip`] with reason `busy`
/// and does not start another one.
pub fn scan_purpose(
    host: &mut Host,
    memory_records: &Val,
    now: f64,
    friend_ok: Option<bool>,
) -> PurposeScan {
    if !background(host) {
        return PurposeScan::Off;
    }
    if settle_overdue_run(host, now) {
        // The watchdog consumed the in-flight run. This tick may start another
        // only when the schedule says it is due.
    } else if host.purpose_run.is_object() {
        let at = host.purpose_run.get("at").to_number();
        return PurposeScan::Skip {
            reason: "busy".into(),
            next_fire_at: at + PURPOSE_RECEIPT_MS,
        };
    }
    let owner = digits(&host.cfg.owner_qq);
    if owner.is_empty() {
        return PurposeScan::Skip {
            reason: "no-owner".into(),
            next_fire_at: 0.0,
        };
    }
    if !host.cfg.purpose_enabled {
        return PurposeScan::Skip {
            reason: "disabled".into(),
            next_fire_at: 0.0,
        };
    }
    if host.cfg.current_mode != "reserved2" {
        return PurposeScan::Skip {
            reason: "mode".into(),
            next_fire_at: now + 5.0 * MINUTE,
        };
    }
    let key = format!("private:{owner}");
    if !host.key_allowed(&key) {
        return PurposeScan::Skip {
            reason: "owner-not-allowed".into(),
            next_fire_at: now + HOUR,
        };
    }
    // 后台唤醒绝不能凭空造一个会话：`flush_conversation` 会把空白 runtime
    // upsert 覆盖库里的历史（2026-11-06：08:00 的早安就这样清掉了前一晚的
    // 私聊）。适配器在本轮扫描前已经把私聊载入内存；这里缺就是没载成功。
    let config = purpose_config(host, &key);
    prepare_state(host, now, &config);
    // 老会话第一次跑这个版本：把历史里没人接的主动消息补成计数。
    if let Some(st) = host.conversations.get_mut(&key) {
        outreach::ensure_bootstrapped(st, now);
    }
    // 连着几条没人接就先收声：软性主动私聊不跟主人的沉默对抗。
    let gate = host
        .conversations
        .get(&key)
        .map(outreach::gate)
        .unwrap_or_default();
    if gate.blocked {
        let next = host.purpose_state.get("nextFireAt").to_number();
        let already =
            host.purpose_state.get("lastSkip").get("reason").as_str() == Some("owner-silent");
        if !already {
            // 第一次进入静默：把原因写进 `lastSkip`（后台状态会显示它），
            // 否则要等旧的 `nextFireAt` 到点才看得见。
            tracing::info!(
                "[surf] private:{} 连续 {} 条主动私聊没人接，进入静默（主人开口后恢复）",
                owner,
                gate.streak as i64
            );
            let retry = if next.is_finite() && next > now {
                next
            } else {
                now + outreach::DORMANT_RETRY_MS
            };
            return mark_skip(host, now, "owner-silent", retry);
        }
        // 已经排过静默期就只报状态，不每分钟重写一遍 `nextFireAt`。
        if next.is_finite() && next > now {
            return PurposeScan::Skip {
                reason: "owner-silent".into(),
                next_fire_at: next,
            };
        }
        return mark_skip(host, now, "owner-silent", now + outreach::DORMANT_RETRY_MS);
    }
    let idle = owner_idle(host, &key, now);
    let busy = host
        .conversations
        .get(&key)
        .is_some_and(|st| st.get("agentBusy").is_true());
    let env = Val::obj()
        .with("enabled", true)
        .with("modeOk", true)
        .with("dshReady", true)
        .with("paused", host.cfg.paused)
        .with("ownerAllowed", true)
        .with("busy", busy)
        .with("ownerIdleMs", idle)
        .with("friendOk", true)
        .with("budgetBlocked", false);
    let mut state = std::mem::take(&mut host.purpose_state);
    let decision =
        purpose_engine::evaluate_purpose_tick(now, &config, &mut state, &env, host.rng_mut());
    host.purpose_state = state;
    if decision.get("action").as_str() != Some("run") {
        let reason = decision.get("reason").to_string_or_empty();
        let next = decision.get("nextFireAt").to_number();
        return mark_skip(host, now, &reason, next);
    }
    let times = host
        .conversations
        .get(&key)
        .map(|st| st.get("wakeTimes").clone())
        .unwrap_or_else(|| Val::Arr(vec![]));
    let daily_cost = host.cfg.daily_cost(now);
    let budget = token_guard::evaluate_wake_budget(
        &key,
        &times,
        now,
        &host.cfg.token_guard,
        &Val::Num(daily_cost),
        false,
        DEFAULT_TZ,
    );
    if budget.blocked {
        // 花费闸用自然日语义文案（guard 的 `error` 是 surfcore 的「近 24 小时」
        // 原文，只留给 parity fixture；目的回合的 skip reason 会进后台状态，
        // 不能继续传播那句误导话）。
        let detail = if budget.reason == Some("cost") {
            token_guard::cost_gate_detail(
                budget.cost.unwrap_or(0.0),
                budget.max_cost.unwrap_or(0.0),
            )
        } else {
            budget.error.unwrap_or_else(|| "token guard".into())
        };
        let reason = format!("budget: {detail}");
        return mark_skip(host, now, &reason, now + 30.0 * MINUTE);
    }
    if friend_ok == Some(false) {
        return mark_skip(host, now, "not-friend", now + 6.0 * HOUR);
    }
    // 只有真正要发起目的回合时才要求会话已载入；quiet/waiting/daily-max
    // 这些既有原因保持原样，不因为后台还没载入而改口径。
    if !host.conversations.contains_key(&key) {
        return mark_skip(host, now, "conversation-not-loaded", now + 5.0 * MINUTE);
    }
    let prompt = prepare_delivery(host, &config, memory_records, &key, &owner, now);
    match prompt {
        Ok(prompt) => PurposeScan::Deliver { key, prompt },
        Err(skip) => skip,
    }
}

fn purpose_config(host: &Host, key: &str) -> Val {
    let mut config = purpose_engine::normalize_purpose_config(
        &Val::obj().with("enabled", host.cfg.purpose_enabled),
        &Val::obj().with("ownerQQ", host.cfg.owner_qq.as_str()),
    );
    // 静默退避直接进 config：`plan_next_fire` 用它放大间隔，提示词用它说明
    // 「他已经连着几条没回」。默认（没有会话状态）保持 1 倍、不再多说。
    let gate = host
        .conversations
        .get(key)
        .map(outreach::gate)
        .unwrap_or_default();
    config.set("conversationKey", Val::str(key));
    config.set("gapMultiplier", Val::Num(gate.gap_multiplier));
    config.set("unanswered", Val::Num(gate.streak));
    config
}

fn prepare_state(host: &mut Host, now: f64, config: &Val) {
    if !host.purpose_state.is_object() || !host.purpose_state.get("version").truthy() {
        host.purpose_state = purpose_engine::create_purpose_state(now);
    } else {
        host.purpose_state = purpose_engine::normalize_purpose_state(&host.purpose_state, now);
    }
    let mut state = std::mem::take(&mut host.purpose_state);
    purpose_engine::ensure_purpose_schedule(&mut state, now, config, host.rng_mut());
    host.purpose_state = state;
}

fn mark_skip(host: &mut Host, now: f64, reason: &str, next: f64) -> PurposeScan {
    purpose_engine::mark_purpose_skip(&mut host.purpose_state, now, &Val::str(reason), next);
    host.purpose_dirty = true;
    PurposeScan::Skip {
        reason: reason.to_string(),
        next_fire_at: next,
    }
}

fn prepare_delivery(
    host: &mut Host,
    config: &Val,
    memory_records: &Val,
    key: &str,
    owner: &str,
    now: f64,
) -> Result<String, PurposeScan> {
    let last_master = host
        .conversations
        .get(key)
        .map(|st| st.get("lastIncomingAt").to_number())
        .unwrap_or(0.0);
    let persona_text = host.pack.core.clone();
    let persona = purpose_engine::analyze_persona(&Val::str(persona_text.as_str()));
    // 只索引本会话的 ID，不在持锁时再复制一遍整张记忆卡。
    let memory_ids: HashSet<&str> = memory_records
        .as_array()
        .unwrap_or_default()
        .iter()
        .filter(|r| purpose_engine::local_memory(r, key))
        .filter_map(|r| r.get("id").as_str())
        .collect();
    let (goals, mut other_goals) = split_purpose_rows(host.purpose_state.get("goals"), |g| {
        matches!(g.get("owner").as_str(), Some("self" | "owner"))
            && local_evidence(g.get("evidence"), key, &memory_ids)
    });
    let (observations, mut other_observations) =
        split_purpose_rows(host.purpose_state.get("observations"), |o| {
            local_evidence(o.get("seenIds"), key, &memory_ids)
        });
    let (pending, _) = scoped_memos(&host.purpose_state, "pending", key);
    let (history, _) = scoped_memos(&host.purpose_state, "history", key);
    let packet = purpose_engine::collect_materials(
        now,
        config,
        &Val::str(owner),
        host.cfg.role_name.as_str(),
        &purpose_conversations(host, key),
        &Val::Arr(vec![]),
        memory_records,
    );
    let materials = packet.get("items").clone();
    let has_self = persona.get("hasText").is_true()
        || materials.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| matches!(item.get("kind").as_str(), Some("memory") | Some("thought")))
        });
    let fresh = fresh_materials(&observations, &materials);
    let derived = purpose_engine::derive_drives(
        host.purpose_state.get("drives"),
        host.purpose_state.get("drivesAt").to_number(),
        &fresh,
        now,
        last_master,
        persona.get("bias"),
    );
    let drives = derived.get("drives").clone();
    let formed = purpose_engine::form_goal_hypotheses(
        &materials,
        &goals,
        &observations,
        &drives,
        now,
        last_master,
        config,
        host.cfg.role_name.as_str(),
        &persona,
    );
    host.purpose_state.set("drives", drives.clone());
    host.purpose_state
        .set("drivesAt", derived.get("drivesAt").clone());
    // 隔离只影响本轮推理。旧记录留在原状态中，继续遵守原有的容量和过期规则。
    other_goals.extend_from_slice(formed.get("goals").as_array().unwrap_or_default());
    other_observations.extend_from_slice(formed.get("observations").as_array().unwrap_or_default());
    host.purpose_state.set("goals", Val::Arr(other_goals));
    host.purpose_state
        .set("observations", Val::Arr(other_observations));
    host.purpose_state.set(
        "lastMaterialCount",
        Val::Num(materials.as_array().map(|items| items.len()).unwrap_or(0) as f64),
    );
    let material_count = materials.as_array().map(|items| items.len()).unwrap_or(0);
    let pending_len = pending.as_array().map(|items| items.len()).unwrap_or(0);
    let min_materials = config
        .get("minMaterials")
        .to_number()
        .max(default_purpose_config().get("minMaterials").to_number());
    if (material_count as f64) < min_materials && pending_len == 0 && !has_self {
        let next = {
            let state = host.purpose_state.clone();
            purpose_engine::plan_next_fire(
                now,
                config,
                state.get("lastRunAt").to_number(),
                state.get("countToday").to_number(),
                host.rng_mut(),
            )
        };
        let reason = format!("no-material({material_count})");
        return Err(mark_skip(host, now, &reason, next));
    }
    let seeds = purpose_engine::mine_purpose_seeds(
        &materials,
        now,
        host.cfg.role_name.as_str(),
        config,
        &drives,
        &history,
        last_master,
    );
    let selection = {
        let goals = formed.get("goals").clone();
        purpose_engine::select_purpose(
            &Val::Arr(seeds),
            &goals,
            &pending,
            &history,
            config,
            &drives,
            now,
            last_master,
            host.rng_mut(),
        )
    };
    let candidate_count = selection
        .get("candidates")
        .as_array()
        .map(|items| items.len())
        .unwrap_or(0) as f64;
    host.purpose_state
        .set("lastCandidateCount", Val::Num(candidate_count));
    if !selection.get("purpose").truthy() {
        let next = {
            let state = host.purpose_state.clone();
            purpose_engine::plan_next_fire(
                now,
                config,
                state.get("lastRunAt").to_number(),
                state.get("countToday").to_number(),
                host.rng_mut(),
            )
        };
        return Err(mark_skip(host, now, "no-purpose", next));
    }
    let planned = selection.get("purpose").clone();
    // `scan_purpose` already refused a missing conversation; keep this read-only.
    let token = host
        .conversations
        .get(key)
        .map(|st| st.get("agentToken").to_string_or_empty())
        .unwrap_or_default();
    let mut prompt = purpose_engine::build_purpose_prompt_with_guard(
        &Val::obj()
            .with("now", now)
            .with("config", config.clone())
            .with("mode", "reserved2")
            .with("ownerUin", owner)
            .with("ownerName", "主人")
            .with("token", token)
            .with("contextBlocks", Val::Arr(context_blocks(host)))
            .with("materials", materials)
            .with("candidates", selection.get("candidates").clone())
            .with("selected", planned.clone())
            .with("pending", pending)
            .with("history", history)
            .with("stats", packet.get("stats").clone())
            .with("drives", drives),
    );
    // 主动回合也给她看得见表情库：找主人说话时同样可以只发一张图。
    prompt.push_str(&purpose_sticker_block(&host.stickers, now));
    purpose_engine::mark_purpose_delivered(&mut host.purpose_state, now, &planned);
    host.purpose_state.set("nextFireAt", Val::Num(0.0));
    host.purpose_dirty = true;
    host.purpose_run = Val::obj()
        .with("at", now)
        .with("key", key)
        .with("planned", planned);
    note_purpose_wake(host, key, now, &prompt);
    Ok(prompt)
}

/// 目的回合的表情块。`build_sticker_context` 与 surfcore 夹具逐字对照，
/// 这里只在生产路径里把它和「先想表情」的提示拼起来。
fn purpose_sticker_block(stickers: &[Val], now: f64) -> String {
    if stickers.is_empty() {
        return String::new();
    }
    let context = crate::sticker::build_sticker_context(stickers, 10.0, now);
    if context.is_empty() {
        return String::new();
    }
    format!(
        "\n\n【这一轮的表情包】\n{context}\n{}",
        crate::sticker::sticker_nudge()
    )
}

fn note_purpose_wake(host: &mut Host, key: &str, now: f64, prompt: &str) {
    let st = host.conversations.get_mut(key).unwrap();
    let mut times = st
        .get("wakeTimes")
        .as_array()
        .map(|items| items.to_vec())
        .unwrap_or_default();
    times.push(Val::Num(now));
    if times.len() > 200 {
        times = times.split_off(times.len() - 200);
    }
    st.set("wakeTimes", Val::Arr(times));
    st.set("lastWakeReason", Val::str("purpose"));
    st.set("lastWakePrompt", Val::str(prompt));
    st.set("lastWakePromptReason", Val::str("purpose"));
}

fn fresh_materials(observations: &Val, materials: &Val) -> Val {
    let mut seen = std::collections::HashSet::new();
    if let Some(observations) = observations.as_array() {
        for observation in observations {
            if let Some(ids) = observation.get("seenIds").as_array() {
                for id in ids {
                    seen.insert(id.to_string_or_empty());
                }
            }
        }
    }
    let fresh: Vec<Val> = materials
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter(|item| {
            let id = item.get("id").to_string_or_empty();
            id.is_empty() || !seen.contains(&id)
        })
        .cloned()
        .collect();
    Val::Arr(fresh)
}

// 旧目标和观察还没有会话字段。所有证据都必须能追溯到这次私聊，
// 包括 owner 在群里说过的话和由群消息衍生的 self 目标。
fn local_evidence(evidence: &Val, key: &str, memory_ids: &HashSet<&str>) -> bool {
    let ids = evidence.as_array().unwrap_or_default();
    !ids.is_empty()
        && ids.iter().all(|item| {
            let Some(id) = item.as_str().or_else(|| item.get("id").as_str()) else {
                return false;
            };
            if id == "persona" {
                return true;
            }
            let Some((source, rest)) = id.split_once(':') else {
                return false;
            };
            match source {
                "qq" | "topic" | "thought" => {
                    rest.strip_prefix(key).is_some_and(|s| s.starts_with(':'))
                }
                "mem" => !rest.is_empty() && memory_ids.contains(rest),
                _ => false,
            }
        })
}

fn split_purpose_rows(rows: &Val, keep: impl Fn(&Val) -> bool) -> (Val, Vec<Val>) {
    let (current, other) = rows
        .as_array()
        .unwrap_or_default()
        .iter()
        .cloned()
        .partition(keep);
    (Val::Arr(current), other)
}

// 旧回执和待续可能综合了整轮（含群聊）素材，仅凭选中项的 sourceId 无法证明来源。
fn scoped_memos(state: &Val, field: &str, key: &str) -> (Val, Vec<Val>) {
    split_purpose_rows(state.get(field), |m| {
        m.get("conversationKey").as_str() == Some(key)
    })
}

fn purpose_conversations(host: &Host, key: &str) -> Val {
    let Some(st) = host.conversations.get(key) else {
        return Val::Arr(vec![]);
    };
    let messages: Vec<Val> = st
        .get("recentMessages")
        .as_array()
        .unwrap_or_default()
        .iter()
        .filter(|m| m.get("isOwner").is_true() || m.get("isSelf").is_true())
        .cloned()
        .collect();
    Val::Arr(vec![
        Val::obj()
            .with("key", key)
            .with("recentMessages", messages)
            .with("activeTopics", st.get("activeTopics").clone())
            .with("pendingThoughts", st.get("pendingThoughts").clone()),
    ])
}

// host.memory_prompt 是角色级卡片。materials 已单独提供本私聊的记忆。
fn context_blocks(host: &Host) -> Vec<Val> {
    let mut blocks = Vec::new();
    if !host.cfg.role_name.is_empty() {
        blocks.push(Val::str(format!("【当前角色】{}", host.cfg.role_name)));
    }
    let persona: String = host.pack.core.chars().take(2200).collect();
    if !persona.trim().is_empty() {
        blocks.push(Val::str(format!(
            "【人格卡（你是这样的人）】\n{}",
            persona.trim()
        )));
    }
    blocks
}

/// 主人的私聊 key（未配置主人 QQ 时为 `None`）。适配器用它决定后台唤醒
/// 前要先把哪个会话从 Postgres 载入内存。
pub fn owner_key(host: &Host) -> Option<String> {
    let owner = digits(&host.cfg.owner_qq);
    (!owner.is_empty()).then(|| format!("private:{owner}"))
}

/// 定时早安的私聊 key（`greeting_uin` 为空时回落到主人 QQ）。
pub fn greeting_key(host: &Host) -> Option<String> {
    let uin = if host.cfg.greeting_uin.trim().is_empty() {
        digits(&host.cfg.owner_qq)
    } else {
        digits(&host.cfg.greeting_uin)
    };
    (!uin.is_empty()).then(|| format!("private:{uin}"))
}

fn owner_idle(host: &Host, key: &str, now: f64) -> f64 {
    let Some(st) = host.conversations.get(key) else {
        return now;
    };
    let last_in = finite_positive(st.get("lastIncomingAt"));
    if last_in <= 0.0 {
        // 从来没说过话的人，不能按「他刚刚还在」处理；他自己发的消息才算
        // 活跃，她那边的回复不算。
        return f64::INFINITY;
    }
    now - last_in
}

fn finite_positive(value: &Val) -> f64 {
    let n = value.to_number();
    if n.is_finite() && n > 0.0 { n } else { 0.0 }
}

fn digits(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(12)
        .collect()
}

/// Close a purpose run after the agent returns. `None` when nothing was in flight.
pub fn settle_purpose(host: &mut Host, now: f64, end: PurposeEnd) -> Option<String> {
    if !host.purpose_run.is_object() {
        return None;
    }
    let run = std::mem::replace(&mut host.purpose_run, Val::Null);
    let key = run.get("key").to_string_or_empty();
    let run_at = run.get("at").to_number();
    let planned = run.get("planned").clone();
    let texts = sent_since(host, &key, run_at);
    let (outcome, memo_text) = match &end {
        PurposeEnd::DeliveryFailed => {
            let count = host.purpose_state.get("countToday").to_number();
            host.purpose_state
                .set("countToday", Val::Num((count - 1.0).max(0.0)));
            ("delivery-failed", String::new())
        }
        PurposeEnd::Completed { text } => {
            if texts.is_empty() {
                ("silent", text.clone())
            } else {
                ("sent", text.clone())
            }
        }
        PurposeEnd::Failed { text } => {
            if texts.is_empty() {
                ("failed", text.clone())
            } else {
                ("sent", text.clone())
            }
        }
    };
    // 这一轮真的发出去了，才记一条「主动私聊」。他要是在这一轮里开口了，
    // 那是她在接话，不是没人理的主动开口。
    if outcome == "sent" {
        let replied = host
            .conversations
            .get(&key)
            .map(|st| finite_positive(st.get("lastIncomingAt")))
            .unwrap_or(0.0);
        if replied < run_at
            && let Some(st) = host.conversations.get_mut(&key)
        {
            outreach::note_sent(st, now);
        }
    }
    let memo =
        purpose_engine::parse_purpose_memo(&Val::str(memo_text.as_str())).unwrap_or_else(Val::obj);
    let text = texts.first().cloned().unwrap_or_default();
    let config = purpose_config(host, &key);
    let mut state = std::mem::take(&mut host.purpose_state);
    // 待续按文本相似度合并/结案，只允许触及本会话。
    let (pending, mut other) = scoped_memos(&state, "pending", &key);
    state.set("pending", pending);
    purpose_engine::apply_purpose_outcome(
        &mut state,
        now,
        &config,
        &Val::str(outcome),
        &Val::str(text.as_str()),
        &memo,
        &planned,
        host.rng_mut(),
    );
    other.extend_from_slice(state.get("pending").as_array().unwrap_or_default());
    state.set("pending", Val::Arr(other));
    purpose_engine::prune_purpose_state(&mut state, now, &config);
    host.purpose_state = state;
    host.purpose_dirty = true;
    Some(outcome.to_string())
}

fn settle_overdue_run(host: &mut Host, now: f64) -> bool {
    if !host.purpose_run.is_object() {
        return false;
    }
    let at = host.purpose_run.get("at").to_number();
    if now - at < PURPOSE_RECEIPT_MS {
        return false;
    }
    let _ = settle_purpose(
        host,
        now,
        PurposeEnd::Failed {
            text: String::new(),
        },
    );
    true
}

pub fn sent_since(host: &Host, key: &str, since: f64) -> Vec<String> {
    let Some(st) = host.conversations.get(key) else {
        return Vec::new();
    };
    st.get("recentMessages")
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter(|message| {
            message.get("isSelf").is_true() && message.get("time").to_number() + 0.5 >= since
        })
        .map(|message| message.get("text").to_string_or_empty())
        .filter(|text| !text.is_empty())
        .collect()
}

/// 主动回合（早安 / 自查 / 排程）结束后记一次「她主动发了消息」。
///
/// 只在主人私聊里记；这一轮里主人刚说过话就不算——那是回应，不是没人理的
/// 主动开口。返回是否真的记上，调用方据此决定要不要把会话状态落库。
pub fn note_outreach_after_turn(host: &mut Host, key: &str, since: f64, now: f64) -> bool {
    if !host.owner_private(key) {
        return false;
    }
    let Some(st) = host.conversations.get(key) else {
        return false;
    };
    let replied = finite_positive(st.get("lastIncomingAt"));
    if replied > 0.0 && replied + 500.0 >= since {
        return false;
    }
    if sent_since(host, key, since).is_empty() {
        return false;
    }
    if let Some(st) = host.conversations.get_mut(key) {
        outreach::note_sent(st, now);
    }
    true
}

/// 到点发一条提醒（`plans` 里系 `kind=reminder` 的条目）。不叫醒模型，直接走
/// 同一条发送路径；一次一条，让调用方在两条之间放掉会话锁。
pub async fn fire_due_reminder<Q: QqPort>(
    host: &mut Host,
    qq: &mut Q,
    now: f64,
) -> Option<ReminderEffect> {
    if !background(host) {
        return None;
    }
    let index = crate::plan::next_reminder(&host.plans, now)?;
    let id = host.plans[index].get("id").to_string_or_empty();
    let key = host.plans[index].get("key").to_string_or_empty();
    let text = host.plans[index]
        .get("goal")
        .to_string_or_empty()
        .trim()
        .to_string();
    if text.is_empty() {
        return Some(cancel_reminder(host, index, &id, "empty", now));
    }
    if !host.key_allowed(&key) {
        return Some(cancel_reminder(host, index, &id, "not-allowed", now));
    }
    // 提醒可以指向任意会话；这条会话没载入时先挂起，不能新建空白状态
    // （新建后一旦 flush，就会把库里的历史覆盖掉）。
    if !host.conversations.contains_key(&key) {
        return Some(ReminderEffect::LeftPending {
            id,
            reason: "conversation-not-loaded".into(),
        });
    }
    let outcome = tools::deliver_plain(host, qq, &key, &text, now).await;
    if outcome.is_error {
        let error = outcome.value.get("error").to_string_or_empty();
        if retry_later(&error) {
            return Some(ReminderEffect::LeftPending { id, reason: error });
        }
        return Some(cancel_reminder(host, index, &id, "send-failed", now));
    }
    if outcome.value.get("sent").to_number() > 0.0 {
        crate::plan::reminder_delivered(&mut host.plans[index], now);
        host.plans_dirty = true;
        return Some(ReminderEffect::Fired { id, key });
    }
    Some(ReminderEffect::LeftPending {
        id,
        reason: "not-delivered".into(),
    })
}

fn cancel_reminder(
    host: &mut Host,
    index: usize,
    id: &str,
    reason: &str,
    now: f64,
) -> ReminderEffect {
    crate::plan::reminder_cancelled(&mut host.plans[index], now, reason);
    host.plans_dirty = true;
    ReminderEffect::Cancelled {
        id: id.to_string(),
        reason: reason.to_string(),
    }
}

fn retry_later(error: &str) -> bool {
    error.contains("频率")
        || error.contains("额度")
        || error.contains("鱼群")
        || error.contains("静默")
        || error.contains("暂停")
}

/// Slang windows that have reached the extract threshold and cooled down.
/// Passing no learner text leaves the window in place (no model, no confirm).
pub fn slang_pass(host: &mut Host, outputs: &[(&str, Option<&str>)], now: f64) -> Vec<SlangReport> {
    if !background(host) || !host.cfg.slang_enabled {
        return Vec::new();
    }
    let keys: Vec<String> = host.conversations.keys().cloned().collect();
    let mut reports = Vec::new();
    for key in keys {
        let len = host
            .conversations
            .get(&key)
            .and_then(|st| st.get("slangWindow").as_array())
            .map(|items| items.len())
            .unwrap_or(0);
        let last = host.slang_extract_at.get(&key).copied().unwrap_or(0.0);
        if !slang::window_due(len, last, now, true) {
            continue;
        }
        let Some(text) = outputs
            .iter()
            .find(|(name, _)| *name == key)
            .and_then(|(_, text)| *text)
        else {
            reports.push(SlangReport {
                key,
                due: true,
                applied: false,
                added: 0,
                updated: 0,
            });
            continue;
        };
        let window = host
            .conversations
            .get(&key)
            .and_then(|st| st.get("slangWindow").as_array())
            .map(|items| items.to_vec())
            .unwrap_or_default();
        let (added, updated) = write_candidates(host, &key, &window, text, now);
        if let Some(st) = host.conversations.get_mut(&key) {
            let mut win = st
                .get("slangWindow")
                .as_array()
                .map(|items| items.to_vec())
                .unwrap_or_default();
            if win.len() >= window.len() {
                win.drain(..window.len());
            } else {
                win.clear();
            }
            st.set("slangWindow", Val::Arr(win));
        }
        host.slang_extract_at.insert(key.clone(), now);
        host.slang_dirty = true;
        reports.push(SlangReport {
            key,
            due: true,
            applied: true,
            added,
            updated,
        });
    }
    reports
}

fn write_candidates(
    host: &mut Host,
    key: &str,
    window: &[Val],
    text: &str,
    now: f64,
) -> (u32, u32) {
    let items = slang::parse_extraction_json(text);
    let mut added = 0;
    let mut updated = 0;
    let mut seen = std::collections::HashSet::new();
    for (offset, item) in items.into_iter().enumerate() {
        if !seen.insert(item.content.clone()) {
            continue;
        }
        let index = item
            .source_id
            .parse::<usize>()
            .ok()
            .and_then(|id| id.checked_sub(1));
        let evidence = index
            .and_then(|index| window.get(index))
            .map(|source| {
                Val::Arr(vec![
                    Val::obj()
                        .with("key", key)
                        .with("sender", source.get("sender").to_string_or_empty())
                        .with("text", source.get("text").to_string_or_empty())
                        .with("time", source.get("time").to_number()),
                ])
            })
            .unwrap_or_else(|| Val::Arr(vec![]));
        let created = slang::upsert_slang_entry(
            &mut host.slang_entries,
            &item.content,
            evidence,
            now + offset as f64,
        );
        if created {
            added += 1;
        } else {
            updated += 1;
        }
    }
    let (capped, _) =
        slang::cap_slang_entries(&host.slang_entries, crate::constants::SLANG_MAX_ENTRIES);
    host.slang_entries = capped;
    if host.cfg.slang_auto_apply {
        let research: Vec<ResearchSlang> = slang::parse_research_json(text);
        slang::apply_research(&mut host.slang_entries, &research, true, now);
    }
    (added, updated)
}

/// Merge the memory inbox when the 10-minute mark has passed. Daily decay is
/// inside `maintain_memory_card` (04:00, Shanghai). Returns whether it ran.
pub fn maintain_memory_if_due(host: &mut Host, store: &mut dyn MemoryCardStore, now: f64) -> bool {
    if !memory_maintenance_due(host, now) {
        return false;
    }
    let prompt = run_memory_maintenance(store, now);
    publish_memory_maintenance(host, prompt, now);
    true
}

pub(crate) fn memory_maintenance_due(host: &Host, now: f64) -> bool {
    background(host)
        && host.cfg.memory_maintain
        && (host.last_memory_maintain_at <= 0.0
            || now - host.last_memory_maintain_at >= MEMORY_MAINTAIN_INTERVAL_MS)
}

pub(crate) fn run_memory_maintenance(store: &mut dyn MemoryCardStore, now: f64) -> MemoryPrompts {
    let paths = flat_memory_paths();
    let result = maintain_memory_card(
        store,
        &paths,
        &Val::Undefined,
        &Val::Arr(vec![]),
        None,
        now,
        false,
        Some(&paths),
        &Val::Undefined,
    );
    MemoryPrompts::from_card(
        result.get("promptQq").to_string_or_empty(),
        result.get("card"),
        now,
    )
}

pub(crate) fn publish_memory_maintenance(host: &mut Host, prompt: MemoryPrompts, now: f64) {
    host.memory_prompt = prompt.global;
    host.memory_prompts = prompt.by_scope;
    host.last_memory_maintain_at = now;
}

/// Sessions that still need a history page. The watermark is taken before the
/// caller awaits OneBot. Empty when the 10s throttle has not elapsed.
pub fn plan_history(host: &mut Host, now: f64) -> Vec<HistoryJob> {
    if !background(host) || !host.cfg.history_enabled {
        return Vec::new();
    }
    if host.cfg.self_user_id.trim().is_empty() {
        return Vec::new();
    }
    if host.last_history_catchup_at > 0.0
        && now - host.last_history_catchup_at < crate::constants::HISTORY_CATCHUP_THROTTLE_MS
    {
        return Vec::new();
    }
    host.last_history_catchup_at = now;
    let config = history::normalize_history_config(
        &Val::obj().with("includePrivate", host.cfg.history_include_private),
    );
    let mut jobs = Vec::new();
    let keys: Vec<String> = host.conversations.keys().cloned().collect();
    for key in keys {
        let Some(st) = host.conversations.get(&key) else {
            continue;
        };
        if !st.get("bootstrapSent").is_true() {
            continue;
        }
        let Some((kind, id)) = key.split_once(':') else {
            continue;
        };
        let kind = kind.to_string();
        let id = id.to_string();
        if kind == "private" && !config.include_private {
            continue;
        }
        if !host.key_allowed(&key) {
            continue;
        }
        let Ok(id) = id.parse::<i64>() else {
            continue;
        };
        let watermark = history::history_watermark(st, now, config.max_age_ms());
        jobs.push(HistoryJob {
            key,
            kind,
            id,
            watermark,
            limit: config.limit as u32,
        });
    }
    jobs
}

pub fn apply_history(
    host: &mut Host,
    key: &str,
    raw: &Val,
    watermark: f64,
    now: f64,
    bot_sent: &HashSet<String>,
) -> HistoryApply {
    let config = HistoryConfig::default();
    let mut candidates = Vec::new();
    for item in history::onebot_messages(raw) {
        if let Some(candidate) =
            history::candidate_from_onebot(&item, &host.cfg.self_user_id, &host.cfg.owner_qq)
        {
            candidates.push(candidate);
        }
    }
    for candidate in &mut candidates {
        if candidate.get("isSelf").is_true() {
            let message_id = candidate.get("messageId").to_string_or_empty();
            if bot_sent.contains(&message_id) {
                candidate.set("origin", Val::str("bot"));
            } else {
                candidate.set("origin", Val::str("self_unverified"));
                candidate.set("identityUncertain", Val::Bool(true));
            }
        }
        let fish = !candidate.get("isSelf").is_true()
            && !candidate.get("isOwner").is_true()
            && fish_guard::is_fish_name(
                &candidate.get("sender").to_string_or_empty(),
                &host.cfg.fish,
            );
        candidate.set("fish", Val::Bool(fish));
    }
    let existing = existing_ids(host, key);
    let picked = history::select_missed_history(
        &candidates,
        watermark,
        now,
        config.max_age_ms(),
        config.limit,
        &existing,
        &host.cfg.deny_users,
    );
    let addressed = history_calls_for_her(host, key, &picked);
    let Some(st) = host.conversations.get_mut(key) else {
        return HistoryApply {
            summary: HistorySummary {
                incoming: 0.0,
                self_count: 0.0,
                total: 0.0,
            },
            batch_wait_ms: None,
        };
    };
    let summary = history::append_picked(
        st,
        &picked,
        &candidates,
        now,
        "background",
        candidates.len() as f64,
        &host.cfg.owner_qq,
    );
    let wake = summary.incoming > 0.0 && config.wake && addressed;
    let batch_wait_ms = if wake {
        host.arm_wake(key, "history", now)
    } else {
        None
    };
    HistoryApply {
        summary,
        batch_wait_ms,
    }
}

fn history_calls_for_her(host: &Host, key: &str, picked: &[Val]) -> bool {
    let incoming = |message: &Val| !message.get("isSelf").is_true();
    if key.starts_with("private:") {
        return picked.iter().any(incoming);
    }
    let nickname = host.pack.name.to_lowercase();
    let self_id = host.cfg.self_user_id.as_str();
    picked.iter().any(|message| {
        incoming(message)
            && (message.get("atSelf").is_true()
                || host.matcher.is_direct_address(
                    message.get("text"),
                    &Val::str(self_id),
                    "group",
                    &nickname,
                ))
    })
}

fn existing_ids(host: &Host, key: &str) -> Vec<String> {
    let Some(st) = host.conversations.get(key) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    // 网关可能在撤回前取到一份历史快照，不能把已撤回的错字补回上下文。
    if let Some(id) = st.get("lastTypoId").as_str().filter(|id| !id.is_empty()) {
        ids.push(id.to_owned());
    }
    for field in ["recentMessages", "unread"] {
        if let Some(items) = st.get(field).as_array() {
            for message in items {
                let id = message.get("messageId").to_string_or_empty();
                let id = id.trim().to_string();
                if !id.is_empty() {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

/// Morning greeting. Stays off unless `greetings_enabled` is set.
pub fn plan_greeting(host: &mut Host, now: f64) -> Option<GreetingDelivery> {
    if !background(host) || !host.cfg.greetings_enabled {
        return None;
    }
    let key = greeting_key(host)?;
    let uin = key.strip_prefix("private:").unwrap_or("").to_string();
    if !host.key_allowed(&key) {
        return None;
    }
    // 连着几条主动私聊没人接就先收声，别拿早安去追沉默。
    if let Some(st) = host.conversations.get_mut(&key) {
        outreach::ensure_bootstrapped(st, now);
        if outreach::gate(st).blocked {
            return None;
        }
    }
    if host.schedules.prune(now) {
        host.schedules_dirty = true;
    }
    // 工具改过的时刻优先于 `HostCfg::greeting_hhmm`（代码默认 08:00，没有配置键）。
    let daily = host
        .schedules
        .daily_hhmm(crate::schedule::GREETING_TASK, &host.cfg.greeting_hhmm);
    let (hh, mm, text) = greeting::parse_greeting_time(&daily);
    let sent = greeting::sent_today(&host.greeting_sent_date, now);
    let one_off = host.schedules.one_off(crate::schedule::GREETING_TASK);
    let today = crate::schedule::local_date_key(now);
    let plan = greeting::plan_morning_greeting_at(
        now,
        &greeting::GreetingRenewal {
            hh,
            mm,
            sent_today: sent,
            retry_delay_ms: host.greeting_retry_delay_ms,
            one_off,
            skip_today: host.schedules.skip_date(crate::schedule::GREETING_TASK) == today,
            paused_until: host.schedules.paused_until(crate::schedule::GREETING_TASK),
        },
    );
    let due = match plan.mode {
        GreetingMode::Catchup | GreetingMode::Retry => true,
        GreetingMode::Scheduled => plan.fire_at <= now + 1_000.0,
        GreetingMode::Tomorrow => false,
    };
    if !due {
        return None;
    }
    // 早安的回合结束会 flush 这个会话。没有先载入就新建空白状态，会把
    // Postgres 里的历史覆盖掉（2026-11-06 线上真实发生）。适配器负责先载入。
    if !host.conversations.contains_key(&key) {
        return None;
    }
    let token = host
        .conversations
        .get(&key)
        .map(|st| st.get("agentToken").to_string_or_empty())
        .unwrap_or_default();
    let theme = greeting::pick_theme(host.rng_mut());
    let prompt = greeting::build_morning_greeting_prompt(
        &host.cfg.greeting_name,
        &uin,
        &text,
        theme,
        plan.mode == GreetingMode::Catchup,
        &token,
    );
    Some(GreetingDelivery {
        key,
        prompt,
        catch_up: plan.mode == GreetingMode::Catchup,
    })
}

pub fn note_greeting_sent(host: &mut Host, now: f64) {
    host.greeting_sent_date = purpose_engine::local_date_key(now);
    host.greeting_retry_delay_ms = 0.0;
    host.greeting_dirty = true;
    // 这次跑的就是那一天的一次性时刻：用过就清，别让它明天又生效。
    if host
        .schedules
        .clear_consumed_one_off(crate::schedule::GREETING_TASK, now)
    {
        host.schedules_dirty = true;
    }
}

pub fn note_greeting_retry(host: &mut Host) {
    host.greeting_retry_delay_ms = greeting::GREETING_RETRY_MS;
    host.greeting_dirty = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{inbound::HostCfg, persona::RolePack, rng::SeqRng};
    use chrono::TimeZone;
    use serde_json::json;

    #[test]
    fn purpose_only_uses_the_current_private_conversation() {
        let now = DEFAULT_TZ
            .with_ymd_and_hms(2026, 10, 24, 14, 0, 0)
            .unwrap()
            .timestamp_millis() as f64;
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.owner_qq = "10001".into();
        cfg.rollout = RolloutStage::Full;
        cfg.background = true;
        let mut host = Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.0; 32])));
        let key = "private:10001";
        host.memory_prompt = "外部全局卡".into();
        for (k, text) in [
            (key, "面试情况怎么样了"),
            ("group:1", "外部群聊"),
            ("private:100011", "外部私信"),
        ] {
            host.conversations.insert(
                k.into(),
                Val::from_json(&json!({
                    "lastIncomingAt": now-HOUR,
                    "recentMessages": [{"isOwner": true,"text": text,"time": now-HOUR}],
                    "activeTopics": [{"text": text,"lastMentionAt": now-HOUR}]
                })),
            );
        }
        let records = Val::from_json(&json!([
            {"id":"m","conversationKey":key,"text":"一起学烘焙","pinned":true,"lastSeenAt":now},
            {"conversationKey":"group:1","text":"外部群记忆","pinned":true,"lastSeenAt":now},
            {"text":"外部无来源卡","pinned":true,"lastSeenAt":now},
            {"conversationKey":key,"text":"外部敏感卡","pinned":true,"lastSeenAt":now,"sensitive":true}
        ]));
        let goals = json!([{
            "id":"old", "owner":"self", "domain":"care", "intent":"外部旧目标", "object":"外部旧目标",
            "confidence":0.99, "value":1, "urgency":1, "lastSeenAt":now,
            "evidence":[{"id":"qq:private:10001:1:owner"},{"id":"qq:group:1:1:owner"}]
        }]);
        let pending = json!([
            {"text":"外部未标记待续"},
            {"text":"外部别人的待续","conversationKey":"private:100011"}
        ]);
        let history = json!([{"at":now-HOUR,"outcome":"sent","purpose":"外部旧记录"}]);
        host.purpose_state = purpose_engine::create_purpose_state(now)
            .with("nextFireAt", now - 1.0)
            .with("countToday", 1.0)
            .with("goals", Val::from_json(&goals))
            .with("pending", Val::from_json(&pending))
            .with("history", Val::from_json(&history));
        let PurposeScan::Deliver { prompt, .. } =
            scan_purpose(&mut host, &records, now, Some(true))
        else {
            panic!("expected purpose")
        };
        assert!(!prompt.contains("外部"), "{prompt}");
        assert!(prompt.contains("面试情况怎么样了") && prompt.contains("一起学烘焙"));
        assert_eq!(host.purpose_state.get("countToday").to_number(), 2.0);
        assert!(
            host.purpose_state
                .get("goals")
                .to_json_string()
                .contains("外部旧目标")
        );

        settle_purpose(
            &mut host,
            now + 1.0,
            PurposeEnd::Completed {
                text: "【目的】问面试结果\n【状态】待续\n【待续】面试完一起庆祝".into(),
            },
        );
        let state = purpose_engine::normalize_purpose_state(&host.purpose_state, now + 2.0);
        let (pending, other) = scoped_memos(&state, "pending", key);
        assert_eq!(other.len(), 2);
        assert!(pending.to_json_string().contains("面试完一起庆祝"));
        assert_eq!(
            scoped_memos(&state, "history", key)
                .0
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn legacy_purpose_evidence_requires_all_sources_to_be_local() {
        let records = HashSet::from(["m"]);
        let local = |ids| local_evidence(&Val::from_json(&ids), "private:12", &records);
        assert!(local(json!([
            "qq:private:12:1:owner",
            "topic:private:12:话题",
            "thought:private:12:想法",
            "mem:m",
            "persona"
        ])));
        assert!(local(json!([{"id":"qq:private:12:1:self"}])));
        for other in [
            "qq:private:123:1:owner",
            "qq:group:12:1:owner",
            "mem:other",
            "unknown",
        ] {
            assert!(!local(json!([{"id":"mem:m"},{"id":other}])));
        }
        assert!(!local(json!([])));
    }
}
