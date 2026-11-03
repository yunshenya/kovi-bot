mod affect_store;
pub(crate) mod asset_files;
pub(crate) mod asset_store;
pub(crate) mod autonomous;
mod behavioral_store;
pub(crate) mod bot_state;
pub(crate) mod bridge;
mod calibration_store;
mod core_model;
/// `[[LATER]]` 补刀标记：供 `model::later_followup` 与 leak_scan 引用同一份拼写。
pub(crate) use core_model::CORE_LATER_MARKER;
/// 已登记的内部协议标记清单：供 `model::later_followup` 的不泄漏判据对齐同一份词表。
#[cfg(test)]
pub(crate) use leak_scan::INTERNAL_MARKERS;
pub(crate) mod corpus_export;
pub(crate) mod database;
mod decision_shadow_ask;
mod decision_shadow_log;
pub(crate) mod delivery;
mod delivery_ledger;
pub(crate) mod dialogue_store;
pub(crate) mod embedding;
pub(crate) mod eval_metrics;
pub(crate) mod events;
mod executive_store;
pub(crate) mod gag_store;
mod goal_store;
mod group_cooling_store;
pub(crate) mod host_mediums;
pub(crate) mod host_perception; // 宿主自己声明的知觉种类（台账 §1.3）
pub(crate) mod hygiene_verifiers;
mod identity_store;
pub(crate) mod intrinsic_runtime;
mod leak_scan;
pub(crate) mod memory_lookup;
mod memory_recall_log;
mod memory_store;
mod memory_trace_store;
pub(crate) mod memory_writeback;
mod mind_runtime;
mod mind_store;
mod must_handle;
pub(crate) mod oauth;
mod open_loop_scheduler;
mod open_loop_store;
mod owner_lock;
mod paused_metrics;
pub(crate) mod peer_context;
mod persona_handoff;
pub(crate) mod planted_truth;
mod portrait_prefix;
pub(crate) mod proactive;
pub(crate) mod proactive_state_store;
mod prompt_gates;
pub(crate) mod qq;
mod reflection_unresolved;
mod relation_note_store;
mod relation_store;
pub(crate) mod release_gate;
mod replay_store;
mod retrieval_audit;
mod schema;
pub(crate) mod state_heartbeat;
pub(crate) mod task_entry_store;
pub(crate) mod task_runner;
pub(crate) mod turn_gate_runtime; // TurnGate completion host runtime (Phase 2)
pub(crate) mod turn_gate_shadow; // TurnGate response head shadow ledger (Phase 3)
mod verifier_store;

pub(crate) use verifier_store::GateAlert;
mod wire_audit;
pub(crate) mod world_model; // World Model v4 host-side runtime (shadow)
mod world_model_store; // World Model v4 persistence (infrastructure)
// 宿主端全链路证据：离线念头 → 唤醒请求 → 调度 → tick → 闸门 → 规划 → 动作 → 反馈。
#[cfg(test)]
mod wake_e2e;

use affect_store::PostgresAffectStore;
use anyhow::{Context, Result};
use behavioral_store::PostgresBehavioralStore;
use calibration_store::PostgresCalibrationStore;
use delivery_ledger::PostgresDeliveryLedger;
use executive_store::PostgresExecutiveStore;
use gag_store::PostgresGagStore;
use goal_store::PostgresGoalStore;
use group_cooling_store::PostgresGroupCoolingStore;
use identity_store::PostgresIdentityStore;
use kovi::tokio::sync::{Mutex as AsyncMutex, Notify, RwLock as AsyncRwLock, RwLockReadGuard};
use memory_store::PostgresMemoryStore;
use memory_trace_store::PostgresMemoryTraceStore;
use mind_runtime::{
    MindCandidateContext, MindCandidates, MindContextServices, MindDeliveryPermit,
    MindErasureGuard, MindRuntime,
};
pub(crate) use mind_runtime::{MindProactiveReference, MindProactiveSignals};
use mind_store::PostgresMindStore;
use open_loop_store::PostgresOpenLoopStore;
use relation_note_store::PostgresRelationNoteStore;
use relation_store::PostgresRelationStore;
use std::sync::{
    Arc, OnceLock, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tracing::{info, warn};
use yunxi_core::{
    AffectState, ConversationId, IdentityStore, InterestId, InterestStore, MemoryStore,
    MindDataErasure, MindScope, MindSource, OpenLoopStore, PersonId, RelationState,
};

const MIND_ERASURE_MAX_ATTEMPTS: usize = 3;
const EXECUTIVE_SAVE_TIMEOUT: Duration = Duration::from_secs(2);
const EXECUTIVE_ERASURE_TIMEOUT: Duration = Duration::from_secs(5);
const EXECUTIVE_ERASURE_MAX_ATTEMPTS: usize = 3;
const EXECUTIVE_ERASURE_RETRY_DELAY: Duration = Duration::from_millis(250);
const EXECUTIVE_SAVE_RETRY_DELAY: Duration = Duration::from_secs(1);

static IDENTITY_STORE: OnceLock<Arc<PostgresIdentityStore>> = OnceLock::new();
static OPEN_LOOP_STORE: OnceLock<Arc<PostgresOpenLoopStore>> = OnceLock::new();
static MEMORY_STORE: OnceLock<Arc<PostgresMemoryStore>> = OnceLock::new();
/// 近期事件痕迹那本账（见 `yunxi_core::memory_trace`）。
///
/// 与 `MEMORY_STORE` 分开注册：两张表、两套生命周期（天级 vs 年级），
/// 一个装不上不该把另一个也拖下水。
static MEMORY_TRACE_STORE: OnceLock<Arc<PostgresMemoryTraceStore>> = OnceLock::new();
static AFFECT_STORE: OnceLock<Arc<PostgresAffectStore>> = OnceLock::new();
static CALIBRATION_STORE: OnceLock<Arc<PostgresCalibrationStore>> = OnceLock::new();
static RELATION_STORE: OnceLock<Arc<PostgresRelationStore>> = OnceLock::new();
/// **她自己的人格状态**（mood / 精力 / 社交信心 / 好奇心）与主动消息的持久化限频账本。
///
/// 这两样以前都在 legacy 的 `MemoryManager` 里（`kovi_bot_personality` /
/// `kovi_bot_proactive_state`）。2026-09-16 用户口径：它们是"她此刻的状态"，
/// 该由 Core 独占，`proactive_chat` / `mood_system` 改读这里。
static BOT_STATE_STORE: OnceLock<Arc<bot_state::PostgresBotStateStore>> = OnceLock::new();
static PROACTIVE_STATE_STORE: OnceLock<Arc<proactive_state_store::PostgresProactiveStateStore>> =
    OnceLock::new();
/// 相处结论（"她观察到这个人怎么对她"）的存储：可读记录，**不参与门控**。
static RELATION_NOTE_STORE: OnceLock<Arc<PostgresRelationNoteStore>> = OnceLock::new();
static GOAL_STORE: OnceLock<Arc<PostgresGoalStore>> = OnceLock::new();
static GAG_STORE: OnceLock<Arc<PostgresGagStore>> = OnceLock::new();
/// 群级降温压力（"这个群还欢迎她主动开口吗"）：只降未点名插话的频率，
/// 默认只影子观察（`silence.group_cooling_enabled = false`）。
static GROUP_COOLING_STORE: OnceLock<Arc<PostgresGroupCoolingStore>> = OnceLock::new();
static BEHAVIORAL_STORE: OnceLock<Arc<PostgresBehavioralStore>> = OnceLock::new();
/// World Model v4 persistence store. It is initialized with the rest of the
/// mandatory cognitive stores when PostgreSQL is available.
static WORLD_MODEL_STORE: OnceLock<Arc<world_model_store::PostgresWorldModelStore>> =
    OnceLock::new();
static DELIVERY_LEDGER: OnceLock<Arc<PostgresDeliveryLedger>> = OnceLock::new();
static MIND_STORE: OnceLock<Arc<PostgresMindStore>> = OnceLock::new();
static MIND_RUNTIME: OnceLock<Arc<MindRuntime>> = OnceLock::new();
static EXECUTIVE_STORE: OnceLock<Arc<PostgresExecutiveStore>> = OnceLock::new();
static EXECUTIVE_BOOTSTRAP: OnceLock<Option<yunxi_core::ExecutiveSnapshot>> = OnceLock::new();
static EXECUTIVE_SAVE_LOCK: OnceLock<Arc<AsyncMutex<()>>> = OnceLock::new();
static EXECUTIVE_SAVE_STATE: OnceLock<Arc<AsyncMutex<ExecutiveSaveState>>> = OnceLock::new();
static EXECUTIVE_SAVE_WORKER: OnceLock<Arc<ExecutiveSaveWorker>> = OnceLock::new();
static EXECUTIVE_SAVE_WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static CORE_BRIDGE: OnceLock<Arc<bridge::CoreBridge>> = OnceLock::new();
static EXECUTIVE_CONTROLLER: OnceLock<yunxi_core::ExecutiveController> = OnceLock::new();
static DELIVERY_ROUTE_LOCK: AsyncRwLock<()> = AsyncRwLock::const_new(());
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerQqRoute {
    Unconfigured,
    Unavailable,
    Resolved(i64),
}

static OWNER_QQ_ROUTE: OnceLock<RwLock<OwnerQqRoute>> = OnceLock::new();

struct ExecutiveSaveWorker {
    notify: Notify,
}

#[derive(Debug, Default)]
struct ExecutiveSaveState {
    dirty: bool,
    requested_version: u64,
    erasure_epoch: u64,
    erasure_blocked: bool,
    erasure_start_version: u64,
}

#[must_use]
pub(crate) struct CanonicalOwnerRouteGuard {
    _route_guard: RwLockReadGuard<'static, ()>,
}

pub(crate) enum CanonicalOwnerAuthorization {
    Unconfigured,
    Denied,
    Authorized(CanonicalOwnerRouteGuard),
}

pub(crate) async fn pin_delivery_routes() -> RwLockReadGuard<'static, ()> {
    DELIVERY_ROUTE_LOCK.read().await
}

/// 候选表自检的判据：**一条"学来的"看法都没有**才算空。
///
/// 抽成纯函数是为了能测。判据本身很容易被写错，而写错的后果是**静默失效**：
/// 种子看法让 `beliefs == 0` 永远不成立，于是那个探测器（2026-09-06「提示词被摘掉、
/// 两张表长期 0 行却一声不吭」留下的）从此再也不会响，而没人会注意到。
///
/// `beliefs` 是库里全部看法条数，`seeded` 是其中人设种子那几条（按命题键逐条数出来的）。
/// 种子是固定清单、且不可能与学来的看法共用一行，所以
/// `beliefs <= seeded` 恰好等价于"学来的条数为 0"。
fn mind_candidates_look_empty(beliefs: u64, seeded: usize, preferences: u64) -> bool {
    beliefs <= seeded as u64 && preferences == 0
}

pub(crate) async fn initialize_database() -> Result<()> {
    if IDENTITY_STORE.get().is_some()
        && OPEN_LOOP_STORE.get().is_some()
        && MEMORY_STORE.get().is_some()
        && AFFECT_STORE.get().is_some()
        && RELATION_STORE.get().is_some()
        && RELATION_NOTE_STORE.get().is_some()
        && GROUP_COOLING_STORE.get().is_some()
        && BEHAVIORAL_STORE.get().is_some()
        && GOAL_STORE.get().is_some()
        && DELIVERY_LEDGER.get().is_some()
        && MIND_STORE.get().is_some()
        && MIND_RUNTIME.get().is_some()
        && EXECUTIVE_STORE.get().is_some()
        && EXECUTIVE_BOOTSTRAP.get().is_some()
    {
        return Ok(());
    }

    let pool = database::pool().context("PostgreSQL 连接池尚未初始化")?;
    if IDENTITY_STORE.get().is_none() {
        let store = Arc::new(PostgresIdentityStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = IDENTITY_STORE.set(store);
    }
    if DELIVERY_LEDGER.get().is_none() {
        let ledger = Arc::new(PostgresDeliveryLedger::new(pool.clone()));
        ledger.initialize_schema().await?;
        let _ = DELIVERY_LEDGER.set(ledger);
    }
    initialize_owner_route().await;
    if OPEN_LOOP_STORE.get().is_none() {
        let store = Arc::new(PostgresOpenLoopStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = OPEN_LOOP_STORE.set(store);
    }
    if GAG_STORE.get().is_none() {
        let store = Arc::new(PostgresGagStore::new(
            pool.clone(),
            crate::config::get().gag_ledger().clone(),
        ));
        store.initialize_schema().await?;
        let _ = GAG_STORE.set(store);
    }
    if MEMORY_STORE.get().is_none() {
        let identities = IDENTITY_STORE
            .get()
            .cloned()
            .context("Yunxi identity store 尚未初始化")?;
        let store = Arc::new(PostgresMemoryStore::new(identities, pool.clone()));
        store.initialize_schema().await?;
        let _ = MEMORY_STORE.set(store);
    }
    // 回合回放账本（P0）：只建表，没有 store 单例——它只追加与按时间清理。
    if let Err(error) = replay_store::initialize_schema(&pool).await {
        // 建表失败不该拦住启动：回放是旁路采集，聊天本身不依赖它。
        warn!("回合回放账本初始化失败，本轮的决策数据不会落库: {error}");
    }
    // 上线请求审计（P0 第三件）：同样只建表。
    if let Err(error) = wire_audit::initialize_schema(&pool).await {
        warn!("上线请求审计表初始化失败，请求指纹不会留档: {error}");
    }
    // 对话语料（第 2 步）：目前**只有建表与擦除**，写入函数在擦除用例通过之后才进来
    // （顺序理由见 `dialogue_store` 的模块文档）。建表失败要挡住启动：
    // 它没有既有的降级路径，静默缺表只会让将来的写入以一个更难查的方式失败。
    dialogue_store::initialize_schema(&pool).await?;
    // 带版本资产（第 6 步第一块 / §7.4）：**只建表**。两处关键：
    // 「同一名字只有一个生效版本」由**部分唯一索引**保证（不是应用层判断），审计表只追加。
    if let Err(error) = asset_store::initialize_schema(&pool).await {
        warn!("资产版本表初始化失败，资产切换与回滚没有落点: {error}");
    }
    // 任务条目（第 5 步的第一块）：**只建表**。登记路径（人批准 + 挂验证器）还没进来，
    // 所以这一块现在只提供"读"：有几条在跑、都长什么样（见 idle tick 的那行读数）。
    if let Err(error) = task_entry_store::initialize_schema(&pool).await {
        warn!("任务条目表初始化失败，第 5 步的条目读数为空: {error}");
    }
    // 验证器判定账本（P0 第四件）：同样只建表，且**没有保留期**——
    // 它记的是"门禁本身还成不成立"，删掉就看不出无声失效。
    if let Err(error) = verifier_store::initialize_schema(&pool).await {
        warn!("验证器判定账本初始化失败，门禁判定不会留档: {error}");
    }
    if MEMORY_TRACE_STORE.get().is_none() {
        let store = Arc::new(PostgresMemoryTraceStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = MEMORY_TRACE_STORE.set(store);
    }
    // World Model v4 persistence: additive tables initialized with the rest
    // of the mandatory cognitive stores.
    if WORLD_MODEL_STORE.get().is_none() {
        let store = Arc::new(world_model_store::PostgresWorldModelStore::new(
            pool.clone(),
        ));
        store.initialize_schema().await?;
        let _ = WORLD_MODEL_STORE.set(store);
        world_model::restore_from_store().await;
    }
    if AFFECT_STORE.get().is_none() {
        let store = Arc::new(PostgresAffectStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = AFFECT_STORE.set(store);
    }
    if CALIBRATION_STORE.get().is_none() {
        let store = Arc::new(PostgresCalibrationStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = CALIBRATION_STORE.set(store);
    }
    if RELATION_STORE.get().is_none() {
        let store = Arc::new(PostgresRelationStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = RELATION_STORE.set(store);
    }
    if BOT_STATE_STORE.get().is_none() {
        let store = Arc::new(bot_state::PostgresBotStateStore::new(pool.clone()));
        store.initialize_schema().await?;
        // 空表时落一行默认值：人格状态缺失会让每一条主动判据都拿到默认值而不是
        // "读不到"，但让它显式存在更好排查（`#状态` 与后台都能看到这一行）。
        //
        // 一次性迁移已经做完，离线迁移器也已删除。空表只落默认值，不再读旧表。
        match store.load().await {
            Ok(None) => {
                if let Err(error) = store
                    .seed_if_absent(&bot_state::BotPersonality::default())
                    .await
                {
                    kovi::log::warn!("Yunxi bot state 初值写入失败（回落到默认值）: {error}");
                }
            }
            Ok(Some(_)) => {}
            Err(error) => {
                kovi::log::warn!("Yunxi bot state 读取失败（不覆盖已有状态）: {error}");
            }
        }
        let _ = BOT_STATE_STORE.set(store);
    }
    if PROACTIVE_STATE_STORE.get().is_none() {
        let store = Arc::new(proactive_state_store::PostgresProactiveStateStore::new(
            pool.clone(),
        ));
        store.initialize_schema().await?;
        let _ = PROACTIVE_STATE_STORE.set(store);
    }
    if RELATION_NOTE_STORE.get().is_none() {
        let store = Arc::new(PostgresRelationNoteStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = RELATION_NOTE_STORE.set(store);
    }
    // 群级降温：证据照常记账（影子阶段也一样），只有"要不要跳过未点名抽样"
    // 由 `silence.group_cooling_enabled` 决定。
    if GROUP_COOLING_STORE.get().is_none() {
        let store = Arc::new(PostgresGroupCoolingStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = GROUP_COOLING_STORE.set(store);
    }
    if BEHAVIORAL_STORE.get().is_none() {
        let store = Arc::new(PostgresBehavioralStore::new(pool.clone()));
        store.initialize_schema().await?;
        match store.load_active().await {
            Ok(records) => crate::quiet_commitment::restore_records(records),
            Err(error) => warn!("Yunxi behavioral items failed to reload: {error}"),
        }
        let _ = BEHAVIORAL_STORE.set(store);
    }
    if GOAL_STORE.get().is_none() {
        let store = Arc::new(PostgresGoalStore::new(pool.clone()));
        store.initialize_schema().await?;
        let _ = GOAL_STORE.set(store);
    }
    if MIND_STORE.get().is_none() {
        let store = Arc::new(PostgresMindStore::new(pool.clone()));
        store.initialize_schema().await?;
        store.ensure_self_model().await?;
        // 人设种下的基础看法：缺了才补。返回的是**库里已有的种子条数**，下面
        // 那条自检要用它把种子扣掉。
        let seed_beliefs = store.ensure_seed_beliefs().await?;
        // 候选表（beliefs / preferences）只由模型的 `[[INTERACTION_CUES]]` → mind_candidates
        // 写入。2026-09-06「清理文本协议」把那段提示词一起摘掉之后，这两张表长期 0 行却
        // 一声不吭，直到有人手动跑 `#立场` 才发现（见
        // `docs/yunxi-mind-v2-final-implementation-ready.md` §17.1）。所以启动时看一眼：
        // 空就明说，并指向该查的两处。
        //
        // **判据必须扣掉种子。** 上面刚补过人设种子，`status.beliefs` 从此不为 0，直接
        // 拿它判"候选表为空"就等于把这个探测器永久关掉——而它存在的原因正是"生产者
        // 掉线时没人发现"。种子是固定的那几条、按命题键逐条数出来的，所以
        // `beliefs <= seed_beliefs` 恰好等价于"一条学来的看法都没有"。
        match store.status().await {
            Ok(status)
                if mind_candidates_look_empty(status.beliefs, seed_beliefs, status.preferences) =>
            {
                kovi::log::warn!(
                    "Yunxi Mind 候选表为空（beliefs={} 全部是 {} 条人设种子、preferences=0 interests={} open_questions={} active_agenda={}）：先查 Core 回复协议里 CORE_MIND_CANDIDATES_INSTRUCTION 是否还在下发（`#立场` 与日志里的「候选被安全过滤丢弃」是另外两处）",
                    status.beliefs,
                    seed_beliefs,
                    status.interests,
                    status.open_questions,
                    status.active_agenda,
                );
            }
            Ok(_) => {}
            Err(error) => kovi::log::warn!("Yunxi Mind 状态自检失败（不影响启动）: {error}"),
        }
        // **证据来源账进日志。** 没有它，"模型有没有在用 basis"只能靠有人想起来跑
        // `#立场`——而"没人看"正是这条链路上所有死条目能活下来的原因。
        //
        // 放在启动自检而不是每次反思之后：这段账看的是**累积状态**，即时性不重要；
        // 而每次反思都查一遍全部立场，等于往认知路径上加一份常态 I/O（这个仓库刚
        // 因为三路只写不读的输入白读三次库被清理过一次）。启动期一次，成本固定。
        //
        // 全限定调用：`BeliefStore` 与 `InterestStore` 等方法同名，引 trait 会让这个
        // 文件里所有 store 调用变成二义。
        let capacity = crate::config::get().mind().max_learned_beliefs_per_scope();
        match yunxi_core::BeliefStore::relevant(
            store.as_ref(),
            &[MindScope::Global],
            "",
            chrono::Utc::now(),
            capacity,
        )
        .await
        {
            Ok(beliefs) if !beliefs.is_empty() => kovi::log::info!(
                "Yunxi Mind 证据来源账：{}",
                evidence_provenance_log_line(yunxi_core::summarize_belief_evidence(&beliefs))
            ),
            Ok(_) => {}
            Err(error) => {
                kovi::log::warn!("Yunxi Mind 证据来源账读取失败（不影响启动）: {error}")
            }
        }
        let _ = MIND_STORE.set(store);
    }
    if MIND_RUNTIME.get().is_none() {
        let store = MIND_STORE
            .get()
            .cloned()
            .context("Yunxi Mind store 尚未初始化")?;
        let memory: Arc<dyn yunxi_core::MemoryStore> = MEMORY_STORE
            .get()
            .cloned()
            .context("Yunxi memory store 尚未初始化")?;
        let open_loops: Arc<dyn yunxi_core::OpenLoopStore> = OPEN_LOOP_STORE
            .get()
            .cloned()
            .context("Yunxi open-loop store 尚未初始化")?;
        let goals: Arc<dyn yunxi_core::GoalStore> = GOAL_STORE
            .get()
            .cloned()
            .context("Yunxi goal store 尚未初始化")?;
        let runtime = Arc::new(
            MindRuntime::new(store.services(), crate::config::get().mind().clone())?
                .with_context_services(MindContextServices::new(memory, open_loops, goals)),
        );
        let _ = MIND_RUNTIME.set(runtime);
    }
    if EXECUTIVE_STORE.get().is_none() {
        let store = Arc::new(PostgresExecutiveStore::new(pool));
        store.initialize_schema().await?;
        let bootstrap = match store.load_bootstrap().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // A malformed or temporarily unreadable Executive row must
                // never prevent deterministic Core, Reminder, or erasure
                // startup. The next bounded turn can write a fresh snapshot.
                kovi::log::warn!("Yunxi Executive bootstrap was discarded: {error}");
                None
            }
        };
        let _ = EXECUTIVE_STORE.set(store);
        let _ = EXECUTIVE_BOOTSTRAP.set(bootstrap);
    }
    Ok(())
}

async fn initialize_owner_route() {
    let _ = refresh_owner_route().await;
}

async fn resolve_owner_route_authoritatively() -> OwnerQqRoute {
    let Some(owner_uuid) = crate::config::get().identity().owner_person_id() else {
        return OwnerQqRoute::Unconfigured;
    };
    let Some(store) = IDENTITY_STORE.get() else {
        return OwnerQqRoute::Unavailable;
    };
    match store
        .qq_external_identities_for_person(yunxi_core::PersonId::from_uuid(owner_uuid))
        .await
    {
        Ok(ids) if ids.len() == 1 => ids[0]
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .map_or(OwnerQqRoute::Unavailable, OwnerQqRoute::Resolved),
        Ok(ids) => {
            kovi::log::warn!(
                "canonical Yunxi owner must have exactly one QQ identity, found {}",
                ids.len()
            );
            OwnerQqRoute::Unavailable
        }
        Err(error) => {
            kovi::log::warn!("canonical Yunxi owner QQ route lookup failed: {error}");
            OwnerQqRoute::Unavailable
        }
    }
}

fn cache_owner_route(route: OwnerQqRoute) {
    let cache = OWNER_QQ_ROUTE.get_or_init(|| RwLock::new(OwnerQqRoute::Unavailable));
    if let Ok(mut cached) = cache.write() {
        *cached = route;
    }
}

fn cached_owner_route() -> Option<OwnerQqRoute> {
    OWNER_QQ_ROUTE.get().map(|cache| {
        cache
            .read()
            .map_or(OwnerQqRoute::Unavailable, |route| *route)
    })
}

/// Whether a QQ user is the configured canonical owner. `Some(false)` means
/// the canonical owner is configured and this user is not it; `None` means the
/// canonical owner is not configured and callers may apply legacy fallback.
pub(crate) fn canonical_owner_matches(user_id: i64) -> Option<bool> {
    match cached_owner_route() {
        Some(OwnerQqRoute::Resolved(owner)) => Some(owner == user_id),
        Some(OwnerQqRoute::Unavailable) => Some(false),
        Some(OwnerQqRoute::Unconfigured) => None,
        None => crate::config::get()
            .identity()
            .owner_person_id()
            .map(|_| false),
    }
}

pub(crate) fn canonical_owner_qq_id() -> Option<Option<i64>> {
    match cached_owner_route() {
        Some(OwnerQqRoute::Resolved(owner)) => Some(Some(owner)),
        Some(OwnerQqRoute::Unavailable) => Some(None),
        Some(OwnerQqRoute::Unconfigured) => None,
        None if crate::config::get().identity().owner_person_id().is_some() => Some(None),
        None => None,
    }
}

/// Re-read the canonical owner mapping from authoritative identity storage.
/// Security-sensitive pre-commit and administrator checks use this instead of
/// trusting the process cache, which may have been populated before an unlink.
pub(crate) async fn canonical_owner_matches_authoritative(user_id: i64) -> Option<bool> {
    match refresh_owner_route().await {
        OwnerQqRoute::Resolved(owner) => Some(owner == user_id),
        OwnerQqRoute::Unavailable => Some(false),
        OwnerQqRoute::Unconfigured => None,
    }
}

pub(crate) async fn canonical_owner_qq_id_authoritative() -> Option<Option<i64>> {
    match refresh_owner_route().await {
        OwnerQqRoute::Resolved(owner) => Some(Some(owner)),
        OwnerQqRoute::Unavailable => Some(None),
        OwnerQqRoute::Unconfigured => None,
    }
}

/// Revalidate the canonical owner and pin its identity route through a caller's
/// outgoing commit. The caller must drop the returned guard before transport.
pub(crate) async fn authorize_canonical_owner(user_id: i64) -> CanonicalOwnerAuthorization {
    let route_guard = DELIVERY_ROUTE_LOCK.read().await;
    match refresh_owner_route_while_locked().await {
        OwnerQqRoute::Resolved(owner) if owner == user_id => {
            CanonicalOwnerAuthorization::Authorized(CanonicalOwnerRouteGuard {
                _route_guard: route_guard,
            })
        }
        OwnerQqRoute::Unconfigured => CanonicalOwnerAuthorization::Unconfigured,
        OwnerQqRoute::Resolved(_) | OwnerQqRoute::Unavailable => {
            CanonicalOwnerAuthorization::Denied
        }
    }
}

async fn refresh_owner_route() -> OwnerQqRoute {
    let _route_guard = DELIVERY_ROUTE_LOCK.read().await;
    refresh_owner_route_while_locked().await
}

async fn refresh_owner_route_while_locked() -> OwnerQqRoute {
    let route = resolve_owner_route_authoritatively().await;
    cache_owner_route(route);
    route
}

#[allow(dead_code)]
pub(crate) fn identity_store() -> Option<Arc<PostgresIdentityStore>> {
    IDENTITY_STORE.get().cloned()
}

#[allow(dead_code)]
pub(crate) fn open_loop_store() -> Option<Arc<PostgresOpenLoopStore>> {
    OPEN_LOOP_STORE.get().cloned()
}

pub(crate) fn gag_store() -> Option<Arc<PostgresGagStore>> {
    GAG_STORE.get().cloned()
}

pub(crate) fn world_model_store() -> Option<Arc<world_model_store::PostgresWorldModelStore>> {
    WORLD_MODEL_STORE.get().cloned()
}

#[allow(dead_code)]
/// 近期事件痕迹那本账；没初始化时返回 `None`。
pub(crate) fn memory_trace_store() -> Option<Arc<PostgresMemoryTraceStore>> {
    MEMORY_TRACE_STORE.get().cloned()
}

pub(crate) fn memory_store() -> Option<Arc<PostgresMemoryStore>> {
    MEMORY_STORE.get().cloned()
}

/// Record a bounded, durable "world fact" about the owner-world (a project, a
/// task, a build state, a recurring thing) as a retrievable memory, so the core
/// learns about your life the same way it learns from chat. When `watch` is
/// true it also creates a bounded, low-salience follow-up open loop so the
/// proactive system may later surface it ("your build recovered"). When
/// `interest_topic` is provided it additionally seeds/boosts a bounded Mind
/// interest about that subject, so she genuinely "cares" about it and it can
/// influence her interests/topic/proactive behaviour — not just sit as passive
/// memory. The summary is bounded and importance is clamped. Returns the new
/// memory id.
#[allow(dead_code)]
pub(crate) async fn observe_world_fact(
    scope: yunxi_core::MemoryScope,
    summary: &str,
    importance: u8,
    watch: bool,
    interest_topic: Option<&str>,
) -> anyhow::Result<yunxi_core::MemoryId> {
    let Some(store) = memory_store() else {
        anyhow::bail!("memory store is unavailable");
    };
    let draft = yunxi_core::world_fact_draft(scope, summary, importance, chrono::Utc::now())?;
    let memory = store.remember(&draft).await?;
    if watch && let Some(open_loops) = open_loop_store() {
        let owner = match scope {
            yunxi_core::MemoryScope::Person(person_id) => yunxi_core::Owner::Person(person_id),
            yunxi_core::MemoryScope::Conversation(conversation_id) => {
                yunxi_core::Owner::Conversation(conversation_id)
            }
            yunxi_core::MemoryScope::Global => yunxi_core::Owner::Global,
        };
        let now = chrono::Utc::now();
        let open_loop = yunxi_core::world_loop_draft(
            owner,
            summary,
            40,
            Some(now),
            &format!("world:{}", memory.id()),
        )?
        .with_expires_at(Some(now + chrono::Duration::days(1)));
        open_loops.create(&open_loop).await?;
    }
    if let Some(topic) = interest_topic {
        seed_world_interest(topic).await?;
    }
    // Shadow-mode World Model: record the same fact as a structured
    // observation so the v4 runtime can learn (v4 §85–86). No-op when the
    // feature is disabled; never blocks the caller.
    world_model::record_observation(
        match scope {
            yunxi_core::MemoryScope::Global => yunxi_core::WorldScope::Global,
            yunxi_core::MemoryScope::Person(person_id) => {
                yunxi_core::WorldScope::Person { person_id }
            }
            yunxi_core::MemoryScope::Conversation(conversation_id) => {
                yunxi_core::WorldScope::Conversation { conversation_id }
            }
        },
        yunxi_core::world_model::ObservationKind::SystemState,
        yunxi_core::world_model::ObservationSource::SystemState,
        summary,
        None,
    );
    Ok(memory.id())
}

/// Upper bound on distinct world interests the core will hold, so a long series
/// of world facts cannot grow the interest set without a cap.
const MAX_WORLD_INTERESTS: usize = 32;

/// Seed or boost a bounded Mind interest for a watched world subject. Existing
/// interest (by normalized topic key) is nudged up; otherwise a new bounded
/// interest is created only while under the capacity cap. Best-effort: a store
/// or validation failure never fails the outer world-fact recording.
async fn seed_world_interest(topic: &str) -> anyhow::Result<()> {
    let Some(store) = mind_store() else {
        return Ok(());
    };
    let now = chrono::Utc::now();
    let draft = yunxi_core::Interest::new(
        InterestId::new(),
        topic,
        0.25,
        0.05,
        0.6,
        MindSource::ToolResult,
        now,
    )?;
    let topic_key = draft.topic_key().to_owned();
    if let Some(existing) = store.find_by_key(&topic_key).await? {
        // 世界事实这条路的证据是工具结果本身：一次正面观察走 0.15 激活 / 0.05 好感，
        // novelty 朝 0.6 走四成——它是"这件事又出现了"的读数，不是新发现。
        let activated = existing.activate(0.15, 0.05, 0.6, 0.4, now)?;
        store.put(&activated, Some(existing.version())).await?;
    } else if store.relevant("", MAX_WORLD_INTERESTS).await?.len() < MAX_WORLD_INTERESTS {
        store.put(&draft, None).await?;
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn affect_store() -> Option<Arc<PostgresAffectStore>> {
    AFFECT_STORE.get().cloned()
}

pub(crate) fn bot_state_store() -> Option<Arc<bot_state::PostgresBotStateStore>> {
    BOT_STATE_STORE.get().cloned()
}

/// QQ 号 → Core 的 person id。解析不出归属时 `None`（调用方按"没有这个人"处理）。
///
/// 与 `peer_context` 的分工：那个是主动链路的**读**入口，这个是给"已经知道自己
/// 要写谁"的调用方一个最小解析口（例如记一条相处证据）。
pub(crate) async fn person_id_for_qq(user_id: i64) -> Option<PersonId> {
    let identities = IDENTITY_STORE.get()?;
    let external = qq::person(user_id).ok()?;
    identities.resolve_external_identity(&external).await.ok()
}

pub(crate) fn proactive_state_store()
-> Option<Arc<proactive_state_store::PostgresProactiveStateStore>> {
    PROACTIVE_STATE_STORE.get().cloned()
}

#[allow(dead_code)]
pub(crate) fn relation_store() -> Option<Arc<PostgresRelationStore>> {
    RELATION_STORE.get().cloned()
}

/// 相处结论的存储出口。
///
/// 与 `relation_store()` 同一套注册方式。没初始化时调用方按"暂时落不了库"处理就
/// 行——写入是 fail-soft 的，只记日志，绝不拖垮反思（见
/// `MindRuntime::persist_relation_notes`）。这些记录**不参与硬门控**。
pub(crate) fn relation_note_store() -> Option<Arc<PostgresRelationNoteStore>> {
    RELATION_NOTE_STORE.get().cloned()
}

/// 校准账本的落库出口（`CalibrationLedger` 的持久层）。
///
/// 没初始化时 Core 那边退化成"只在内存里"——那是接线之前的行为。
pub(crate) fn calibration_store() -> Option<Arc<PostgresCalibrationStore>> {
    CALIBRATION_STORE.get().cloned()
}

#[allow(dead_code)]
pub(crate) fn goal_store() -> Option<Arc<PostgresGoalStore>> {
    GOAL_STORE.get().cloned()
}

/// 群级降温压力的存储出口。
///
/// 与 `relation_store()` 同一套注册方式。没初始化时调用方按"还不知道这个群
/// 冷不冷"处理——抽样照常放行：这是降频通道，失败方向必须是允许。
pub(crate) fn group_cooling_store() -> Option<Arc<PostgresGroupCoolingStore>> {
    GROUP_COOLING_STORE.get().cloned()
}

pub(crate) fn behavioral_store() -> Option<Arc<PostgresBehavioralStore>> {
    BEHAVIORAL_STORE.get().cloned()
}

pub(crate) fn delivery_ledger() -> Option<Arc<PostgresDeliveryLedger>> {
    DELIVERY_LEDGER.get().cloned()
}

pub(crate) fn mind_store() -> Option<Arc<PostgresMindStore>> {
    MIND_STORE.get().cloned()
}

pub(crate) fn mind_runtime() -> Option<Arc<MindRuntime>> {
    MIND_RUNTIME.get().cloned()
}

pub(crate) fn executive_store() -> Option<Arc<PostgresExecutiveStore>> {
    EXECUTIVE_STORE.get().cloned()
}

pub(crate) fn executive_bootstrap_snapshot() -> Option<yunxi_core::ExecutiveSnapshot> {
    EXECUTIVE_BOOTSTRAP.get().and_then(Clone::clone)
}

/// Request persistence of the latest bounded Executive state.
///
/// The request is deliberately coalesced. A turn must not wait behind a
/// database round trip, and a busy runtime must not create one Tokio task per
/// event. The single worker below snapshots the controller only after taking
/// the shared operation lock, then checks the version again after the write.
pub(crate) async fn persist_executive_snapshot() -> Result<()> {
    if EXECUTIVE_STORE.get().is_none() {
        return Ok(());
    }
    let Some(controller) = EXECUTIVE_CONTROLLER.get() else {
        return Ok(());
    };
    let state = executive_save_state();
    let mut state = state.lock().await;
    let version = controller.version();
    state.requested_version = state.requested_version.max(version);
    state.dirty = true;
    if state.erasure_blocked {
        return Err(anyhow::anyhow!(
            "Yunxi Executive persistence is blocked by an incomplete data erasure"
        ));
    }
    drop(state);
    wake_executive_save_worker();
    Ok(())
}

fn executive_save_state() -> Arc<AsyncMutex<ExecutiveSaveState>> {
    EXECUTIVE_SAVE_STATE
        .get_or_init(|| Arc::new(AsyncMutex::new(ExecutiveSaveState::default())))
        .clone()
}

fn wake_executive_save_worker() {
    let worker = EXECUTIVE_SAVE_WORKER
        .get_or_init(|| {
            Arc::new(ExecutiveSaveWorker {
                notify: Notify::new(),
            })
        })
        .clone();
    if !EXECUTIVE_SAVE_WORKER_STARTED.swap(true, Ordering::AcqRel) {
        let worker_for_task = Arc::clone(&worker);
        kovi::tokio::spawn(async move {
            executive_save_worker(worker_for_task).await;
        });
    }
    worker.notify.notify_one();
}

async fn executive_save_worker(worker: Arc<ExecutiveSaveWorker>) {
    loop {
        worker.notify.notified().await;
        loop {
            let Some(store) = EXECUTIVE_STORE.get().cloned() else {
                break;
            };
            let Some(controller) = EXECUTIVE_CONTROLLER.get().cloned() else {
                break;
            };
            let save_lock = EXECUTIVE_SAVE_LOCK
                .get_or_init(|| Arc::new(AsyncMutex::new(())))
                .clone();
            let operation_guard = save_lock.lock().await;
            let state_lock = executive_save_state();
            let mut state = state_lock.lock().await;
            if !state.dirty || state.erasure_blocked {
                drop(operation_guard);
                break;
            }
            let epoch = state.erasure_epoch;
            let snapshot = controller.snapshot();
            let saved_version = snapshot.version;
            state.dirty = false;
            let requested_version = state.requested_version;
            drop(state);
            let result = kovi::tokio::time::timeout(
                EXECUTIVE_SAVE_TIMEOUT,
                store.save_runtime_snapshot(&snapshot),
            )
            .await;
            let current_version = controller.version();
            let mut state = state_lock.lock().await;
            let epoch_changed = epoch != state.erasure_epoch;
            let blocked = state.erasure_blocked;
            drop(operation_guard);

            match result {
                Ok(Ok(())) if !epoch_changed && !blocked => {
                    if state.dirty
                        || current_version > saved_version
                        || requested_version > saved_version
                    {
                        state.dirty = true;
                        state.requested_version = state.requested_version.max(current_version);
                    } else {
                        state.requested_version = saved_version;
                    }
                }
                Ok(Ok(())) => {
                    // An erasure cannot normally change the epoch while the
                    // operation lock is held. If a future alternate path does
                    // so, preserve any newer request/version and never mark
                    // the stale snapshot as the latest durable state.
                    if state.dirty || current_version > saved_version {
                        state.dirty = true;
                        state.requested_version = state.requested_version.max(current_version);
                    } else {
                        state.requested_version = 0;
                    }
                }
                Ok(Err(error)) => {
                    state.dirty = true;
                    state.requested_version = state.requested_version.max(current_version);
                    kovi::log::warn!("Yunxi Executive persistence failed: {error}");
                    drop(state);
                    wait_for_executive_save_retry(&worker).await;
                    continue;
                }
                Err(_) => {
                    state.dirty = true;
                    state.requested_version = state.requested_version.max(current_version);
                    kovi::log::warn!(
                        "Yunxi Executive persistence exceeded {:?}; latest state remains dirty",
                        EXECUTIVE_SAVE_TIMEOUT
                    );
                    drop(state);
                    wait_for_executive_save_retry(&worker).await;
                    continue;
                }
            }
            drop(state);
        }
    }
}

async fn wait_for_executive_save_retry(worker: &ExecutiveSaveWorker) {
    kovi::tokio::select! {
        _ = kovi::tokio::time::sleep(EXECUTIVE_SAVE_RETRY_DELAY) => {}
        _ = worker.notify.notified() => {}
    }
}

/// Erase Executive state through an explicitly selected store. Production
/// callers and isolated integration tests use the same bounded barrier while
/// supplying the store explicitly.
pub(crate) async fn erase_executive_scopes_with_store(
    scopes: &[yunxi_core::ExecutiveScope],
    require_store: bool,
    store: Option<&PostgresExecutiveStore>,
) -> Result<usize> {
    let mut ordered = scopes
        .iter()
        .map(|scope| {
            executive_store::scope_key(scope)
                .map(|key| (key, scope.clone()))
                .map_err(anyhow::Error::from)
        })
        .collect::<Result<Vec<_>>>()?;
    ordered.sort_by(|left, right| left.0.cmp(&right.0));
    ordered.dedup_by(|left, right| left.0 == right.0);
    if ordered.is_empty() {
        return Ok(0);
    }

    let save_lock = EXECUTIVE_SAVE_LOCK
        .get_or_init(|| Arc::new(AsyncMutex::new(())))
        .clone();
    let _operation_guard = save_lock.lock().await;
    let state_lock = executive_save_state();
    let mut state = state_lock.lock().await;
    let was_blocked = state.erasure_blocked;
    state.erasure_blocked = true;
    if !was_blocked {
        state.erasure_epoch = state.erasure_epoch.saturating_add(1);
        state.erasure_start_version = EXECUTIVE_CONTROLLER
            .get()
            .map_or(0, yunxi_core::ExecutiveController::version);
        // Any request made before this barrier belongs to the state that is
        // about to be erased. Requests arriving while blocked are retained.
        state.dirty = false;
        state.requested_version = 0;
    }
    drop(state);

    let result = async {
        let mut last_error = None;
        for attempt in 1..=EXECUTIVE_ERASURE_MAX_ATTEMPTS {
            match erase_executive_scopes_once(&ordered, require_store, store).await {
                Ok(removed) => return Ok(removed),
                Err(error) => {
                    kovi::log::warn!(
                        "Yunxi Executive scope erasure attempt {attempt}/{} failed: {error}",
                        EXECUTIVE_ERASURE_MAX_ATTEMPTS
                    );
                    last_error = Some(error);
                    if attempt < EXECUTIVE_ERASURE_MAX_ATTEMPTS {
                        kovi::tokio::time::sleep(
                            EXECUTIVE_ERASURE_RETRY_DELAY.saturating_mul(attempt as u32),
                        )
                        .await;
                    }
                }
            }
        }
        Err(last_error.expect("bounded Executive erasure loop always records a failed attempt"))
    }
    .await;

    match result {
        Ok(removed) => {
            let cleared_version = if ordered
                .iter()
                .any(|(_, scope)| matches!(scope, yunxi_core::ExecutiveScope::Global))
            {
                if let Some(controller) = EXECUTIVE_CONTROLLER.get() {
                    controller.clear_for_scope_data_erasure(&yunxi_core::ExecutiveScope::Global);
                    Some(controller.version())
                } else {
                    None
                }
            } else {
                if let Some(controller) = EXECUTIVE_CONTROLLER.get() {
                    for (_, scope) in &ordered {
                        controller.clear_for_scope_data_erasure(scope);
                    }
                }
                None
            };
            let current_version = EXECUTIVE_CONTROLLER
                .get()
                .map_or(0, yunxi_core::ExecutiveController::version);
            let mut state = state_lock.lock().await;
            let wake = finish_executive_erasure_state(&mut state, current_version, cleared_version);
            drop(state);
            if wake {
                wake_executive_save_worker();
            }
            Ok(removed)
        }
        Err(error) => {
            // Keep the block and epoch active. A later retry must acquire this
            // same lock and complete successfully before any save is allowed.
            Err(error)
        }
    }
}

/// Release a successful erase barrier without losing state that was produced
/// after the barrier began. `cleared_version` is the post-reset baseline for a
/// global erase; scoped erasures compare against the version at barrier start.
fn finish_executive_erasure_state(
    state: &mut ExecutiveSaveState,
    current_version: u64,
    cleared_version: Option<u64>,
) -> bool {
    let baseline = cleared_version.unwrap_or(state.erasure_start_version);
    let changed_after_barrier = current_version > baseline;
    let needs_save = state.dirty || changed_after_barrier;
    state.erasure_blocked = false;
    state.erasure_start_version = 0;
    state.dirty = needs_save;
    if needs_save {
        state.requested_version = state.requested_version.max(current_version);
    } else {
        state.requested_version = 0;
    }
    needs_save
}

async fn erase_executive_scopes_once(
    ordered: &[(String, yunxi_core::ExecutiveScope)],
    require_store: bool,
    store: Option<&PostgresExecutiveStore>,
) -> Result<usize> {
    let mut removed = 0_usize;
    if let Some(store) = store {
        for (_, scope) in ordered {
            let count = kovi::tokio::time::timeout(
                EXECUTIVE_ERASURE_TIMEOUT,
                store.erase_scope_data(scope),
            )
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "Yunxi Executive scope erasure exceeded {:?}",
                    EXECUTIVE_ERASURE_TIMEOUT
                )
            })?
            .map_err(anyhow::Error::from)?;
            removed = removed
                .checked_add(count)
                .ok_or_else(|| anyhow::anyhow!("Yunxi Executive erased row count overflow"))?;
        }
    } else if require_store {
        return Err(anyhow::anyhow!(
            "Yunxi Executive store is unavailable; erasure barrier remains closed"
        ));
    }
    Ok(removed)
}

pub(crate) fn register_mind_candidates(
    idempotency_key: String,
    context: MindCandidateContext,
    candidates: MindCandidates,
) -> bool {
    MIND_RUNTIME
        .get()
        .is_some_and(|runtime| runtime.register_candidates(idempotency_key, context, candidates))
}

pub(crate) fn observe_mind_decision(
    projection: yunxi_core::MindDecisionProjection,
    estimated_extra_tokens: usize,
) {
    if let Some(runtime) = MIND_RUNTIME.get() {
        runtime.observe_decision(projection, estimated_extra_tokens);
    }
}

pub(crate) fn register_mind_outgoing_fence(
    idempotency_key: String,
    input: &yunxi_core::PlannerInput,
    projection: yunxi_core::MindDecisionProjection,
) -> bool {
    MIND_RUNTIME
        .get()
        .is_some_and(|runtime| runtime.register_outgoing_fence(idempotency_key, input, projection))
}

pub(crate) fn discard_mind_outgoing_fence(idempotency_key: &str) {
    if let Some(runtime) = MIND_RUNTIME.get() {
        runtime.discard_outgoing_fence(idempotency_key);
    }
}

pub(crate) async fn pin_mind_outgoing_fence(
    idempotency_key: &str,
) -> Option<MindDeliveryPermit<'static>> {
    pin_mind_outgoing_fence_for_delivery(idempotency_key, false).await
}

pub(crate) async fn pin_mind_outgoing_fence_for_delivery(
    idempotency_key: &str,
    must_handle: bool,
) -> Option<MindDeliveryPermit<'static>> {
    let Some(runtime) = MIND_RUNTIME.get() else {
        return Some(MindDeliveryPermit::untracked());
    };
    runtime
        .pin_outgoing_fence(idempotency_key, must_handle)
        .await
}

pub(crate) fn commit_mind_candidates(idempotency_key: &str) {
    if let Some(runtime) = MIND_RUNTIME.get() {
        runtime.commit_candidates(idempotency_key);
    }
}

pub(crate) async fn mind_proactive_signals(person_id: PersonId) -> MindProactiveSignals {
    let Some(runtime) = MIND_RUNTIME.get() else {
        return MindProactiveSignals::default();
    };
    runtime
        .proactive_signals(person_id)
        .await
        .unwrap_or_else(|error| {
            kovi::log::warn!("Yunxi Mind proactive retrieval failed: {error}");
            MindProactiveSignals::default()
        })
}

pub(crate) fn mark_mind_proactive_used(reference: MindProactiveReference) {
    if let Some(runtime) = MIND_RUNTIME.get() {
        runtime.mark_proactive_used(reference);
    }
}

/// **这个念头此刻还成立吗**（还在、也没被擦除拦住）。
///
/// 投递搬进 Core 的回合之后，宿主不再握着那道屏障跨越投递——它不再自己做投递。
/// 但提交之前仍然要问一次：一个已经被擦除或已经过期的念头，不该成为这一轮开口的理由
/// （这与并进回合之前 `pin_mind_proactive_reference` 拦住的那一档是同一件事）。
///
/// 读不到 mind 运行时（未初始化）时按"成立"处理：那是启动早期的正常状态，
/// 不该因此让主动开口整条停摆。
pub(crate) async fn mind_proactive_reference_is_current(
    reference: Option<MindProactiveReference>,
) -> bool {
    let Some(reference) = reference else {
        return true;
    };
    let Some(runtime) = MIND_RUNTIME.get() else {
        return true;
    };
    runtime.proactive_reference_current(reference).await
}

pub(crate) fn observe_mind_maintenance_tick() {
    if let Some(bridge) = CORE_BRIDGE.get() {
        bridge.observe_maintenance_tick();
    }
}

/// `#立场` 的内容：她目前持有哪些看法，以及每条有多稳固。
///
/// 存在的理由有两条：一是**验收**——立场层整条管道曾经静默产出 0 行，没有这个命令
/// 就只能去查数据库表；二是这件事本身就值得她能"说"出来。
/// 把证据来源汇总渲染成一行，挂在 `#立场` 的表头。
///
/// 三件事按重要性排：**有效命中率**（有证据的立场里有多少条凭的是记忆——也就是模型
/// 有没有真在用 `basis`）、按指向的分布、按档位的分布。没有证据的立场单独报，因为
/// 它们在这三个比例里都不出现，容易被读成"没有"。
fn evidence_provenance_line(summary: yunxi_core::BeliefEvidenceSummary) -> String {
    let mut line = format!("\n证据来源：{}", memory_hit_headline(summary));
    line.push_str(&format!("\n  指向：{}", pointer_counts(summary)));
    let tiers = tier_counts(summary);
    if !tiers.is_empty() {
        line.push_str(&format!("\n  档次：{tiers}"));
    }
    if summary.without_evidence > 0 {
        line.push_str(&format!(
            "\n  另有 {} 条立场没有任何证据（追溯不回去）",
            summary.without_evidence
        ));
    }
    line
}

/// 日志用的**单行**版本。同一份口径，只是排版不同——两份各写一遍迟早会分叉。
fn evidence_provenance_log_line(summary: yunxi_core::BeliefEvidenceSummary) -> String {
    let mut line = memory_hit_headline(summary);
    line.push_str(" · 指向 ");
    line.push_str(&pointer_counts(summary));
    let tiers = tier_counts(summary);
    if !tiers.is_empty() {
        line.push_str(" · 档次 ");
        line.push_str(&tiers);
    }
    if summary.without_evidence > 0 {
        line.push_str(&format!(" · 无证据 {} 条", summary.without_evidence));
    }
    line
}

/// 有效命中率那一段。**没有分母时说"还没有"，不报 0%**：0% 会被读成"模型完全没用过"，
/// 那是另一回事。
fn memory_hit_headline(summary: yunxi_core::BeliefEvidenceSummary) -> String {
    match summary.memory_cited_ratio() {
        Some(ratio) => format!(
            "记忆命中 {:.0}%（{}/{} 条有证据的立场凭记忆）",
            ratio * 100.0,
            summary.beliefs_citing_memories,
            summary.with_evidence()
        ),
        None => "还没有任何一条立场带证据".to_string(),
    }
}

fn pointer_counts(summary: yunxi_core::BeliefEvidenceSummary) -> String {
    format!(
        "记忆 {} · 消息 {} · 事件 {} · 情节 {} · 人设种子 {} · 共 {} 条",
        summary.memories,
        summary.messages,
        summary.events,
        summary.episodes,
        summary.seeds,
        summary.evidence
    )
}

fn tier_counts(summary: yunxi_core::BeliefEvidenceSummary) -> String {
    let mut tiers = summary
        .tier_rows()
        .into_iter()
        .map(|(source, count)| format!("{} {count}", tier_label(source)))
        .collect::<Vec<_>>()
        .join(" · ");
    if summary.custom_tier > 0 {
        if !tiers.is_empty() {
            tiers.push_str(" · ");
        }
        tiers.push_str(&format!("自定义值 {}", summary.custom_tier));
    }
    tiers
}

/// 档位的中文名。**穷举 match**：`BeliefSource` 加了变体而这里漏了，编译就过不去。
fn tier_label(source: yunxi_core::BeliefSource) -> &'static str {
    use yunxi_core::BeliefSource;
    match source {
        BeliefSource::Seed => "人设种子",
        BeliefSource::Conversation => "用户明说",
        BeliefSource::ToolResult => "工具结果",
        BeliefSource::Experience => "她的经历",
        BeliefSource::Reflection => "反思",
        BeliefSource::Inference => "推断",
    }
}

pub(crate) async fn stances_report() -> Result<String> {
    let store = MIND_STORE.get().context("Yunxi Mind store 尚未初始化")?;
    let runtime = MIND_RUNTIME
        .get()
        .context("Yunxi Mind runtime 尚未初始化")?;
    let capacity = runtime.config().max_learned_beliefs_per_scope();
    // 全限定调用：BeliefStore 与 InterestStore 等方法同名，引 trait 会让这个文件里
    // 所有 store 调用都变成二义。
    let beliefs = yunxi_core::BeliefStore::relevant(
        store.as_ref(),
        &[MindScope::Global],
        "",
        chrono::Utc::now(),
        capacity,
    )
    .await
    .map_err(anyhow::Error::from)?;
    let mut report = format!("芸汐的立场（{} 条，上限 {capacity}）", beliefs.len());
    if beliefs.is_empty() {
        report.push_str(
            "\n她还没有形成任何立场。立场候选来自模型回复里带的 mind_candidates；\n\
             如果这里长期为空，先查日志里有没有「立场候选被安全过滤丢弃」。",
        );
        return Ok(report);
    }
    // **证据是从哪来的、有多硬**——"模型到底有没有真的用 basis"的可对账口径。
    // 从已存的立场算，所以重启、换机器、隔几天再查都是同一份账。
    report.push_str(&evidence_provenance_line(
        yunxi_core::summarize_belief_evidence(&beliefs),
    ));
    for (index, belief) in beliefs.iter().enumerate() {
        report.push_str(&format!(
            "\n{}. {}\n   置信 {:.2} · 稳固 {:.2} · 被挑战 {} 次 · 证据 {} 条 · 更新 {}",
            index + 1,
            belief.proposition(),
            belief.confidence(),
            belief.stability(),
            belief.contradiction_count(),
            belief.evidence_refs().len(),
            belief.updated_at().format("%Y-%m-%d %H:%M UTC"),
        ));
    }
    Ok(report)
}

pub(crate) async fn mind_status_report() -> Result<String> {
    let store = MIND_STORE.get().context("Yunxi Mind store 尚未初始化")?;
    let runtime = MIND_RUNTIME
        .get()
        .context("Yunxi Mind runtime 尚未初始化")?;
    let stored = store.status().await.map_err(anyhow::Error::from)?;
    let metrics = runtime.metrics();
    let reasons = runtime.reasons();
    let last_reflection =
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(metrics.last_reflection_unix_ms)
            .map_or_else(|| "尚未执行".to_string(), |at| at.to_rfc3339());
    Ok(format!(
        "Yunxi Mind 状态\n模式：{:?}\n版本：{}\n持久状态：belief {}，preference {}，interest {}，open question {}，active agenda {}\n候选：registered {}，applied {}，rejected {}\n反思：total {}，failed {}，last {}，额外模型调用 0\n更新：belief {}，preference {}，interest {}，agenda {}\n决策：observed {}，shadow delta {}，active delta {}，estimated extra tokens {}\n快照：requests {}，latency last/avg/max {:.2}/{:.2}/{:.2} ms，blocked {}\n发送栅栏：registered {}，rejected {}，stale {}\n原因：disposition={:?} tags={:?}，agenda={:?}，belief={:?}，proactive={:?}\n运行：events {}，proactive uses {}，erasures {}",
        runtime.config().influence_mode(),
        stored.version,
        stored.beliefs,
        stored.preferences,
        stored.interests,
        stored.open_questions,
        stored.active_agenda,
        metrics.candidates_registered,
        metrics.candidates_applied,
        metrics.candidates_rejected,
        metrics.reflections,
        metrics.reflection_failures,
        last_reflection,
        metrics.belief_updates,
        metrics.preference_updates,
        metrics.interest_updates,
        metrics.agenda_updates,
        metrics.decision_observations,
        metrics.shadow_decision_deltas,
        metrics.active_decision_deltas,
        metrics.estimated_extra_prompt_tokens,
        metrics.snapshot_requests,
        metrics.snapshot_latency_last_micros as f64 / 1_000.0,
        if metrics.snapshot_requests == 0 {
            0.0
        } else {
            metrics.snapshot_latency_total_micros as f64
                / metrics.snapshot_requests as f64
                / 1_000.0
        },
        metrics.snapshot_latency_max_micros as f64 / 1_000.0,
        metrics.blocked_snapshots,
        metrics.outgoing_fences_registered,
        metrics.outgoing_fences_rejected,
        metrics.outgoing_fences_stale,
        reasons.last_disposition,
        reasons.last_decision_reasons,
        reasons.last_agenda_source,
        reasons.last_belief_source,
        reasons.last_proactive_kind,
        metrics.events_observed,
        metrics.proactive_uses,
        metrics.erasures,
    ))
}

/// Return a deliberately metadata-only Intrinsic report.  The runtime report
/// is already bounded at its source; this final cap protects the chat command
/// if a future engine adds another diagnostic field.
pub(crate) fn intrinsic_status_report() -> String {
    let report = intrinsic_runtime::get()
        .map(|runtime| runtime.status_report())
        .unwrap_or_else(|| {
            "Intrinsic 状态\n加载状态：尚未安装\n能力：text=false，vision=false".to_owned()
        });
    bound_status_report(report)
}

/// Render Executive state without exposing natural-language state payloads.
/// IDs, enum values, counts, and reason tags are sufficient for operations;
/// prompts, expectation patterns, goal text, and model outputs stay private.
pub(crate) fn executive_status_report() -> String {
    let Some(controller) = executive_controller() else {
        return "Yunxi Executive 状态\n加载状态：尚未安装".to_owned();
    };
    let snapshot = controller.snapshot();
    let capability = &snapshot.cognitive_capability;
    let intrinsic = intrinsic_runtime::get();
    let (queue, inferences, vision_inferences, failures, fallbacks) = intrinsic
        .as_ref()
        .map(|runtime| {
            let metrics = runtime.metrics();
            (
                format!(
                    "parallel={} timeout_ms={}",
                    runtime.runtime().config().max_parallel,
                    runtime.runtime().config().queue_timeout_ms
                ),
                metrics.inferences,
                metrics.vision_inferences,
                metrics.failures,
                metrics.fallbacks,
            )
        })
        .unwrap_or_else(|| ("unavailable".to_owned(), 0, 0, 0, 0));
    let decision_tags = snapshot
        .recent_decisions
        .iter()
        .flat_map(|decision| decision.reason_tags.iter())
        .take(yunxi_core::MAX_REASON_TAGS)
        .map(|tag| format!("{:?}", tag))
        .collect::<Vec<_>>()
        .join(", ");
    let reflection = mind_runtime().map_or_else(
        || "unavailable".to_owned(),
        |runtime| {
            let metrics = runtime.metrics();
            format!(
                "total={} failed={} last_unix_ms={}",
                metrics.reflections, metrics.reflection_failures, metrics.last_reflection_unix_ms
            )
        },
    );
    bound_status_report(format!(
        "Yunxi Executive 状态\n版本：{}\n当前/偏好 tier：{}/{}\nIntrinsic：health={:?} text={} vision={} version={} adapter={} manifest={}\nStrong：{}\n队列/指标：{}；text={} vision={} failures={} fallbacks={}\n期待({})：pending-only metadata\n最近决策({}) tags：{}\n反思：{}",
        snapshot.version,
        capability.current_tier,
        capability.preferred_tier,
        capability.intrinsic_health,
        capability.text_available,
        capability.vision_available,
        capability
            .intrinsic_version
            .as_ref()
            .map(|version| version.model_id.as_str())
            .unwrap_or("unknown"),
        capability
            .intrinsic_version
            .as_ref()
            .and_then(|version| version.adapter_version.as_deref())
            .unwrap_or("none"),
        capability
            .intrinsic_version
            .as_ref()
            .map(|version| version.manifest_hash.as_str())
            .unwrap_or("unknown"),
        capability.strong_available,
        queue,
        inferences,
        vision_inferences,
        failures,
        fallbacks,
        snapshot.pending_expectations.len(),
        snapshot.recent_decisions.len(),
        decision_tags,
        reflection,
    ))
}

fn bound_status_report(report: String) -> String {
    const MAX_STATUS_CHARS: usize = 4_096;
    report.chars().take(MAX_STATUS_CHARS).collect()
}

/// 用**聊天事实**给这个人在 Core 里建初值（affect / relation 各一行，只在缺行时写）。
///
/// 这是 `seed_if_absent`：Core 一旦有了自己的演化（证据通道 nudged 过的行），就永远
/// 不会被这里的初值盖回去。所以它只做一件事——让"新认识的人"有一行中性起点，而不是
/// 让后面每一处读关系都拿到 `None`。
///
/// **它以前读的是 legacy 档案的 `relationship_level` / `interaction_count`。** 那两个
/// 数字本身来自档案维护逻辑，而档案已经不再是真相（口径 2 第三条）。现在改成从事实
/// 推导：聊过多少轮就是熟悉度，最近聊过多久就是 `idle`；等级与好感一律从中性起步
/// （等级低是"不熟"不是"有仇"，见 `legacy_relation_projection` 的注释）。
pub(crate) async fn project_user_state_from_chat(
    user_id: i64,
    interaction_count: u32,
    mood: Option<(&str, u8)>,
) {
    let Some(identities) = IDENTITY_STORE.get() else {
        return;
    };
    let Ok(external) = qq::person(user_id) else {
        return;
    };
    let Ok(person_id) = identities.resolve_external_identity(&external).await else {
        return;
    };
    if let Some(affect_store) = AFFECT_STORE.get()
        && let Some((mood_name, intensity)) = mood
    {
        let (valence, arousal, curiosity) = legacy_mood_projection(mood_name, intensity);
        // social_energy 以前由 relationship_level/10 给；那个数字现在不再维护，
        // 所以改成中性 0.5——它在 Core 里本来就该由证据与情绪演化。
        let state = AffectState {
            valence,
            arousal,
            social_energy: 0.5,
            curiosity,
        };
        if let Err(error) = affect_store.seed_if_absent(person_id, state).await {
            kovi::log::warn!("Yunxi affect bootstrap failed for QQ user {user_id}: {error}");
        }
    }
    if let Some(relation_store) = RELATION_STORE.get() {
        let relation = bootstrap_relation_from_chat(person_id, interaction_count);
        if let Err(error) = relation_store.seed_if_absent(relation).await {
            kovi::log::warn!("Yunxi relation bootstrap failed for QQ user {user_id}: {error}");
        }
    }
}

/// 新认识一个人时的关系初值：**熟悉度来自事实（聊过多少轮），其余一律中性**。
///
/// 抽成纯函数是为了让两条不变量可测，见下面的用例。
#[must_use]
fn bootstrap_relation_from_chat(person_id: PersonId, interaction_count: u32) -> RelationState {
    let familiarity = (f64::from(interaction_count.min(100)) / 100.0) as f32;
    RelationState {
        person_id,
        familiarity: familiarity.clamp(-1.0, 1.0),
        affinity: 0.0,
        trust: 0.0,
        comfort: 0.0,
        tension: 0.0,
    }
}

/// 关系建档的两条不变量（`legacy_relation_projection` 删除后保留，别丢）：
///
/// 1. **建档不许凭空造出张力**——`tension` 的语义是"被持续不友好对待的证据累积"，
///    只有证据通道能抬升它；
/// 2. **建档不许凭空造出负好感**——等级低是"不熟"，不是"有仇"。那个函数当年把新用户
///    的默认等级 1 译成好感 **-0.8**；好感接进语气档与放行判据之后，那意味着"每个新
///    认识的人一建档就是她不喜欢的人"。现在一律 0（中性起步），好感只能靠证据挣。
fn legacy_mood_projection(mood: &str, intensity: u8) -> (f32, f32, f32) {
    let valence = match mood {
        "happy" | "excited" | "playful" | "confident" => 0.75,
        "calm" | "thoughtful" | "neutral" => 0.0,
        "sad" | "lonely" | "shy" => -0.55,
        "angry" => -0.8,
        "curious" => 0.25,
        _ => 0.0,
    };
    let arousal = ((f32::from(intensity.min(10)) / 10.0) * 2.0 - 1.0).clamp(-1.0, 1.0);
    let curiosity = if mood == "curious" { 0.9 } else { 0.5 };
    (valence, arousal, curiosity)
}

pub(crate) fn install_core_bridge(bridge: Arc<bridge::CoreBridge>) -> Result<()> {
    CORE_BRIDGE
        .set(bridge)
        .map_err(|_| anyhow::anyhow!("Yunxi CoreBridge 已经安装"))
}

pub(crate) fn install_executive_controller(
    executive: yunxi_core::ExecutiveController,
) -> Result<()> {
    EXECUTIVE_CONTROLLER
        .set(executive)
        .map_err(|_| anyhow::anyhow!("Yunxi Executive 已经安装"))
}

pub(crate) fn executive_controller() -> Option<yunxi_core::ExecutiveController> {
    EXECUTIVE_CONTROLLER.get().cloned()
}

/// Refresh startup/runtime capability facts before a new planning turn. The
/// Intrinsic self-test can finish after the bridge is installed, so the
/// Executive must not retain a stale healthy bit in its bounded snapshot.
pub(crate) fn refresh_executive_capability() {
    let (Some(controller), Some(intrinsic)) =
        (EXECUTIVE_CONTROLLER.get(), intrinsic_runtime::get())
    else {
        return;
    };
    if let Err(error) = controller.set_capability(intrinsic.capability_snapshot()) {
        kovi::log::warn!("Yunxi Executive capability refresh rejected: {error}");
    }
}

pub(crate) async fn begin_qq_user_data_erasure(user_id: i64) -> Result<bridge::UserDataErasure> {
    crate::quiet_commitment::erase_qq_user(user_id);
    crate::poke::forget_user(user_id);
    let bridge = CORE_BRIDGE.get().context("Yunxi CoreBridge 尚未安装")?;
    bridge.begin_user_data_erasure(user_id).await
}

pub(crate) async fn begin_qq_group_data_erasure(group_id: i64) -> Result<bridge::GroupDataErasure> {
    crate::quiet_commitment::erase_qq_group(group_id);
    crate::poke::forget_group(group_id);
    let bridge = CORE_BRIDGE.get().context("Yunxi CoreBridge 尚未安装")?;
    bridge.begin_group_data_erasure(group_id).await
}

pub(crate) async fn delete_mind_person_domain_data(
    person_id: Option<PersonId>,
    conversation_ids: &[ConversationId],
) -> Result<Option<MindErasureGuard>> {
    let store = MIND_STORE
        .get()
        .context("Yunxi Mind store 尚未初始化，删除屏障保持关闭")?;
    let runtime = MIND_RUNTIME
        .get()
        .context("Yunxi Mind runtime 尚未初始化，删除屏障保持关闭")?;
    let erasure = runtime.begin_erasure(person_id, conversation_ids).await;
    retry_mind_erasure(|| async {
        if let Some(person_id) = person_id {
            MindDataErasure::erase_person(store.as_ref(), person_id).await?;
        }
        for conversation_id in conversation_ids {
            MindDataErasure::erase_conversation(store.as_ref(), *conversation_id).await?;
        }
        Ok(())
    })
    .await?;
    Ok(Some(erasure))
}

pub(crate) async fn delete_mind_conversation_data(
    conversation_ids: &[ConversationId],
) -> Result<Option<MindErasureGuard>> {
    let store = MIND_STORE
        .get()
        .context("Yunxi Mind store 尚未初始化，删除屏障保持关闭")?;
    let runtime = MIND_RUNTIME
        .get()
        .context("Yunxi Mind runtime 尚未初始化，删除屏障保持关闭")?;
    let erasure = runtime.begin_erasure(None, conversation_ids).await;
    retry_mind_erasure(|| async {
        for conversation_id in conversation_ids {
            MindDataErasure::erase_conversation(store.as_ref(), *conversation_id).await?;
        }
        Ok(())
    })
    .await?;
    Ok(Some(erasure))
}

async fn retry_mind_erasure<F, Fut>(mut operation: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), yunxi_core::MindDataErasureError>>,
{
    let mut last_error = None;
    for attempt in 1..=MIND_ERASURE_MAX_ATTEMPTS {
        match operation().await {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < MIND_ERASURE_MAX_ATTEMPTS {
                    kovi::tokio::time::sleep(std::time::Duration::from_millis(
                        100 * attempt as u64,
                    ))
                    .await;
                }
            }
        }
    }
    Err(anyhow::Error::new(last_error.expect(
        "Mind erasure loop always records a failed attempt",
    )))
}

/// 回放账本的保留天数（训练数据不是事实来源，所以比记忆短）。
const REPLAY_LOG_RETENTION_DAYS: i64 = 30;

/// 上线请求审计的保留天数。它比回放更"取证"，但同样是旁路数据。
const WIRE_AUDIT_RETENTION_DAYS: i64 = 30;

/// 给"真正要发出去的那份请求"取证（P0 第三件）。
///
/// **best-effort**：失败只返回错误字符串。审计是旁路，绝不能因为它没写成而影响这一轮。
pub(crate) async fn record_wire_audit(
    messages: &[crate::model::BotMemory],
    purpose: &str,
    shape: &wire_audit::TurnShape,
    event_id: yunxi_core::EventId,
) -> Result<u64, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    // 配置是个临时值，先落成绑定再借用（`prompt().persona()` / `group_prompt()`
    // 的寿命只到语句末）。群聊身份不是私聊人格：审计要认真正发出去的那一份，
    // 否则群友身份那几百字节会被算成未登记正文。
    let config = crate::config::get();
    let identity = if shape.direct == Some(false) {
        config.prompt().group_prompt()
    } else {
        config.prompt().persona().to_owned()
    };
    let audit = wire_audit::inspect(
        messages,
        &identity,
        core_model::host_instruction_catalogue(),
        shape,
    );
    // **未登记正文 = 我们自己写漏了**：system 那一段全是宿主写的，用户的话在别的角色里。
    // 门禁要到下一次维护循环才红，而那时离出错的那次请求已经很远；
    // 这里当场打一条，把"哪一段"直接抬到日志面上——
    // 只有计数的话，排查的人拿不到任何线索，只能把整条链路重读一遍。
    if audit.unknown_system_count > 0 {
        eprintln!(
            "[WARN] 线上报文里有 {} 段未登记的 system 正文（共 {} 字节），头一段是：{}",
            audit.unknown_system_count,
            audit.unknown_system_bytes,
            audit
                .unknown_system_sample
                .as_deref()
                .unwrap_or("（这次没留摘录）")
        );
    }
    wire_audit::append(
        pool,
        chrono::Utc::now(),
        purpose,
        &audit,
        Some(event_id.into_uuid()),
    )
    .await
    .map_err(|error| error.to_string())
}

/// 开口语料（`purpose = core_turn`）的保留天数。旁观身份行走
/// `memory.speaker_attribution_retention_days`（默认 14），不共用这个窗。
const DIALOGUE_SAMPLE_RETENTION_DAYS: i64 = 30;

/// 单条样本里上下文部分的字节上限。与表上的 `CHECK` 是同一个数——
/// 两处漂开就会在写入时撞检查约束，而那是运行时才发现的那类错。
const DIALOGUE_CONTEXT_MAX_BYTES: usize = dialogue_store::MAX_SAMPLE_TEXT_BYTES;

/// 落一轮对话语料：**真正会发出去的那几条正文**，配这一轮定稿的对话上下文。
///
/// **best-effort**：失败只返回错误字符串。语料是旁路采集，绝不能因为它没写成
/// 而影响这一轮——用户看到的那条回复与它无关。
pub(crate) async fn record_dialogue_samples(
    conversation_id: yunxi_core::ConversationId,
    turn_id: String,
    purpose: &'static str,
    context: &str,
    replies: &[String],
) -> Result<u64, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    let occurred_at = chrono::Utc::now();
    let samples: Vec<dialogue_store::DialogueSample> = replies
        .iter()
        .filter(|reply| !reply.trim().is_empty())
        .map(|reply| dialogue_store::DialogueSample {
            occurred_at,
            conversation_id,
            turn_id: turn_id.clone(),
            purpose,
            policy_version: yunxi_core::REPLAY_POLICY_VERSION.to_owned(),
            context: context.to_owned(),
            reply: reply.clone(),
        })
        .collect();
    dialogue_store::append(pool, &samples)
        .await
        .map_err(|error| error.to_string())
}

/// 入站群消息记下是谁在说——她沉默时也写。
///
/// **不改变回复率、概率、人格或长度**：旁路采集，给 shadow 的 `y_self` 用。
/// `observe_only` 进不了规划器，开口语料不会涨；这一行是回放账本按
/// `event_id` 对齐发言人的键。
pub(crate) async fn record_speaker_attribution(
    conversation_id: yunxi_core::ConversationId,
    turn_id: String,
    speaker_id: yunxi_core::PersonId,
    speaker_qq: i64,
    speaker_names: &memory_writeback::SenderNames,
    content: &str,
) -> Result<u64, String> {
    let Some(pool) = database::pool_ref() else {
        return Ok(0);
    };
    let context = dialogue_store::speaker_attribution_context(
        &speaker_id.to_string(),
        speaker_qq,
        &speaker_names.card,
        &speaker_names.nickname,
        content,
    )
    .map_err(|error| error.to_string())?;
    let sample = dialogue_store::DialogueSample {
        occurred_at: chrono::Utc::now(),
        conversation_id,
        turn_id,
        purpose: dialogue_store::SPEAKER_ATTRIBUTION_PURPOSE,
        policy_version: yunxi_core::REPLAY_POLICY_VERSION.to_owned(),
        context,
        reply: dialogue_store::SPEAKER_ATTRIBUTION_REPLY.to_owned(),
    };
    dialogue_store::append(pool, std::slice::from_ref(&sample))
        .await
        .map_err(|error| error.to_string())
}

/// 近况快照：**只报能机械数出来的东西**。
///
/// 计划 §2 的指标里有一半要人工标注（该不该沉默、接得对不对），今天算不出来。
/// 这个结构只装**不需要标注**的那一半——它就是那些指标的分母，
/// 也是"她到底动没动"的唯一可见读数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ActivitySnapshot {
    /// 窗口内的回合数。
    pub(crate) turns: i64,
    /// 其中产出可见正文的。
    pub(crate) spoke: i64,
    /// 其中选择沉默的。
    pub(crate) silent: i64,
    /// 窗口内的**开口语料**条数（`purpose = core_turn`）。旁观身份行不算。
    pub(crate) samples: i64,
    /// 窗口内"问不出去"的门禁判定条数（安静期不算）。
    pub(crate) gates_unavailable: i64,
    /// **冲动处置的四分类**（走到表达闸门的那些轮各占多少）。
    ///
    /// `turns` 与这四个数**不是同一个分母**：只有走到表达闸门的轮才有这一列，
    /// 其余（注意力门先挡下的 `observe_only` / `ignore`，以及判定之前就被拦下的）
    /// 落 `NULL`，也就是 `disposition_absent`。放在同一行里报，是为了让人
    /// **一眼看见分母差多少**——`turns=946` 而四类加起来 195 是正常的，
    /// 不是丢数据。
    pub(crate) no_impulse: i64,
    /// 有冲动，被风险压住。
    pub(crate) silenced: i64,
    /// 有冲动、也该说，但不是现在（会落成一件未结之事）。
    pub(crate) waited: i64,
    /// 有冲动，而且说了。
    pub(crate) spoken: i64,
    /// **没有读数**的那一轮数（`NULL`：压根没走到表达闸门，或老行）。
    pub(crate) disposition_absent: i64,
}

impl ActivitySnapshot {
    /// 一行人读摘要。
    #[must_use]
    pub(crate) fn describe(&self, window_days: i64) -> String {
        let disposition = self.no_impulse + self.silenced + self.waited + self.spoken;
        format!(
            "她的近况（近 {window_days} 天）：回合 {}（说了 {} / 沉默 {}）、语料 {} 条、门禁问不出去 {} 条；\
             冲动处置（走到表达闸门的 {disposition} 轮）：没冲动 {} / 压住 {} / 推后 {} / 说出口 {}，\
             另有 {} 轮没走到闸门（没有读数）",
            self.turns,
            self.spoke,
            self.silent,
            self.samples,
            self.gates_unavailable,
            self.no_impulse,
            self.silenced,
            self.waited,
            self.spoken,
            self.disposition_absent,
        )
    }

    /// **一句话结论**：设备在转，但她一句都没说。
    ///
    /// 单独抽出来是因为它正是最容易被忽略的那种状态：所有计数都正常、
    /// 门禁全绿，而唯一的产出（语料）是 0。写给"看一眼日志"的人。
    #[must_use]
    pub(crate) fn headline(&self) -> Option<&'static str> {
        (self.turns > 0 && self.spoke == 0).then_some(
            "窗口内有回合但她一次都没开口——语料只在她说出话的轮里产生，\
             所以下游（语料 / 请求审计 / 零提示词闸门）全都是空的",
        )
    }
}

/// 读一次**指标基线**（协议 §2 的 12 条），以及三条要人判的指标的抽样框。
///
/// 与 [`activity_snapshot`] 的分工：那个报"这台机器转了多少"，这个报"她的行为
/// 这一周是什么样、还有哪几条量不出来"。两者都只读账本。
pub(crate) async fn metric_baseline(
    window_days: i64,
) -> Result<(eval_metrics::Baseline, Vec<eval_metrics::LabelFrame>, i64), String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    let now = chrono::Utc::now();
    let baseline = eval_metrics::read(pool, now, window_days)
        .await
        .map_err(|error| error.to_string())?;
    let (frame, skipped) = eval_metrics::label_frame(pool, now, window_days)
        .await
        .map_err(|error| error.to_string())?;
    Ok((baseline, frame, skipped))
}

/// 读一次**决策覆盖**（第 3 步的门到底挡住了多少）：可开口的事件里有多少问过模型。
pub(crate) async fn decision_coverage(window_days: i64) -> Result<String, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    eval_metrics::coverage(pool, chrono::Utc::now(), window_days)
        .await
        .map(|coverage| coverage.describe())
        .map_err(|error| error.to_string())
}

/// 本进程累计的**群聊旁听采样结论分布**：那条手写公式各挡在哪个理由上。
///
/// 第 3 步要判"这条公式到底做了什么"，而日志里那行只在结论变化时报——
/// "报了 11 次"不等于"挡下 11 条"。这一行给的是**按条计数**。
/// 与反事实读数配合才有意义：出现"她说会开口而代码沉默"时，
/// 要能分清那是**掷骰子没中**还是**额度用完**（见 `bridge::AMBIENT_TALLY`）。
///
/// **口径如实写在行里**：进程内累计，重启即清零。
pub(crate) fn ambient_gate_tally() -> String {
    format!("群聊旁听采样：{}", bridge::ambient_tally_summary())
}

/// 延后晋升的当前状态（一行给人读）。**它是"管子还活着吗"的唯一读数**：
/// 留住那一步是无声的，开关关着时不发任何东西——真等开关打开那天才发现它早就断了，
/// 是这类机制最典型的失败方式。
#[must_use]
pub(crate) fn shadow_promotion_status() -> String {
    let (retained, held) = bridge::shadow_promotion_snapshot();
    let scope = match crate::config::promote_shadow_candidates_scope() {
        crate::config::ShadowPromotionScope::Off => "off（干跑：只记不发）",
        crate::config::ShadowPromotionScope::Dice => "dice（只补骰子没抽中的）",
        crate::config::ShadowPromotionScope::All => "all（判断类规则全交）",
    };
    // **提问限额也打出来**：`ask_per_hour = 0` 等于把整条 shadow 通道关掉，
    // 而那个状态下**一条提问日志都不会有**（没有提问就没有日志）——只在配置里
    // 留一个 0，现象是"读数忽然不涨了"。把生效值写在这一行里，至少每次启动看得见。
    let (burst, per_hour) = crate::config::shadow_ask_limits().unwrap_or((1, 2));
    let limits = if per_hour == 0 {
        "0/小时（**等于关掉**）".to_owned()
    } else {
        format!("{per_hour}/小时（突发 {burst}）")
    };
    format!(
        "延后晋升：开关={scope}；提问限额={limits}；\
         本进程已留住 {retained} 条候选、当前持有 {held} 条（重启即清零）"
    )
}

/// 读一次**影子对拍**（第 3 步）：权重说会不会开口，与这一轮发出去没有，逐条并排。
///
/// 与 `decision_coverage` 分工：那个报"**有没有问到她**"（分母），这个报
/// "**问到的那些她怎么答**"（分子）。两个都缺的话，`would_*` 那一列就只是
/// 一本没有读者的账。
pub(crate) async fn shadow_agreement(window_days: i64) -> Result<[String; 2], String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    eval_metrics::shadow_agreement(pool, chrono::Utc::now(), window_days)
        .await
        .map(|agreement| [agreement.describe(), agreement.describe_positive_control()])
        .map_err(|error| error.to_string())
}

/// 读一次近况。**只读，不改任何状态**。
pub(crate) async fn activity_snapshot(window_days: i64) -> Result<ActivitySnapshot, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    activity_snapshot_of(pool, chrono::Utc::now(), window_days)
        .await
        .map_err(|error| error.to_string())
}

/// 近况读数本体：**池从外面传**（与 `eval_metrics::read` 同一形状）。
///
/// 抽出来是为了让这一格能被真库用例钉住——`pool_ref()` 是进程级全局，
/// 焊死在函数里的话，用例只能靠"生产进程恰好连着库"才跑得到，那种网等于没有。
async fn activity_snapshot_of(
    pool: &sqlx_postgres::PgPool,
    now: chrono::DateTime<chrono::Utc>,
    window_days: i64,
) -> Result<ActivitySnapshot, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let row = sqlx_core::query::query(&format!(
        "SELECT
            (SELECT COUNT(*) FROM {replays} WHERE occurred_at >= $1) AS turns,
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND chosen_action = 'speak') AS spoke,
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND chosen_action = 'silent') AS silent,
            (SELECT COUNT(*) FROM {samples}
              WHERE occurred_at >= $1 AND purpose = '{core_turn}') AS samples,
            (SELECT COUNT(*) FROM {verdicts}
              WHERE occurred_at >= $1 AND verdict = 'inconclusive'
                AND cause = 'unavailable') AS gates_unavailable,
            -- **冲动处置的四分类**（那一列的唯一读者）。
            --
            -- 只数走到表达闸门的那些轮：`expression_disposition IS NULL` 单独报，
            -- 因为「没有读数」与「没有冲动」是两件事（见 `replay_store` 那一列的说明）。
            -- 不把四类并成「有冲动 / 没冲动」两格：`silenced` 与 `waited` 在外人看来
            -- 都是「她没说话」，而成因不同——那正是这一列存在的理由。
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND expression_disposition = 'no_impulse') AS no_impulse,
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND expression_disposition = 'impulse_silenced') AS silenced,
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND expression_disposition = 'impulse_waited') AS waited,
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND expression_disposition = 'impulse_spoken') AS spoken,
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND expression_disposition IS NULL) AS disposition_absent",
        replays = replay_store::TABLE,
        samples = dialogue_store::TABLE,
        verdicts = verifier_store::TABLE,
        core_turn = dialogue_store::CORE_TURN_PURPOSE,
    ))
    .bind(now - chrono::Duration::days(window_days))
    .fetch_one(pool)
    .await?;
    Ok(ActivitySnapshot {
        turns: row.get("turns"),
        spoke: row.get("spoke"),
        silent: row.get("silent"),
        samples: row.get("samples"),
        gates_unavailable: row.get("gates_unavailable"),
        no_impulse: row.get("no_impulse"),
        silenced: row.get("silenced"),
        waited: row.get("waited"),
        spoken: row.get("spoken"),
        disposition_absent: row.get("disposition_absent"),
    })
}

/// 按保留期清理对话语料（维护轮调用）。开口语料与旁观身份行分窗。
pub(crate) async fn prune_dialogue_samples() -> Result<u64, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    let speaker_days = crate::config::get()
        .memory()
        .speaker_attribution_retention_days();
    dialogue_store::prune(
        pool,
        chrono::Utc::now(),
        DIALOGUE_SAMPLE_RETENTION_DAYS,
        speaker_days,
    )
    .await
    .map_err(|error| error.to_string())
}

/// 按保留期清理请求审计（维护轮调用）。
pub(crate) async fn prune_wire_audits() -> Result<u64, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    wire_audit::prune(pool, chrono::Utc::now(), WIRE_AUDIT_RETENTION_DAYS)
        .await
        .map_err(|error| error.to_string())
}

/// 落一条回合回放（P0）。**best-effort**：失败只返回错误字符串，调用方记一行日志即可，
/// 绝不影响回合本身——回放是旁路采集，聊天不依赖它。
pub(crate) async fn record_turn_replay(
    event_id: yunxi_core::EventId,
    replay: &yunxi_core::TurnReplay,
) -> Result<u64, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    // 第 3 步的 shadow 读数与这一行一起落库：产生在模型后端那一边，
    // 由事件 id 交接过来（见 `decision_shadow_log`）。取不到就是**没有读数**，
    // 不是"没问过"——两列的空值语义在 `replay_store::COLUMN_MIGRATIONS` 里写着。
    let shadow = decision_shadow_log::take(event_id);
    let mut replay = replay.clone();
    if let Some(reason) = crate::media_context::take_gate_reason(event_id) {
        replay.decision_source = Some("understanding_gate".to_owned());
        replay.decision_reason = Some(reason);
    }
    if let Some(trace) = retrieval_audit::take() {
        replay.decision_reason = Some(match replay.decision_reason.take() {
            Some(existing) if !existing.is_empty() => {
                format!("{existing}; retrieval={trace}")
            }
            _ => format!("retrieval={trace}"),
        });
    }
    let group_paused = paused_metrics::take(event_id);
    if !paused_metrics::include_replay_in_metrics(group_paused, replay.delivered) {
        kovi::log::info!(
            "暂停群未投递回合不写入回放指标：event_id={} attention={} chosen={}",
            event_id,
            replay.attention,
            replay.chosen_action,
        );
        return Ok(0);
    }
    replay_store::append(
        pool,
        chrono::Utc::now(),
        &replay,
        shadow,
        Some(event_id.into_uuid()),
    )
    .await
    .map_err(|error| error.to_string())
}

/// 让出去等重投的点名那一轮：不写回放行（它不是"她选择了沉默"，同一个事件号还会
/// 再走一轮、由那一轮落那一行），但这一轮留下的旁路读数要取走，不能漏给别的回合。
pub(crate) fn discard_turn_replay(event_id: yunxi_core::EventId) {
    let _ = decision_shadow_log::take(event_id);
    let _ = crate::media_context::take_gate_reason(event_id);
    let _ = retrieval_audit::take();
    let _ = paused_metrics::take(event_id);
}

/// 按保留期清理回放账本（维护轮调用）。失败返回错误字符串，由调用方决定怎么报。
pub(crate) async fn prune_turn_replays() -> Result<u64, String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    replay_store::prune(pool, chrono::Utc::now(), REPLAY_LOG_RETENTION_DAYS)
        .await
        .map_err(|error| error.to_string())
}

/// 落一轮门禁判定。两个域共用：**一轮一个 `run_id`**。
///
/// **best-effort**：失败只返回错误字符串。门禁判定是旁路，绝不能因为它没写成
/// 而让维护轮失败——那会让"清理没做成"和"判定没写成"混成一件事。
///
/// 返回 `(落库行数, 没通过的判定)`——**带判定与理由**，不只是名字。
/// 红门禁必须进日志：只落库的话没人会去看，而"没人会去看"正是这套门禁要防的失效。
/// 判定带出来是因为 `Fail` 与 `Inconclusive` 要采取的行动完全不同。
async fn record_gate_run(
    verdicts: Vec<(
        yunxi_core::verifier::VerifierSpec,
        yunxi_core::verifier::Verdict,
    )>,
    domain: &str,
) -> Result<(u64, Vec<verifier_store::GateAlert>), String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    if verdicts.is_empty() {
        return Err(format!(
            "{domain} 的验证器注册表是空的：这一轮没有任何门禁判定"
        ));
    }
    verifier_store::append_run(pool, chrono::Utc::now(), uuid::Uuid::new_v4(), &verdicts)
        .await
        .map_err(|error| error.to_string())
}

/// 跑一轮记忆卫生门禁（D1）。维护轮调用。
pub(crate) async fn record_hygiene_verdicts()
-> Result<(u64, Vec<verifier_store::GateAlert>), String> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    let verdicts = hygiene_verifiers::verdicts(pool, chrono::Utc::now()).await;
    record_gate_run(verdicts, "记忆卫生").await
}

/// 跑一轮零提示词闸门（计划 §6 / 第 2 步）。维护轮调用。
///
/// 返回 `(落库行数, 没通过的判定, **退役判定**)`——第三个是**进度**不是判据，
/// 由调用方按 INFO 报出来。它现在是三态（可判退役 / 判不了 / 不在账本），
/// 不再是"没出现的那些"：§9.50 那次假进度就是后者的形状。
pub(crate) async fn record_prompt_verdicts() -> Result<
    (
        u64,
        Vec<verifier_store::GateAlert>,
        Option<prompt_gates::CarrierProgress>,
    ),
    String,
> {
    let Some(pool) = database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_owned());
    };
    let now = chrono::Utc::now();
    let verdicts = prompt_gates::verdicts(pool, now).await;
    // 进度读失败（或窗口内没有请求）不该让判定失败：判据已经拿到了，
    // 缺的只是一个数字。`None` = 这一窗口没有请求，进度无从谈起。
    let progress = prompt_gates::carrier_progress(pool, now)
        .await
        .ok()
        .flatten();
    let (recorded, alerts) = record_gate_run(verdicts, "零提示词").await?;
    Ok((recorded, alerts, progress))
}

/// Remove the canonical Core person and all QQ direct conversations belonging
/// to this user across bot accounts. This complements the legacy subsystem
/// deletions used by `#删除我的数据 确认`.
pub(crate) async fn delete_qq_person_domain_data(self_id: i64, user_id: i64) -> Result<u64> {
    let _route_guard = DELIVERY_ROUTE_LOCK.write().await;
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let external_identity = qq::person(user_id)?;
    let direct_conversation = qq::direct(self_id, user_id)?;
    // 账本条目按 QQ 号原文存（`GagScope::Person(user_id.to_string())`），同样不在这套
    // 外键级联里，必须显式删；同一个人可能换过号，所以别名一起清。
    // **必须在身份行被删掉之前读**：`delete_person_domain_data` 会把映射一并删掉。
    let gag_user_ids = match store.qq_person_domain_targets(user_id).await {
        Ok(targets) if !targets.qq_user_ids.is_empty() => targets.qq_user_ids,
        Ok(_) => vec![user_id],
        Err(error) => {
            warn!("读取 QQ 别名失败，账本只按当前号清理 (用户: {user_id}): {error}");
            vec![user_id]
        }
    };
    // Identity mutations fail closed for the configured owner. The cached
    // mapping may already be stale because another process changed Postgres.
    if crate::config::get().identity().owner_person_id().is_some() {
        cache_owner_route(OwnerQqRoute::Unavailable);
    }
    let deleted = store
        .delete_person_domain_data(&external_identity, &direct_conversation)
        .await
        .map_err(anyhow::Error::from);
    let _ = refresh_owner_route_while_locked().await;
    let deleted = deleted?;
    // 相处结论按"显示名/QQ 的文本"存，不在上面那套外键级联里，必须显式删。
    // 只用无歧义标识（QQ 号 + 外部身份）：显示名会撞名，传进去等于全局删别人的。
    delete_relation_notes_for_person(user_id, external_identity.external_id()).await;
    if let Some(gag_store) = gag_store() {
        delete_gag_entries_for_person(&gag_store, &gag_user_ids, user_id).await;
    }
    Ok(deleted.total())
}

/// 清掉某个人的账本条目（`GagScope::Person` 的 key 就是 QQ 号原文，按号逐个清）。
///
/// 这些行是用户自己口述的约定/芥蒂原文，会被注入回复上下文，所以和相处结论一样属于
/// "必须显式删、不能被外键级联覆盖"的一类。不删的后果不是少一行数据：回执告诉用户
/// "你的可归属数据已删除"，而 `#账本` 里还列着，换个身份映射回来还会继续进上下文。
///
/// 失败只记日志、不阻断擦除主流程，与 `delete_relation_notes_for_person` 同一约定：
/// 擦除本身已经完成，一条附加清理失败不该让用户看到"删除失败"，但必须留下可查的痕迹。
async fn delete_gag_entries_for_person(
    store: &PostgresGagStore,
    user_ids: &[i64],
    user_id: i64,
) -> u64 {
    let mut keys: Vec<String> = user_ids.iter().map(|id| id.to_string()).collect();
    keys.sort();
    keys.dedup();
    let mut deleted = 0_u64;
    for key in keys {
        match store
            .delete_for_scope(gag_store::GagScope::Person(key.clone()))
            .await
        {
            Ok(rows) => deleted = deleted.saturating_add(rows),
            Err(error) => warn!("删除账本条目失败 (scope: {key}): {error}"),
        }
    }
    if deleted > 0 {
        info!("已删除账本条目 {deleted} 条 (用户: {user_id})");
    }
    deleted
}

/// 清掉某个 QQ 用户相关的相处结论（只按 QQ 号原文与外部身份这两个**无歧义**标识）。
///
/// 失败只记日志、不阻断擦除主流程：擦除本身已经完成，一条附加清理失败不该
/// 让用户看到"删除失败"——但必须留下可查的痕迹。
async fn delete_relation_notes_for_person(user_id: i64, external_identity: &str) {
    let Some(store) = relation_note_store() else {
        return;
    };
    let keys = relation_note_erasure_keys(user_id, external_identity);
    match store.delete_targets(&keys).await {
        Ok(deleted) if deleted > 0 => {
            info!("已删除相处结论 {deleted} 条 (用户: {user_id})");
        }
        Ok(_) => {}
        Err(error) => warn!("删除相处结论失败 (用户: {user_id}): {error}"),
    }
}

/// 按人擦除相处结论时用哪些键：**只有无歧义标识**（QQ 号原文与外部身份）。
///
/// 刻意**不**包含昵称/群名片。这张表按文本存、`delete_targets` 又没有作用域谓词，
/// 所以传进去的每一个键都是"全局删"。昵称是有歧义的：把昵称改成另一个成员的名字
/// 再执行 `#删除我的数据`，就会删掉无关群里关于那位真实成员的结论——那是删别人的
/// 数据。一条有歧义的键不足以支撑一次删除，所以宁可少删（模型用昵称写下的结论会
/// 留下，模块文档本来就把"别名覆盖做不到穷尽"列为既定代价），也不误删他人。
///
/// 顺带说明为什么不能用"限定作用域"来折中：结论的 scope 来自反思输入的 `MindScope`
/// （`mind_runtime.rs:2410`），关于某人的结论可以写在**任何**会话作用域里（他在哪个
/// 群说过话，那个群的作用域就可能有），从这个人自己的身份出发枚举不出来；按作用域
/// 限定会把群里的结论漏掉，那是删不干净他自己的数据。
///
/// 群级擦除不受影响：`delete_qq_group_domain_data` 走 `delete_conversations`，本来就
/// 是按会话作用域删的。
fn relation_note_erasure_keys(user_id: i64, external_identity: &str) -> Vec<String> {
    vec![user_id.to_string(), external_identity.to_string()]
}

/// Remove canonical Core group data while pinning in-process delivery routes;
/// the storage transaction also serializes cross-process commits by owner.
///
/// `conversation_ids` 必须由调用方在**删除之前**取好（`group.rs` 用的是
/// `GroupDataErasure::conversation_ids()`，里面的 canonical 群会话来自只查不建的
/// `qq_group_conversation_id`）。这条顺序约束不能省：
///
/// 1. 相处结论按 `conversation:{id}` 作用域存，而紧接着的
///    `store.delete_qq_group_domain_data` 会把该群的 canonical conversation 行**硬删**；
/// 2. 删完之后再"解析"会话 id 会走 `resolve_conversation` 的"缺映射即 INSERT"分支，
///    凭空建出一条全新会话——于是相处结论删的是新作用域（恒 0 行），刚删掉的会话
///    也被重建，还抵消了删除屏障的安全前提（"删掉 canonical conversation 才能让
///    跨进程在途发送的 existence revalidation 失败"）。
///
/// 所以这里不接受"再查一次"：只用调用方传进来的 id，既不解析也不创建。
pub(crate) async fn delete_qq_group_domain_data(
    group_id: i64,
    conversation_ids: &[ConversationId],
) -> Result<u64> {
    let _route_guard = DELIVERY_ROUTE_LOCK.write().await;
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let deleted = store
        .delete_qq_group_domain_data(group_id)
        .await
        .map_err(anyhow::Error::from)?;
    // 群级相处结论按会话作用域存，不在上面那套外键级联里，必须显式删：
    // 否则同一个群被重建、或群号被复用时会继承上一个群的判断。
    if let Some(notes) = relation_note_store()
        && !conversation_ids.is_empty()
    {
        let conversation_ids: Vec<uuid::Uuid> = conversation_ids
            .iter()
            .map(|conversation_id| conversation_id.into_uuid())
            .collect();
        match notes.delete_conversations(&conversation_ids).await {
            Ok(deleted) if deleted > 0 => {
                info!("已删除本群相处结论 {deleted} 条 (群组: {group_id})");
            }
            Ok(_) => {}
            Err(error) => warn!("删除本群相处结论失败 (群组: {group_id}): {error}"),
        }
    }
    Ok(deleted)
}

pub(crate) async fn export_person_json(person_id: uuid::Uuid) -> Result<String> {
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let export = store
        .export_person(yunxi_core::PersonId::from_uuid(person_id))
        .await
        .map_err(anyhow::Error::from)?;
    serde_json::to_string_pretty(&export).context("serialize Yunxi person export")
}

pub(crate) async fn import_person_json(payload: &str) -> Result<uuid::Uuid> {
    let _route_guard = DELIVERY_ROUTE_LOCK.write().await;
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let export: identity_store::PortablePersonExport =
        serde_json::from_str(payload).context("parse Yunxi person export")?;
    let person_id = store
        .import_person(&export)
        .await
        .map_err(anyhow::Error::from)?;
    let _ = refresh_owner_route_while_locked().await;
    Ok(person_id.into_uuid())
}

pub(crate) async fn unlink_external_identity(platform: &str, external_id: &str) -> Result<bool> {
    let _route_guard = DELIVERY_ROUTE_LOCK.write().await;
    let store = IDENTITY_STORE
        .get()
        .context("Yunxi identity store 尚未初始化")?;
    let platform = yunxi_core::PlatformId::new(platform.to_owned())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let external = yunxi_core::ExternalIdentity::new(platform, external_id.to_owned())
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    if crate::config::get().identity().owner_person_id().is_some() {
        cache_owner_route(OwnerQqRoute::Unavailable);
    }
    let unlinked = store
        .unlink_external_identity(&external)
        .await
        .map_err(anyhow::Error::from);
    let _ = refresh_owner_route_while_locked().await;
    let unlinked = unlinked?;
    Ok(unlinked)
}

/// 世界模型那几张表是**跨模块共享**的物理表：`save_world` 会整表 `DELETE` 后
/// 按快照重写，擦除用例会按谓词删行。同一进程里的 DB 用例因此必须串行——否则
/// "整表重写"会把另一个用例刚插入的行擦掉，表现为随机变红（实测：并行跑
/// `world_model` 这个过滤词时，8 次里有 5 次 `deleted` 读到 0）。
///
/// 这个锁是**进程级**的（模块间共享），不是模块内的 `TEST_SERIAL`：DB 用例分布在
/// `world_model_store`、`identity_store` 与这里三个测试模块里，各自加一把锁等于
/// 没加。CI 里每个门禁用例是单独的 `--exact` 调用，所以这个竞态只在本地按过滤词
/// 跑整批时现形——正因为如此它更容易在"本地全绿"里被漏掉。
#[cfg(test)]
pub(crate) fn db_test_serial() -> std::sync::MutexGuard<'static, ()> {
    static DB_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    DB_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 世界模型**内存态**的用例互斥锁。
///
/// # 为什么需要它
///
/// `world_model::record_observation` 被**生产路径**直接调用（记忆创建、工具预期），
/// 而 `world_model_mandatory_tests` 断言的是"reset 之后记一条，全局计数正好是 1"。
/// 这两件事在同一个进程里并行跑就会撞：另一个用例的 `reset_for_tests()` 把它清零，
/// 断言读到 0（或别的用例记的一条让它读到 2）。**单独跑永远绿，整批跑随机红**——
/// 2026-09-20 跑整批时红过一次，单独 `--exact` 跑是绿的。
///
/// 与 [`db_test_serial`] 是同一类东西，分开两把锁是因为它们保护的不是同一份状态。
///
/// # 边界（如实说明）
///
/// 它挡的是**当前**会碰这份全局态的三处用例：本模块的必需性用例、
/// `model::world_commands` 的命令用例、`#[ignore]` 的擦除用例。
/// 新写的用例若走到会记观察的生产路径（`observe_world_fact` /
/// `feed_tool_prediction_errors`），**也必须持有它**——这一点代码强制不了，
/// 只能写在这里。
#[cfg(test)]
pub(crate) fn world_model_test_serial() -> std::sync::MutexGuard<'static, ()> {
    static WORLD_MODEL_TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    WORLD_MODEL_TEST_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod activity_tests {
    use super::ActivitySnapshot;

    /// **"回合在转、她一句没说"必须有自己的结论行。**
    ///
    /// 这是上线后真实出现过的状态：所有计数正常、门禁全绿，而唯一的产出
    /// （语料）是 0。写在日志里的一句话，比让人去比对五个数字有用得多。
    #[test]
    fn a_talking_absence_gets_its_own_headline() {
        let quiet = ActivitySnapshot {
            turns: 31,
            spoke: 0,
            silent: 31,
            samples: 0,
            gates_unavailable: 0,
            ..ActivitySnapshot::default()
        };
        assert!(
            quiet.headline().is_some(),
            "有回合却一次没开口，必须给出一句话结论"
        );

        // 只要开过口，就不该再喊——那句话是给"产出一片空白"准备的。
        let spoke_once = ActivitySnapshot {
            spoke: 1,
            samples: 1,
            ..quiet
        };
        assert!(spoke_once.headline().is_none());

        // 一个回合都没有（刚启动）也不该喊：那不是异常。
        let fresh = ActivitySnapshot::default();
        assert!(fresh.headline().is_none(), "刚起步不是异常状态");
    }

    /// 摘要行要把五个数都写出来，且带上窗口长度——没有窗口的长度数字没有意义。
    #[test]
    fn the_summary_names_every_counter_and_the_window() {
        let snapshot = ActivitySnapshot {
            turns: 12,
            spoke: 3,
            silent: 9,
            samples: 3,
            gates_unavailable: 1,
            ..ActivitySnapshot::default()
        };
        let text = snapshot.describe(7);
        for needle in ["近 7 天", "12", "3", "9", "1"] {
            assert!(text.contains(needle), "摘要里少了 {needle}：{text}");
        }
    }

    /// **冲动处置那一列在这一行里必须真的被读出来，四类分开、分母写清。**
    ///
    /// 这一列此前是"算得出来但零读者"：Core 一直算得出无冲动 / 压住 / 推后 /
    /// 说出口，却没写进任何账本、也没有任何报告看过它。补上读者之后，这一行是
    /// 它唯一的出口——**只写不读等于没写**，所以渲染本身也要有网：
    /// 四类不许合并（`silenced` 与 `waited` 在外人看来都是"没说话"，
    /// 成因不同正是这一列存在的理由），"没有读数"那格不许省（它是分母的边界）。
    #[test]
    fn the_summary_reads_every_impulse_disposition_separately() {
        let snapshot = ActivitySnapshot {
            turns: 946,
            spoke: 12,
            silent: 300,
            no_impulse: 120,
            silenced: 40,
            waited: 23,
            spoken: 12,
            disposition_absent: 751,
            ..ActivitySnapshot::default()
        };
        let text = snapshot.describe(7);
        assert!(
            text.contains("冲动处置") && text.contains("没冲动 120"),
            "四分类要出现在这一行里：{text}"
        );
        for needle in ["压住 40", "推后 23", "说出口 12", "另有 751 轮没走到闸门"] {
            assert!(text.contains(needle), "摘要里少了 {needle}：{text}");
        }
        // **分母要写出来**：四类加起来是走到闸门的轮数，不是全部回合。
        // 少了这一句，946 与 195 两个数字并排会出现"数据丢了"的错觉。
        assert!(
            text.contains("走到表达闸门的 195 轮"),
            "四分类的分母要写清：{text}"
        );
    }

    /// **读数真的来自账本**（真库）：四种拼写各数各的，`NULL` 单独数。
    ///
    /// 上一条钉的是渲染，这一条钉的是 SQL——把这四个 `expression_disposition = '…'`
    /// 换成任何别的列（或把 `IS NULL` 那一格去掉），数字就会错，而**错的方式是
    /// 静默的**：那一行照样打出来，只是答不上"她为什么没说话"。
    ///
    /// 走的是生产那一条路：`replay_store::append` 落库（绑参，不是拼字面量），
    /// 再由 `activity_snapshot_of` 读回来。判据全部写成**增量**——这个库是共享的，
    /// 别的用例的行也在同一个窗口里，绝对值不可比。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_disposition_reading_counts_the_ledger_by_spelling() {
        use super::{
            activity_snapshot_of, db_test_serial, dialogue_store, replay_store, verifier_store,
        };
        use chrono::Utc;
        use sqlx_core::query::query;
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::{
            DETERMINISTIC_PROPENSITY, ImpulseDisposition, REPLAY_POLICY_VERSION, TurnReplay,
        };

        // 与其它真库用例共用同一把进程级锁：这一条读的是**全表窗口**，
        // 而别的用例正在往同一张表里写。
        let _serial = db_test_serial();
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                // **三张表都要自己建**：这一条读的是整份近况（回合 / 语料 / 门禁），
                // 而 CI 与本机那套都用干净库、逐条 `--exact` 跑——指望"前面某条用例
                // 已经建过表"就是 AGENTS §1.0 记的那个「本地绿、CI 红」的形状
                // （2026-09-25 实测：干净库上先红在
                // `relation "yunxi_dialogue_samples" does not exist`）。
                replay_store::initialize_schema(&pool)
                    .await
                    .expect("should initialize replays");
                dialogue_store::initialize_schema(&pool)
                    .await
                    .expect("should initialize dialogue samples");
                verifier_store::initialize_schema(&pool)
                    .await
                    .expect("should initialize verifier verdicts");

                let now = Utc::now();
                let before = activity_snapshot_of(&pool, now, 7)
                    .await
                    .expect("read before");

                // 五种落法：四类读数 + **一条没有读数**（`None` ⇒ NULL）。
                //
                // **每类的条数刻意各不相同**（2/3/5/7/1）：各写一条的话，
                // 把某一档的过滤条件改到另一档上，两边的增量都还是 1，这条用例
                // 照样绿——变异验证实测抓到过这个形状（2026-09-25，m6）。
                // 条数不同，串档才会露出数字不对。
                let tag = format!(
                    "{REPLAY_POLICY_VERSION}+activity-{}",
                    uuid::Uuid::new_v4().simple()
                );
                let cases = [
                    ("none", None, 2),
                    ("no-impulse", Some(ImpulseDisposition::NoImpulse), 3),
                    ("silenced", Some(ImpulseDisposition::Silenced), 5),
                    ("waited", Some(ImpulseDisposition::Waited), 7),
                    ("spoken", Some(ImpulseDisposition::Spoken), 11),
                ];
                let mut seeded = 0;
                for (suffix, disposition, count) in cases {
                    for index in 0..count {
                        let replay = TurnReplay {
                            policy_version: format!("{tag}-{suffix}-{index}"),
                            propensity: DETERMINISTIC_PROPENSITY,
                            action_set: vec!["silent".to_owned()],
                            // **不用 'speak'**：这张表在共享库里，而语料门禁会数
                            // "窗口里有 speak 回合却没有语料"。这一条与语料无关。
                            chosen_action: "silent".to_owned(),
                            event_type: "message_received".to_owned(),
                            scope_kind: "conversation".to_owned(),
                            priority: "normal".to_owned(),
                            attention: "attend".to_owned(),
                            attention_reason: "addressed_to_agent".to_owned(),
                            salience: 70,
                            state_delta: String::new(),
                            delivered: false,
                            action_results: 0,
                            decision_source: None,
                            decision_reason: None,
                            hour_of_day: None,
                            pre_decision: None,
                            expression_disposition: disposition,
                        };
                        assert_eq!(
                            replay_store::append(&pool, now, &replay, None, None)
                                .await
                                .expect("append"),
                            1
                        );
                        seeded += 1;
                    }
                }

                let after = activity_snapshot_of(&pool, now, 7)
                    .await
                    .expect("read after");
                assert_eq!(after.turns - before.turns, seeded, "每一行都落在窗口里");
                assert_eq!(after.no_impulse - before.no_impulse, 3, "没冲动那一格");
                assert_eq!(after.silenced - before.silenced, 5, "压住那一格");
                assert_eq!(after.waited - before.waited, 7, "推后那一格");
                assert_eq!(after.spoken - before.spoken, 11, "说出口那一格");
                assert_eq!(
                    after.disposition_absent - before.disposition_absent,
                    2,
                    "没走到闸门的那一轮必须落进「没有读数」，不能算进任何一类"
                );

                // 读数要真的走到人读的那一行上（数字对不对与打不打得出来是两件事）。
                let text = after.describe(7);
                assert!(text.contains("冲动处置"), "{text}");

                // **用完就删**（与 `replay_store` 那条同一条纪律）：这一行会一直
                // 留在共享库里，落在别的用例的窗口里。
                query("DELETE FROM yunxi_turn_replays WHERE policy_version LIKE $1")
                    .bind(format!("{tag}-%"))
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ExecutiveSaveState, bootstrap_relation_from_chat, evidence_provenance_line,
        evidence_provenance_log_line, finish_executive_erasure_state, mind_candidates_look_empty,
    };
    use yunxi_core::PersonId;

    /// **证据对账那一行要能读出"模型有没有在用记忆"。**
    ///
    /// 这是给人看的最后一步：数算对了但渲染成一句读不出结论的话，等于没做。
    #[test]
    fn the_provenance_line_reports_the_effective_memory_hit_rate() {
        let summary = yunxi_core::BeliefEvidenceSummary {
            beliefs: 2,
            evidence: 3,
            memories: 2,
            events: 1,
            beliefs_citing_memories: 1,
            by_tier: [0, 2, 0, 1, 0, 0],
            ..yunxi_core::BeliefEvidenceSummary::default()
        };
        let line = evidence_provenance_line(summary);
        assert!(line.contains("记忆命中 50%"), "要报出有效命中率：{line}");
        assert!(
            line.contains("1/2 条有证据的立场凭记忆"),
            "分子分母要写清：{line}"
        );
        assert!(line.contains("记忆 2"), "指向分布要有记忆一项：{line}");
        assert!(line.contains("用户明说 2"), "档位要用人话标出来：{line}");

        // 没有分母时说"还没有"，而不是报 0%——后者会被读成"模型完全没用过"。
        let empty = evidence_provenance_line(yunxi_core::BeliefEvidenceSummary::default());
        assert!(empty.contains("还没有任何一条立场带证据"), "{empty}");
    }

    /// **日志那一行必须是单行，且与 `#立场` 是同一份口径。**
    ///
    /// 多行会在一行一条的日志里断成几截、没法 grep；口径分头写则迟早分叉——两处
    /// 各写一份正是这个仓库反复踩的那类坑。
    #[test]
    fn the_provenance_log_line_is_one_line_with_the_same_numbers() {
        let summary = yunxi_core::BeliefEvidenceSummary {
            beliefs: 2,
            evidence: 3,
            memories: 2,
            events: 1,
            beliefs_citing_memories: 1,
            by_tier: [0, 2, 0, 1, 0, 0],
            ..yunxi_core::BeliefEvidenceSummary::default()
        };
        let line = evidence_provenance_log_line(summary);
        assert!(!line.contains('\n'), "日志行不能带换行：{line}");
        assert!(line.contains("记忆命中 50%"), "{line}");
        assert!(line.contains("用户明说 2"), "{line}");
        assert!(line.contains("共 3 条"), "{line}");

        // 与 `#立场` 那份同源：关键数字必须一致。
        let multi = evidence_provenance_line(summary);
        for fact in ["记忆命中 50%", "用户明说 2", "共 3 条"] {
            assert!(multi.contains(fact), "两份排版对不上（{fact}）：{multi}");
        }
    }

    /// **种子看法不得把"候选表为空"这个探测器关掉。**
    ///
    /// 判据一旦退回 `beliefs == 0`，第一次启动播种之后它就永远为假——探测器静默失效，
    /// 而它存在的理由正是"生产者掉线时没人发现"。所以这里把四种组合都钉住。
    #[test]
    fn seeded_beliefs_do_not_silence_the_empty_candidate_warning() {
        // 只有种子：仍然算空，警告必须继续响。
        assert!(mind_candidates_look_empty(5, 5, 0));
        // 一条学来的：不算空。
        assert!(!mind_candidates_look_empty(6, 5, 0));
        // 种子还没补上、也没有学来的（库里真空）。
        assert!(mind_candidates_look_empty(0, 5, 0));
        // 看法全是种子，但偏好有内容：候选表不空。
        assert!(!mind_candidates_look_empty(5, 5, 3));
        // 种子被淘汰掉几条、剩下的全是种子：仍是空。
        assert!(mind_candidates_look_empty(3, 3, 0));
    }

    #[test]
    fn chat_bootstrap_never_invents_relation_tension() {
        // 建档不许凭空造出张力。这条不变量是有代价的：静默门控拿 0.6 当阈值，
        // 初值一旦给出张力，等于"新人第一条 @ 她的话就不回"（2026-09-14 线上事故）。
        for count in [0_u32, 1, 20, 100, 10_000] {
            let relation = bootstrap_relation_from_chat(PersonId::new(), count);
            assert_eq!(relation.tension, 0.0, "互动 {count} 次不该建出张力");
        }
    }

    #[test]
    fn chat_bootstrap_carries_familiarity_but_never_invents_dislike() {
        // 熟悉度是唯一从事实（聊过多少轮）来的维度，且始终非负、有上界。
        let stranger = bootstrap_relation_from_chat(PersonId::new(), 0);
        let acquainted = bootstrap_relation_from_chat(PersonId::new(), 20);
        let intimate = bootstrap_relation_from_chat(PersonId::new(), 10_000);
        assert_eq!(stranger.familiarity, 0.0);
        assert!(acquainted.familiarity > 0.0 && acquainted.familiarity < intimate.familiarity);
        assert_eq!(intimate.familiarity, 1.0, "100 轮以上就封顶");

        // 好感/信任/舒适一律中性起步：好感接进语气档与未点名放行之后，负初值等于
        // "每个新认识的人一建档就是她不喜欢的人"。
        for count in [0_u32, 1, 500] {
            let relation = bootstrap_relation_from_chat(PersonId::new(), count);
            assert_eq!(relation.affinity, 0.0, "建档不许造出负好感");
            assert_eq!(relation.trust, 0.0);
            assert_eq!(relation.comfort, 0.0);
        }
    }

    #[test]
    fn successful_global_erasure_keeps_post_clear_requests_dirty() {
        let mut state = ExecutiveSaveState {
            dirty: true,
            requested_version: 12,
            erasure_epoch: 1,
            erasure_blocked: true,
            erasure_start_version: 10,
        };

        assert!(finish_executive_erasure_state(&mut state, 14, Some(13)));
        assert!(!state.erasure_blocked);
        assert!(state.dirty);
        assert_eq!(state.requested_version, 14);
        assert_eq!(state.erasure_start_version, 0);
    }

    #[test]
    fn successful_scoped_erasure_drops_only_pre_barrier_state() {
        let mut state = ExecutiveSaveState {
            dirty: false,
            requested_version: 9,
            erasure_epoch: 1,
            erasure_blocked: true,
            erasure_start_version: 9,
        };

        assert!(!finish_executive_erasure_state(&mut state, 9, None));
        assert!(!state.erasure_blocked);
        assert!(!state.dirty);
        assert_eq!(state.requested_version, 0);
    }

    #[test]
    fn request_recorded_while_blocked_is_not_lost_when_version_is_unchanged() {
        let mut state = ExecutiveSaveState {
            dirty: true,
            requested_version: 9,
            erasure_epoch: 1,
            erasure_blocked: true,
            erasure_start_version: 9,
        };

        assert!(finish_executive_erasure_state(&mut state, 9, None));
        assert!(state.dirty);
        assert_eq!(state.requested_version, 9);
    }
}

#[cfg(test)]
mod erasure_tests {
    use super::{delete_gag_entries_for_person, relation_note_erasure_keys};
    use crate::yunxi::identity_store::PostgresIdentityStore;
    use sqlx_postgres::PgPool;
    use std::sync::Arc;

    /// 擦除会一路删到 memories / open-loops / goals / affect / relations / 世界模型，
    /// 测试库必须先把这些 schema 建齐。缺任何一张表都会在真正要验的那一步之前先报
    /// 42P01，让用例以错误的理由变红（这个坑踩过一次）。
    /// **擦除要用到的全部 schema，只有这一份清单。**
    ///
    /// `pub(crate)` 是给 `identity_store` 的用例用的：那边原本自己列了一份
    /// （delivery ledger / open-loop / goal / affect / relation），2026-09-22
    /// 加了"按作用域删对话语料"之后**只更新了这一份**，于是干净库上那 7 条用例
    /// 全部报 `42P01: relation "yunxi_dialogue_samples" does not exist`
    /// ——本地开发库早就有那张表，所以本地始终是绿的（同一个坑 2026-09-16 在
    /// delivery ledger 上踩过一次，那次也是"本地早建过"）。
    /// 清单写两份必然漂开；要让第二份不存在，而不是"记得同时改两处"。
    pub(crate) async fn initialize_erasure_schemas(pool: &PgPool) -> Arc<PostgresIdentityStore> {
        let store = Arc::new(PostgresIdentityStore::new(pool.clone()));
        store
            .initialize_schema()
            .await
            .expect("应初始化身份 schema");
        crate::yunxi::memory_store::PostgresMemoryStore::new(Arc::clone(&store), pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 memory schema");
        crate::yunxi::delivery_ledger::PostgresDeliveryLedger::new(pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 delivery ledger schema");
        crate::yunxi::open_loop_store::PostgresOpenLoopStore::new(pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 open-loop schema");
        crate::yunxi::goal_store::PostgresGoalStore::new(pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 goal schema");
        crate::yunxi::affect_store::PostgresAffectStore::new(pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 affect schema");
        crate::yunxi::relation_store::PostgresRelationStore::new(pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 relation schema");
        // 擦除会按作用域删两张**带正文、没有外键级联**的表：痕迹与对话语料。
        // 缺任何一张都会让用例在真正要验的那一步之前先报 42P01（坑见上面的注释）。
        crate::yunxi::memory_trace_store::PostgresMemoryTraceStore::new(pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 memory trace schema");
        crate::yunxi::dialogue_store::initialize_schema(pool)
            .await
            .expect("应初始化 dialogue sample schema");
        crate::yunxi::behavioral_store::PostgresBehavioralStore::new(pool.clone())
            .initialize_schema()
            .await
            .expect("应初始化 behavioral schema");
        store
    }

    /// 造一个"有待删数据"的人：身份 + 私聊会话 + 一条属于他的记忆，并返回句柄。
    async fn seed_person_with_memory(
        pool: &PgPool,
        store: &Arc<PostgresIdentityStore>,
    ) -> (
        yunxi_core::ExternalIdentity,
        yunxi_core::ExternalConversation,
        uuid::Uuid,
    ) {
        use sqlx_core::query::query;

        let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
        let user_id = 1_000_000_000_000_i64 + suffix;
        let identity = super::qq::person(user_id).expect("valid identity");
        let direct = super::qq::direct(9_000_000_000_000_i64 + suffix, user_id)
            .expect("valid direct conversation");
        let person_id = store
            .resolve_identity(&identity)
            .await
            .expect("identity should resolve");
        store
            .resolve_direct_for_person(person_id, &direct)
            .await
            .expect("direct conversation should resolve");
        let person_uuid = person_id.into_uuid();
        query(
            "INSERT INTO yunxi_memories
                (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
             VALUES ($1, 'person', $2, 'fact', 'deletion test', 50, '[]', NOW())",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(person_uuid)
        .execute(pool)
        .await
        .expect("应创建测试记忆");
        (identity, direct, person_uuid)
    }

    /// 账本条目按 QQ 号原文存、也被注入回复上下文，所以必须显式删干净：不只是
    /// 当前号，同一个人换过的号（别名）也要清；同时不能碰到别人的条目。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn person_erasure_purges_the_gag_ledger_for_every_alias() {
        use crate::yunxi::gag_store::{GagKind, GagScope, PostgresGagStore};
        use sqlx_postgres::PgPoolOptions;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store =
                    PostgresGagStore::new(pool.clone(), crate::config::get().gag_ledger().clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化账本 schema");

                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                let primary = 1_000_000_000_000_i64 + suffix;
                let alias = 1_500_000_000_000_i64 + suffix;
                let stranger = 2_000_000_000_000_i64 + suffix;
                for (scope_id, text) in [
                    (primary, "答应过要早睡"),
                    (alias, "换号之前答应的事"),
                    (stranger, "别人的约定"),
                ] {
                    store
                        .add(
                            GagScope::Person(scope_id.to_string()),
                            GagKind::Promise,
                            text,
                            60,
                        )
                        .await
                        .expect("应写入账本条目");
                }

                let deleted =
                    delete_gag_entries_for_person(&store, &[primary, alias], primary).await;
                assert_eq!(deleted, 2, "当前号与别名都该被清掉");
                assert!(
                    store
                        .list_open(GagScope::Person(primary.to_string()), 5)
                        .await
                        .expect("应可读回")
                        .is_empty()
                );
                assert!(
                    store
                        .list_open(GagScope::Person(alias.to_string()), 5)
                        .await
                        .expect("应可读回")
                        .is_empty()
                );
                assert_eq!(
                    store
                        .list_open(GagScope::Person(stranger.to_string()), 5)
                        .await
                        .expect("应可读回")
                        .len(),
                    1,
                    "不能顺手删掉别人的账本"
                );
            });
    }

    /// 「数一数 → 删最旧 → 插入」必须在同一事务里、按作用域串行：否则同一用户
    /// 并发写两条时都读到"还没满"，双双跳过删除，条数突破上限；而被撑大的 open
    /// 集合不会自愈（`list_open` 按 created_at 取前 N，超出的老条目会长期把新条目
    /// 挤在 LIMIT 之外）。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn gag_capacity_holds_under_concurrent_writes() {
        use crate::yunxi::gag_store::{GagKind, GagScope, PostgresGagStore};
        use sqlx_postgres::PgPoolOptions;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                // 上限压到 1：两次**并发**写入只有一条能留下，多出来的必须被删掉。
                let config = crate::config::get()
                    .gag_ledger()
                    .clone()
                    .with_scope_capacity(1);
                let store = PostgresGagStore::new(pool.clone(), config);
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化账本 schema");

                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                let scope = format!("{}", 4_000_000_000_000_i64 + suffix);
                let person = || GagScope::Person(scope.clone());
                let (first, second) = kovi::tokio::join!(
                    store.add(person(), GagKind::Promise, "第一条", 60),
                    store.add(person(), GagKind::Promise, "第二条", 60),
                );
                first.expect("第一条应写入");
                second.expect("第二条应写入");
                let open = store.list_open(person(), 10).await.expect("应能读回");
                assert_eq!(
                    open.len(),
                    1,
                    "上限是 1 时并发写入也只能留下一条：数数/删除/插入必须在同一事务里串行"
                );
            });
    }

    /// 短 id 前缀查找走的是 UUID 范围比较（`id >= lower AND id < upper`），不是
    /// `CAST(id AS TEXT) LIKE`：后者既用不上主键索引，又会让输入里的 `_`/`%` 变成
    /// 通配符——一次"前缀歧义"会被报成"没找到这条账"。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn gag_prefix_lookup_uses_a_uuid_range_and_rejects_wildcards() {
        use crate::yunxi::gag_store::{GagKind, GagScope, PostgresGagStore};
        use sqlx_postgres::PgPoolOptions;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store =
                    PostgresGagStore::new(pool.clone(), crate::config::get().gag_ledger().clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化账本 schema");

                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                let scope = GagScope::Person(format!("{}", 3_000_000_000_000_i64 + suffix));
                let first = store
                    .add(scope.clone(), GagKind::Promise, "答应过要早睡", 60)
                    .await
                    .expect("应写入第一条");
                store
                    .add(scope.clone(), GagKind::Promise, "答应过要带伞", 60)
                    .await
                    .expect("应写入第二条");

                let prefix = &first.to_string()[..8];
                assert_eq!(
                    store
                        .fulfill_by_prefix(prefix)
                        .await
                        .expect("前缀查找应成功"),
                    Some(first),
                    "八位前缀应当唯一命中，并且真的把它标成已了结"
                );
                // 已经了结的条目不再被前缀命中。
                assert_eq!(
                    store
                        .fulfill_by_prefix(prefix)
                        .await
                        .expect("前缀查找应成功"),
                    None,
                    "已了结的条目不参与前缀匹配"
                );
                // 通配符不是十六进制，按"没找到"处理，而不是匹配到一堆行。
                assert_eq!(
                    store.fulfill_by_prefix("_").await.expect("前缀查找应成功"),
                    None
                );
                assert_eq!(
                    store.fulfill_by_prefix("%").await.expect("前缀查找应成功"),
                    None
                );
            });
    }

    async fn person_memory_rows(pool: &PgPool, person: uuid::Uuid) -> i64 {
        sqlx_core::query_scalar::query_scalar(
            "SELECT COUNT(*) FROM yunxi_memories \
             WHERE scope_kind = 'person' AND scope_id = $1",
        )
        .bind(person)
        .fetch_one(pool)
        .await
        .expect("应统计记忆行")
    }

    /// 昵称撞名不得误删他人：某人把昵称改成另一个成员的名字，再执行 `#删除我的数据`，
    /// 无关群里关于那位真实成员的相处结论必须原样留着。
    ///
    /// 这张表按文本存、`delete_targets` 又没有作用域谓词，所以"把昵称也传进去"就等于
    /// 全局删——这条测试同时钉住"按人的擦除只用无歧义标识"这个决定。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn erasure_never_deletes_another_persons_relation_notes_by_nickname() {
        use crate::yunxi::relation_note_store::{PostgresRelationNoteStore, RelationNoteDraft};
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::EventId;
        use yunxi_core::mind::MindScope;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = PostgresRelationNoteStore::new(pool.clone());
                store
                    .initialize_schema()
                    .await
                    .expect("应初始化相处结论 schema");

                let now = chrono::Utc::now();
                let scope = MindScope::Conversation {
                    conversation_id: yunxi_core::ConversationId::new(),
                };
                // 每次用不同的标签：这张表是持久库，写死"小明"会让第二次跑断言
                // 到上一次留下的行（本地连跑两次就会红）。仓库里其他 PG 用例同样
                // 用随机后缀。
                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                // 请求者把昵称改成了别人的名字；真正属于他的行是按 QQ 号存的。
                let victim_label = format!("撞名对象{suffix}");
                let requester_label = format!("1000000000{suffix:03}");
                for (target, note) in [
                    (victim_label.as_str(), "他其实只是着急"),
                    (requester_label.as_str(), "他答应过要早睡"),
                ] {
                    let draft =
                        RelationNoteDraft::new(scope, target, note, 100, Some(EventId::new()), now)
                            .expect("测试用的相处结论应当有效");
                    store.upsert_notes(&[draft]).await.expect("应写入相处结论");
                }

                let keys = relation_note_erasure_keys(1_000_000_000_123, &requester_label);
                let deleted = store.delete_targets(&keys).await.expect("应删除");
                assert_eq!(deleted, 1, "只该删掉按 QQ 号存的那一条");

                let remaining = |target: String| {
                    let pool = pool.clone();
                    async move {
                        sqlx_core::query_scalar::query_scalar::<_, i64>(
                            "SELECT COUNT(*) FROM yunxi_relation_notes WHERE target_key = $1",
                        )
                        .bind(target)
                        .fetch_one(&pool)
                        .await
                        .expect("应统计相处结论")
                    }
                };
                assert_eq!(
                    remaining(requester_label.clone()).await,
                    0,
                    "按 QQ 号存的自己的结论应当删掉"
                );
                assert_eq!(
                    remaining(victim_label.clone()).await,
                    1,
                    "撞名不得删掉他人（真实那位同名成员）的结论"
                );
            });
    }

    /// 按人擦除相处结论只用**无歧义**标识。
    ///
    /// 这张表按文本存、`delete_targets` 没有作用域谓词，所以传进去的每个键都是全局删。
    /// 昵称有歧义（谁都能把昵称改成别人的名字），一旦传进去就会删掉无关群里关于那位
    /// 真实成员的结论——删别人的数据。宁可少删，也不误删他人。
    #[test]
    fn person_erasure_only_uses_unambiguous_relation_note_keys() {
        let keys = relation_note_erasure_keys(2515950976, "2515950976");
        assert!(keys.contains(&"2515950976".to_string()));
        assert_eq!(keys.len(), 2);

        // 关键断言：昵称**不在**键里。回归到"把显示名也传进去"会让这条失败。
        let nickname: &str = "白浅";
        assert!(
            !keys.contains(&nickname.to_string()),
            "昵称是歧义键，不能参与全局删除"
        );

        // 外站身份照旧参与（它同样唯一指向一个人）。
        let cross_platform = relation_note_erasure_keys(42, "matrix:@someone:example.org");
        assert!(cross_platform.contains(&"matrix:@someone:example.org".to_string()));
    }

    /// 数据擦除的端到端不变量：擦除之后，**下一次持久化**不能把被删的人写回来。
    ///
    /// 走的是生产路径：内存里记录观察 → `persist_if_dirty()` 落盘 → 真正的
    /// `delete_person_domain_data` → 再一次 `persist_if_dirty()`。持久化是"按内存
    /// 快照整表重写"，所以只要擦除没有让内存态重新对齐，第二次持久化就会把行写回。
    /// 这就是 `purge_world_model_domain` 必须在提交后调 `restore_from_store()` 的原因。
    ///
    /// 用 `--ignored --exact` 单进程单用例跑：它会临时替换全局配置（world_model 打开）
    /// 并占用 `WORLD_MODEL_STORE`，结尾会把原配置装回去。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn erasure_then_persist_does_not_resurrect_the_deleted_person() {
        let _guard = crate::yunxi::db_test_serial();
        // 它 reset 并写这份全局态，所以也归世界模型那把锁管。
        let _world_serial = crate::yunxi::world_model_test_serial();
        use crate::yunxi::world_model_store::PostgresWorldModelStore;
        use sqlx_postgres::PgPoolOptions;
        use std::sync::Arc;
        use yunxi_core::world_model::{ObservationKind, ObservationSource, WorldScope};

        let previous_config = crate::config::get();
        let world_config = crate::config::validate_candidate("[world_model]\npersist = true\n")
            .expect("候选配置应合法");
        let _serial = crate::config::config_test_lock();
        crate::config::install(world_config).expect("应安装测试配置");
        super::world_model::reset_for_tests();

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;

                let world_store = Arc::new(PostgresWorldModelStore::new(pool.clone()));
                world_store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");
                let _ = super::WORLD_MODEL_STORE.set(Arc::clone(&world_store));

                let (identity, direct, person_uuid) = seed_person_with_memory(&pool, &store).await;

                // 内存里记一条这个人的观察，并落盘。
                super::world_model::record_observation(
                    WorldScope::Person {
                        person_id: yunxi_core::PersonId::from_uuid(person_uuid),
                    },
                    ObservationKind::MessageReceived,
                    ObservationSource::DirectUserStatement,
                    "私聊里说过的内容",
                    None,
                );
                super::world_model::persist_if_dirty().await;
                assert_eq!(world_observation_rows(&pool, person_uuid).await, 1);

                store
                    .delete_person_domain_data(&identity, &direct)
                    .await
                    .expect("擦除应成功");

                // 擦除之后世界里只要再有**任何**活动，脏标记就会被重新置起来，下一次
                // tick 就是"按内存快照整表重写"。被删的人不能借这次重写回来。
                // （少了这一步，第二次 persist 会因为脏标记是 false 而直接返回，
                // 用例就会以错误的理由变绿——这个坑踩过一次。）
                super::world_model::record_observation(
                    WorldScope::Global,
                    ObservationKind::SystemState,
                    ObservationSource::SystemState,
                    "擦除之后别的世界活动",
                    None,
                );
                super::world_model::persist_if_dirty().await;
                assert_eq!(
                    world_observation_rows(&pool, person_uuid).await,
                    0,
                    "擦除之后的下一次持久化不能把被删的人写回来"
                );
            });

        super::world_model::reset_for_tests();
        crate::config::install(previous_config).expect("应还原配置");
    }

    async fn world_observation_rows(pool: &sqlx_postgres::PgPool, person: uuid::Uuid) -> i64 {
        sqlx_core::query_scalar::query_scalar(
            "SELECT COUNT(*) FROM yunxi_world_observations \
             WHERE scope_kind = 'person' AND scope_id = $1",
        )
        .bind(person)
        .fetch_one(pool)
        .await
        .expect("应统计世界模型观察行")
    }

    /// `delete_person_domain_data` 把世界模型那段写成"尽力而为"：
    /// `if world_model_store().is_some() && let Ok(rows) = delete_person_domain_rows(...)`。
    /// 注释说"世界模型失败不能拖垮擦除"，但 PostgreSQL 里任何语句失败都会中止
    /// **整个**事务，后续语句一律 25P02；而 sqlx 的 `commit()` 只是发一条 COMMIT，
    /// 在已中止的事务上等价于回滚，却照样返回 `Ok`。也就是说这个 `let Ok(..)` 恰好
    /// 做不到它想做的事：它会让这次擦除的其余部分一起静默失效。
    ///
    /// 这条测试让世界模型那条 DELETE 真的失败（把它依赖的表删掉），然后断言这个人
    /// 真正该被删掉的记忆仍然被删掉了。
    ///
    /// 它需要 `WORLD_MODEL_STORE` 落在本进程里，因此和 CI 一样按 `--ignored --exact`
    /// 单进程单用例跑；结尾会把 world 表建回来，失败路径也不留残缺 schema。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn world_store_failure_must_not_take_the_person_erasure_down_with_it() {
        let _guard = crate::yunxi::db_test_serial();
        use crate::yunxi::world_model_store::PostgresWorldModelStore;
        use sqlx_postgres::PgPoolOptions;
        use std::sync::Arc;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;

                let world_store = Arc::new(PostgresWorldModelStore::new(pool.clone()));
                world_store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");
                // 让生产代码里那条 `world_model_store().is_some()` 分支成立。
                let _ = super::WORLD_MODEL_STORE.set(Arc::clone(&world_store));

                let (identity, direct, person_uuid) = seed_person_with_memory(&pool, &store).await;

                // 故障注入：世界模型那条 DELETE 必然失败（表不存在）。
                sqlx_core::query::query("DROP TABLE yunxi_world_observations")
                    .execute(&pool)
                    .await
                    .expect("应删表以注入失败");

                let result = store.delete_person_domain_data(&identity, &direct).await;

                let remaining = person_memory_rows(&pool, person_uuid).await;
                // 把表建回来，免得污染的库影响后续用例。
                world_store
                    .initialize_schema()
                    .await
                    .expect("应重建 world schema");
                assert!(
                    result.is_ok(),
                    "身份数据已经删掉了，世界模型失败不该让整次擦除报失败：{result:?}"
                );
                assert_eq!(
                    remaining, 0,
                    "世界模型删失败不该把整次擦除带走（本次调用返回：{result:?}）"
                );
            });
    }

    async fn insert_world_observation(
        pool: &PgPool,
        scope_kind: &str,
        scope_id: uuid::Uuid,
        content: &str,
    ) {
        sqlx_core::query::query(
            "INSERT INTO yunxi_world_observations
                (id, source_event_id, scope_kind, scope_id, kind, source,
                 content, facet, confidence, observed_at, expires_at, version)
             VALUES ($1, $2, $3, $4, 'messagereceived', 'directuserstatement',
                     $5, NULL, 0.8, NOW(), NULL, 1)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(uuid::Uuid::new_v4())
        .bind(scope_kind)
        .bind(scope_id)
        .bind(content)
        .execute(pool)
        .await
        .expect("应写入世界模型观察");
    }

    async fn world_observation_rows_for_scopes(pool: &PgPool, scope_ids: &[uuid::Uuid]) -> i64 {
        sqlx_core::query_scalar::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM yunxi_world_observations WHERE scope_id = ANY($1::uuid[])",
        )
        .bind(scope_ids)
        .fetch_one(pool)
        .await
        .expect("应统计世界模型观察行")
    }

    /// 世界模型**写入**用的是可由 QQ 号确定性重算的影子作用域 id
    /// （`ShadowScope` 的 UUIDv5），而擦除曾把它们换成规范化的 `yunxi_persons.id` /
    /// `yunxi_conversations.id`（随机 v4）——两组 id 永不相交，`rows_affected` 恒为 0，
    /// 而 `PersonDomainDeletion::total()` 还吞掉了 `world_model`，回执照样报成功（评审 K2）。
    ///
    /// 这条按生产写入的形状造数据（影子 person + 影子 direct 会话 + 一条按规范化 id
    /// 写的行），断言三处都被删：规范化 id 与影子 id 必须**都**在谓词里。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn person_erasure_purges_world_model_rows_written_under_shadow_scope_ids() {
        let _guard = super::db_test_serial();
        use crate::yunxi::world_model::ShadowScope;
        use crate::yunxi::world_model_store::PostgresWorldModelStore;
        use sqlx_postgres::PgPoolOptions;
        use std::sync::Arc;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;

                let world_store = Arc::new(PostgresWorldModelStore::new(pool.clone()));
                world_store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");
                let _ = super::WORLD_MODEL_STORE.set(Arc::clone(&world_store));

                let (identity, direct, person_uuid) = seed_person_with_memory(&pool, &store).await;
                let user_id: i64 = identity
                    .external_id()
                    .parse()
                    .expect("QQ external_id 是数字 QQ 号");
                let shadow_person = ShadowScope::Person(user_id).person_id().into_uuid();
                let shadow_direct = ShadowScope::Direct(user_id).conversation_id().into_uuid();

                // 生产写入（`model/private.rs`）：影子 person + 影子 direct 会话。
                insert_world_observation(&pool, "person", shadow_person, "私聊里说过的原话").await;
                insert_world_observation(&pool, "conversation", shadow_direct, "私聊里的另一条")
                    .await;
                // 历史上按规范化 person 作用域写的行也必须一起删（回归：只改影子一侧）。
                insert_world_observation(&pool, "person", person_uuid, "按规范化 id 写的行").await;
                let scopes = [shadow_person, shadow_direct, person_uuid];
                assert_eq!(world_observation_rows_for_scopes(&pool, &scopes).await, 3);

                let deleted = store
                    .delete_person_domain_data(&identity, &direct)
                    .await
                    .expect("擦除应成功");

                assert_eq!(
                    world_observation_rows_for_scopes(&pool, &scopes).await,
                    0,
                    "擦除必须同时命中规范化和影子作用域；只按规范化 id 删会一条都删不到"
                );
                assert!(
                    deleted.world_model >= 3,
                    "回执要计入世界模型删除行数（实际 {}）",
                    deleted.world_model
                );
            });
    }

    /// **对话语料必须与记忆同批擦掉，而且不许碰到别人。**
    ///
    /// 这张表存的是**逐字原文**——那一轮她看到的上下文，与她真正发出去的那条回复。
    /// 它与 `yunxi_memory_traces` 同一个形状：作用域是多态的（person / conversation
    /// 共用 `scope_id`），所以**一个外键指不了两个主体、没有级联兜底**。
    /// 少写一句 DELETE，"回执说擦干净了、原文还在库里"，而且**没有任何东西会报错**。
    ///
    /// 用例钉三件事：person 作用域的行删掉、该人直接会话作用域的行也删掉、
    /// **别人的一行都不能少**。第三条同样重要——按 `scope_id` 删的表，谓词写错的
    /// 典型后果不是"删少了"而是**"删多了"**。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn person_erasure_purges_dialogue_samples_for_person_and_conversation() {
        let _guard = super::db_test_serial();
        use sqlx_core::query::query;
        use sqlx_core::query_scalar::query_scalar;
        use sqlx_postgres::PgPoolOptions;

        async fn insert_sample(
            pool: &PgPool,
            scope_kind: &str,
            scope_id: uuid::Uuid,
            context: &str,
            reply: &str,
        ) {
            query(
                "INSERT INTO yunxi_dialogue_samples
                    (id, occurred_at, scope_kind, scope_id, turn_id, purpose,
                     policy_version, context, reply)
                 VALUES ($1, NOW(), $2, $3, $4, 'core_turn', 'test-policy', $5, $6)",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(scope_kind)
            .bind(scope_id)
            .bind(format!("turn-{}", uuid::Uuid::new_v4().simple()))
            .bind(context)
            .bind(reply)
            .execute(pool)
            .await
            .expect("应写入一条对话样本");
        }

        async fn sample_rows(pool: &PgPool, scope_kind: &str, scope_id: uuid::Uuid) -> i64 {
            query_scalar(
                "SELECT COUNT(*) FROM yunxi_dialogue_samples
                 WHERE scope_kind = $1 AND scope_id = $2",
            )
            .bind(scope_kind)
            .bind(scope_id)
            .fetch_one(pool)
            .await
            .expect("应能数出样本行数")
        }

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;

                let (identity, direct, person_uuid) = seed_person_with_memory(&pool, &store).await;
                let conversation_uuid: uuid::Uuid = query_scalar(
                    "SELECT conversation_id FROM yunxi_external_conversations
                     WHERE platform = 'qq' AND external_id = $1",
                )
                .bind(direct.external_id())
                .fetch_one(&pool)
                .await
                .expect("应能查到该人的直接会话");

                // 别人的一行：同一张表、不同 scope_id。删多了会在这里现形。
                let stranger = uuid::Uuid::new_v4();
                insert_sample(&pool, "person", person_uuid, "他说在吗", "在的").await;
                insert_sample(
                    &pool,
                    "conversation",
                    conversation_uuid,
                    "群里有人问她",
                    "来了",
                )
                .await;
                insert_sample(&pool, "person", stranger, "别人的原话", "别人的回复").await;
                assert_eq!(sample_rows(&pool, "person", person_uuid).await, 1);
                assert_eq!(
                    sample_rows(&pool, "conversation", conversation_uuid).await,
                    1
                );

                let deleted = store
                    .delete_person_domain_data(&identity, &direct)
                    .await
                    .expect("擦除应成功");

                assert_eq!(
                    sample_rows(&pool, "person", person_uuid).await,
                    0,
                    "person 作用域的语料必须清空——这是这次变更的全部理由"
                );
                assert_eq!(
                    sample_rows(&pool, "conversation", conversation_uuid).await,
                    0,
                    "该人的直接会话作用域也必须一起清空"
                );
                assert_eq!(
                    sample_rows(&pool, "person", stranger).await,
                    1,
                    "别人的一行都不能少：按 scope_id 删的表，谓词写错常常是删多了"
                );
                assert_eq!(
                    deleted.dialogue_samples, 2,
                    "回执要如实计入对话语料删除行数，否则看不出这两本账里有一本没擦"
                );

                // 收尾：把陌生人的那一行清掉，别留给同库的下一条用例。
                query("DELETE FROM yunxi_dialogue_samples WHERE scope_id = $1")
                    .bind(stranger)
                    .execute(&pool)
                    .await
                    .expect("应清理夹具");
            });
    }

    /// 群级同理：群影子会话 id 是 `group:{gid}` 的确定性 UUIDv5，规范化 conversation
    /// id 删不到它（评审 K2）。群擦除必须两者都进谓词。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn group_erasure_purges_world_model_rows_written_under_the_shadow_scope() {
        let _guard = super::db_test_serial();
        use crate::yunxi::world_model::ShadowScope;
        use crate::yunxi::world_model_store::PostgresWorldModelStore;
        use sqlx_postgres::PgPoolOptions;
        use std::sync::Arc;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;

                let world_store = Arc::new(PostgresWorldModelStore::new(pool.clone()));
                world_store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");
                let _ = super::WORLD_MODEL_STORE.set(Arc::clone(&world_store));

                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                let group_id = 4_000_000_000_000_i64 + suffix;
                let external = super::qq::group(group_id).expect("valid group");
                let canonical = store
                    .resolve_conversation(&external)
                    .await
                    .expect("group conversation should resolve")
                    .into_uuid();
                let shadow = ShadowScope::Group(group_id).conversation_id().into_uuid();
                insert_world_observation(&pool, "conversation", canonical, "规范化会话作用域行")
                    .await;
                insert_world_observation(&pool, "conversation", shadow, "影子会话作用域行").await;
                let scopes = [canonical, shadow];
                assert_eq!(world_observation_rows_for_scopes(&pool, &scopes).await, 2);

                let deleted = store
                    .delete_qq_group_domain_data(group_id)
                    .await
                    .expect("群擦除应成功");

                assert_eq!(
                    world_observation_rows_for_scopes(&pool, &scopes).await,
                    0,
                    "群擦除必须同时命中规范化和影子会话作用域"
                );
                assert!(
                    deleted >= 2,
                    "群擦除回执要计入世界模型删除行数（实际 {deleted}）"
                );
            });
    }

    /// 群擦除的**顺序约束**：相处结论按 canonical 会话作用域存，而 Core 那一步会把
    /// 该群的会话行硬删。删完再"解析"会话 id 会走 `resolve_conversation` 的"缺映射即
    /// INSERT"分支，凭空建出一条全新会话——于是相处结论删的是新作用域（恒 0 行），
    /// 刚删掉的会话也被重建（评审 K3）。这条按生产入口调宿主包装函数，断言两件事都
    /// 不发生。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn group_erasure_deletes_relation_notes_for_the_pre_delete_conversation() {
        let _guard = super::db_test_serial();
        use crate::yunxi::relation_note_store::{PostgresRelationNoteStore, RelationNoteDraft};
        use sqlx_postgres::PgPoolOptions;
        use std::sync::Arc;
        use yunxi_core::EventId;
        use yunxi_core::mind::MindScope;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;

                let notes = Arc::new(PostgresRelationNoteStore::new(pool.clone()));
                notes
                    .initialize_schema()
                    .await
                    .expect("应初始化相处结论 schema");
                // 生产入口读的是这两个进程级 store。
                let _ = super::IDENTITY_STORE.set(Arc::clone(&store));
                let _ = super::RELATION_NOTE_STORE.set(Arc::clone(&notes));

                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                let group_id = 4_000_000_000_000_i64 + suffix;
                let external = super::qq::group(group_id).expect("valid group");
                let conversation_id = store
                    .resolve_conversation(&external)
                    .await
                    .expect("group conversation should resolve");
                let conversation_uuid = conversation_id.into_uuid();

                let draft = RelationNoteDraft::new(
                    MindScope::Conversation { conversation_id },
                    "本群某人",
                    "她怎么看这个群",
                    100,
                    Some(EventId::new()),
                    chrono::Utc::now(),
                )
                .expect("测试用的相处结论应当有效");
                notes.upsert_notes(&[draft]).await.expect("应写入相处结论");

                super::delete_qq_group_domain_data(group_id, &[conversation_id])
                    .await
                    .expect("群擦除应成功");

                let remaining_notes = sqlx_core::query_scalar::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM yunxi_relation_notes WHERE scope_key = $1",
                )
                .bind(format!("conversation:{conversation_uuid}"))
                .fetch_one(&pool)
                .await
                .expect("应统计相处结论");
                assert_eq!(
                    remaining_notes, 0,
                    "群擦除必须删掉 canonical 会话作用域下的相处结论"
                );

                let recreated = sqlx_core::query_scalar::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM yunxi_external_conversations
                     WHERE platform = 'qq' AND external_id = $1",
                )
                .bind(format!("group:{group_id}"))
                .fetch_one(&pool)
                .await
                .expect("应统计群会话映射");
                assert_eq!(
                    recreated, 0,
                    "擦除之后不得再解析/重建该群的 canonical 会话映射"
                );
            });
    }

    /// **群擦除必须把该群会话的对话语料一并清掉，且不许碰到别的群。**
    ///
    /// 群擦除走的是**另一条代码路径**（`delete_qq_group_domain_data`），
    /// 不是人擦除那条：两条路径各自要显式删一遍，所以各自都要有用例。
    /// 只测人擦除会让群路径上的漏删静默留在库里——而这张表存的是逐字原文。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn group_erasure_purges_the_dialogue_samples_of_that_group_only() {
        let _guard = super::db_test_serial();
        use sqlx_core::query::query;
        use sqlx_core::query_scalar::query_scalar;
        use sqlx_postgres::PgPoolOptions;

        async fn insert_sample(pool: &PgPool, scope_id: uuid::Uuid, reply: &str) {
            query(
                "INSERT INTO yunxi_dialogue_samples
                    (id, occurred_at, scope_kind, scope_id, turn_id, purpose,
                     policy_version, context, reply)
                 VALUES ($1, NOW(), 'conversation', $2, $3, 'core_turn', 'test-policy',
                         '群里有人问她', $4)",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(scope_id)
            .bind(format!("turn-{}", uuid::Uuid::new_v4().simple()))
            .bind(reply)
            .execute(pool)
            .await
            .expect("应写入一条对话样本");
        }

        async fn sample_rows(pool: &PgPool, scope_id: uuid::Uuid) -> i64 {
            query_scalar(
                "SELECT COUNT(*) FROM yunxi_dialogue_samples
                 WHERE scope_kind = 'conversation' AND scope_id = $1",
            )
            .bind(scope_id)
            .fetch_one(pool)
            .await
            .expect("应能数出样本行数")
        }

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;
                let _ = super::IDENTITY_STORE.set(std::sync::Arc::clone(&store));

                async fn resolve_group(
                    store: &std::sync::Arc<crate::yunxi::identity_store::PostgresIdentityStore>,
                    group_id: i64,
                ) -> yunxi_core::ConversationId {
                    store
                        .resolve_conversation(&super::qq::group(group_id).expect("valid group"))
                        .await
                        .expect("group conversation should resolve")
                }

                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                // A：有语料、要擦；B：有语料、**不擦**（"别人的不能少"）；C：没语料（回执基线）。
                let group_a = 4_000_000_000_000_i64 + suffix;
                let group_b = 4_500_000_000_000_i64 + suffix;
                let group_c = 5_000_000_000_000_i64 + suffix;
                let conversation_a = resolve_group(&store, group_a).await;
                let conversation_b = resolve_group(&store, group_b).await;
                let conversation_c = resolve_group(&store, group_c).await;

                insert_sample(&pool, conversation_a.into_uuid(), "本群的那条").await;
                insert_sample(&pool, conversation_b.into_uuid(), "别的群的那条").await;

                let deleted_with = super::delete_qq_group_domain_data(group_a, &[conversation_a])
                    .await
                    .expect("群擦除应成功");
                let deleted_without =
                    super::delete_qq_group_domain_data(group_c, &[conversation_c])
                        .await
                        .expect("群擦除应成功");

                assert_eq!(
                    sample_rows(&pool, conversation_a.into_uuid()).await,
                    0,
                    "群擦除必须删掉本群会话作用域下的对话语料"
                );
                assert_eq!(
                    sample_rows(&pool, conversation_b.into_uuid()).await,
                    1,
                    "别的群的语料一行都不能少"
                );
                // 群擦除的回执是一个**总数**（没有分表计数），所以判据用差值：
                // A 与 C 形状相同，只差那一条语料，回执就该正好差 1。
                // 少了这一条，"删了但没计数"就完全看不出来——回执会少报。
                assert_eq!(
                    deleted_with,
                    deleted_without + 1,
                    "回执必须把对话语料算进去（有语料 {deleted_with} / 无语料 {deleted_without}）"
                );

                query("DELETE FROM yunxi_dialogue_samples WHERE scope_id = $1")
                    .bind(conversation_b.into_uuid())
                    .execute(&pool)
                    .await
                    .expect("应清理夹具");
            });
    }

    /// 群级世界模型删除失败**不能把整次群擦除带走**，而且必须让调用方知道。
    ///
    /// 旧实现把它放在**共享事务**里写成 `let Ok(rows) = ...`：PostgreSQL 里任何语句
    /// 失败都会中止整个事务（后续一律 25P02），于是世界模型一失败，群记忆/开放环/
    /// 目标/…一条都不提交，而 `commit()` 在已中止的事务上仍返回 `Ok`——错误被吞掉，
    /// 回执照报成功。修法把世界模型挪进独立事务；失败要上抛，调用方据此保持群入口
    /// 关闭并把"未全部完成"写进回执。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn group_world_store_failure_must_not_take_the_group_erasure_down_with_it() {
        use crate::yunxi::world_model_store::PostgresWorldModelStore;
        use sqlx_postgres::PgPoolOptions;
        use std::sync::Arc;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("应连接 PostgreSQL");
                let store = initialize_erasure_schemas(&pool).await;

                let world_store = Arc::new(PostgresWorldModelStore::new(pool.clone()));
                world_store
                    .initialize_schema()
                    .await
                    .expect("应初始化 world schema");
                let _ = super::WORLD_MODEL_STORE.set(Arc::clone(&world_store));

                let suffix = (uuid::Uuid::new_v4().as_u128() % 1_000_000_000) as i64;
                let group_id = 4_000_000_000_000_i64 + suffix;
                let external = super::qq::group(group_id).expect("valid group");
                let conversation_uuid = store
                    .resolve_conversation(&external)
                    .await
                    .expect("group conversation should resolve")
                    .into_uuid();
                // 一条属于该群的记忆：世界模型删失败之后它必须已经真的被删掉。
                sqlx_core::query::query(
                    "INSERT INTO yunxi_memories
                        (id, scope_kind, scope_id, kind, content, importance, tags, occurred_at)
                     VALUES ($1, 'conversation', $2, 'fact', '群擦除故障注入', 50, '[]', NOW())",
                )
                .bind(uuid::Uuid::new_v4())
                .bind(conversation_uuid)
                .execute(&pool)
                .await
                .expect("应创建测试记忆");

                // 故障注入：世界模型那条 DELETE 必然失败（表不存在）。
                sqlx_core::query::query("DROP TABLE yunxi_world_observations")
                    .execute(&pool)
                    .await
                    .expect("应删表以注入失败");

                let result = store.delete_qq_group_domain_data(group_id).await;
                let remaining = sqlx_core::query_scalar::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM yunxi_memories
                     WHERE scope_kind = 'conversation' AND scope_id = $1",
                )
                .bind(conversation_uuid)
                .fetch_one(&pool)
                .await
                .expect("应统计群记忆行");
                // 把表建回来，免得污染的库影响后续用例。
                world_store
                    .initialize_schema()
                    .await
                    .expect("应重建 world schema");

                assert_eq!(
                    remaining, 0,
                    "世界模型删失败不该把整次群擦除带走（本次调用返回：{result:?}）"
                );
                assert!(
                    result.is_err(),
                    "世界模型删除失败必须让调用方知道，否则回执照报成功：{result:?}"
                );
            });
    }
}

/// World Model 是认知运行时的必选模块，不再有总开关。行为影响仍由
/// `reply_context` / `influence_mode` 独立控制。
#[cfg(test)]
mod world_model_mandatory_tests {
    use yunxi_core::world_model::{ObservationKind, ObservationSource, WorldScope};

    fn record_one_probe_observation() {
        super::world_model::record_observation(
            WorldScope::Global,
            ObservationKind::SystemState,
            ObservationSource::SystemState,
            "强制启用测试用的观察",
            None,
        );
    }

    #[test]
    fn world_model_records_without_an_enable_switch() {
        // 必须持锁：这条断言的是全局绝对计数，而别的用例会 reset 或记观察。
        let _serial = super::world_model_test_serial();
        super::world_model::reset_for_tests();
        let before = super::world_model::observation_count();
        record_one_probe_observation();
        // **断言增量，不断言绝对值。** 这份内存态是进程级的、被生产路径直接写，
        // 并行的用例多记一条就能把"正好 1 条"顶掉。能保证的是：
        // **所有会把它清零的地方都持同一把锁**（见 `world_model_test_serial`），
        // 所以"记完比记之前多"在任何交错下都成立。
        let after = super::world_model::observation_count();
        assert!(
            after > before,
            "World Model 必须始终记录观察（记之前 {before} 条，记之后 {after} 条）"
        );
        assert!(
            !super::world_model::world_status_text().contains("未启用"),
            "#world-status 必须始终渲染真实状态"
        );
        assert!(
            !super::world_model::should_persist(false, true),
            "persist=false 时即使脏也不该写盘"
        );
        assert!(super::world_model::should_persist(true, true));
        assert!(!super::world_model::should_persist(true, false));

        super::world_model::reset_for_tests();
    }
}
