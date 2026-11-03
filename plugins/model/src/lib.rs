//! # Kovi Bot Model Plugin
//!
//! 这是一个基于Kovi框架的智能聊天机器人插件，具备以下核心功能：
//! - 长期记忆系统：智能存储和检索对话记忆
//! - 情绪化人格：根据对话内容动态调整情绪状态
//! - 主动聊天：基于情绪和社交信心主动发起对话
//! - 个性化体验：根据用户档案提供定制化回复
//! - 话题生成：智能生成相关话题促进互动
//! - 健康监控：实时监控系统状态和性能

// 群聊回复这条链上的 async 状态机嵌得很深（排空 → 回合观测 → 回合 → 控制模型 →
// 计划执行 → 发送），加一层 `TurnWatch::enter` 包装就会让 rustc 的布局查询触顶
// （queries overflow the depth limit）。这是编译器的深度上限，不是运行时行为，
// 官方给的处置就是抬这个常量——`#![recursion_limit = "256"]`。
#![recursion_limit = "256"]

use crate::model::coalesce::{MessageCoalescer, MessagePart};
use crate::model::{
    ConversationCoordinator, group_message_event_after_ingress,
    private_message_event_after_ingress, recall_notice_event, record_group_continuation_cooling,
    record_group_message_observation, record_group_target_experience,
    record_private_target_experience, should_suppress_core_group_message,
    suppress_repeat_direct_trigger, sweep_group_window_queues, sweep_private_window_queues,
};
use kovi::PluginBuilder;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicBool, Ordering},
};
use tracing::{error, info, warn};

// 配置管理模块
pub mod config;
// surf 与宿主之间唯一的接缝（删除 legacy 时只改这里）
pub(crate) mod host;
// 自带 Web 管理后台（配置 + 记忆，Token 登录）
mod admin;
// 按日累计的用量记账（管理后台的用量卡要"对比上周"，必须有历史）
mod metrics;
// 持久化角色目标与统一动作执行器
mod agent_runtime;
#[cfg(test)]
pub(crate) mod database_test_support {
    use std::future::Future;
    use std::sync::OnceLock;

    // PostgreSQL integration tests share the process-global MemoryManager. A
    // long-lived runtime keeps its pool's sockets and maintenance tasks from
    // outliving the short runtime created by an individual test.
    static RUNTIME: OnceLock<kovi::tokio::runtime::Runtime> = OnceLock::new();

    pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
        RUNTIME
            .get_or_init(|| kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时"))
            .block_on(future)
    }
}
// 通用持久化 Agent Run Runtime
mod agent_runs;
// 持久化跨群问答闭环任务
mod agent_tasks;
// 核心模型处理模块
mod group_access;
// 群级降温信号（只降未点名插话频率，默认影子）
mod group_cooling;
// 张力 / 群降温对未点名与接续插话的平滑降权（不到 0.6 硬静默）
pub(crate) mod circadian;
mod episode;
mod feeling;
mod image_caption;
mod image_security;
mod interjection_modulation;
mod media_context;
mod model;
mod open_thread;
mod own_promise;
mod private_image_memory;
mod public_ip;
// QQ 戳一戳：立刻醒、并进下一条，或只记录。
mod poke;

// QQ 实时语音通话（默认关闭，启用后轮询 NapCat AV 桥）
mod proactive_reception;
pub(crate) mod qq_call;
mod quiet_commitment;
mod quiet_judge;
mod redis_store;
mod relation_evidence;
// 本机语音服务客户端（通话与发语音消息共用）
pub(crate) mod reminders;
mod speech;
// engine = "surf" 的入站适配。P6 在唤醒后跑 agent loop，并经现有 OneBot 发送。
mod surf_agent;
mod surf_entry;
mod vision;
mod vision_router;
// 芸汐主动发语音消息（复用本机 TTS）
mod voice_reply;
// 芸汐唱歌（本机歌声合成服务：逐字 TTS + PSOLA 变调对齐音符）
mod sing_reply;
mod world_sensors;
pub(crate) mod yunxi;

/// Entry point for the offline persona-distillation candidate extractor.
///
/// 从导出的语料里挖出"真实群聊上下文"候选，交给教师模型补回复（计划 §9.23/§9.24）。
#[doc(hidden)]
pub fn run_persona_distill_cli(
    args: Vec<String>,
    out: &mut dyn std::io::Write,
) -> anyhow::Result<String> {
    yunxi::corpus_export::run_persona_distill_cli(&args, out)
}

/// Export canonical Yunxi person data without exposing the PostgreSQL host.
#[doc(hidden)]
pub async fn export_yunxi_person(person_id: uuid::Uuid) -> anyhow::Result<String> {
    yunxi::export_person_json(person_id).await
}

/// Import a previously exported canonical Yunxi person snapshot.
#[doc(hidden)]
pub async fn import_yunxi_person(payload: &str) -> anyhow::Result<uuid::Uuid> {
    yunxi::import_person_json(payload).await
}

/// Unlink an external identity while retaining the canonical person domain.
#[doc(hidden)]
pub async fn unlink_yunxi_identity(platform: &str, external_id: &str) -> anyhow::Result<bool> {
    yunxi::unlink_external_identity(platform, external_id).await
}
// 工具函数模块
mod utils;
// 记忆管理系统
// 话题生成器
// 情绪系统
pub mod mood_system;
// 主动聊天功能
pub mod proactive_chat;
// 健康检查系统
pub mod health_check;
// PostgreSQL 表情包记忆库
pub(crate) mod sticker_memory;
// 表情包素材库（她自己能发出去的那些图）
pub(crate) mod sticker_library;

#[cfg(feature = "integration-tests")]
#[doc(hidden)]
pub mod test_support {
    use crate::image_security::validate_remote_image_url;
    use crate::model::{ReplyScope, finish, interrupt, is_active, mark_active};
    use crate::redis_store;
    use std::time::Duration;

    pub fn accepts_public_image_url(raw_url: &str) -> bool {
        validate_remote_image_url(raw_url).is_ok()
    }

    pub async fn reply_ticket_generation_is_atomic() -> bool {
        let scope = ReplyScope::Private(9_900_001);
        let old = interrupt(scope).await;
        let _ = mark_active(old).await;
        let new = interrupt(scope).await;
        let _ = mark_active(new).await;
        finish(old).await;
        let new_reply_survived = is_active(scope).await;
        finish(new).await;
        new_reply_survived
    }

    pub async fn redis_runtime_round_trip() -> anyhow::Result<()> {
        let store = redis_store::get()
            .await
            .ok_or_else(|| anyhow::anyhow!("REDIS_URL 未指向可用 Redis"))?;
        let suffix = format!(
            "integration-black-box:{}:{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        store
            .set_expiring_text(&suffix, "round-trip", Duration::from_secs(30))
            .await?;
        anyhow::ensure!(
            store.take_text(&suffix).await? == Some("round-trip".to_string()),
            "Redis 临时值往返失败"
        );
        anyhow::ensure!(
            store
                .increment_expiring(&suffix, Duration::from_secs(30))
                .await?
                == 1,
            "Redis 计数器第一次递增失败"
        );
        anyhow::ensure!(
            store
                .increment_expiring(&suffix, Duration::from_secs(30))
                .await?
                == 2,
            "Redis 计数器第二次递增失败"
        );
        store.delete(&suffix).await?;
        Ok(())
    }
}

/// 后台任务启动标志，确保只启动一次
static BACKGROUND_TASK_STARTED: AtomicBool = AtomicBool::new(false);

/// 这次启动是否由 legacy 引擎接管。
///
/// 下面这批后台循环读写的都是 `yunxi_*`：主动聊天、节律、世界模型、提醒、
/// agent 任务、记忆回填与清理。surf 一个都不读（它写 `surf_*`），两套同时跑
/// 就是两台状态机各说各话。切换是一次性的、没有双跑期，所以这里按引擎整体
/// 关门，而不是逐会话让位。
fn legacy_engine() -> bool {
    config::get().engine() == config::Engine::Legacy
}
const DATABASE_INIT_MAX_ATTEMPTS: u32 = 8;
/// waiting room 看门狗单轮的上限：一次扫几个群、每群最多几条回合，正常是
/// 毫秒级；超过这个时间说明某一环卡住了，丢掉这一轮比卡死整条看门狗好。
const WINDOW_DRAIN_SWEEP_TIMEOUT_SECS: u64 = 60;

/// Exactly one runtime owns a message that may produce a visible reply. Core
/// observation-only group chatter is classified before this selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageOwner {
    Host,
    Core,
    Dropped,
}

/// Select a single owner at the Kovi ingress boundary.
///
/// Unsupported events stay with the specialized Host handler. Events that may
/// reply first obtain a shared admission: a stale prepared output is resolved
/// by the executive policy, while an already-generating reply stays on its
/// ticket until semantic refinement decides whether it still matters. Core
/// observation-only chatter never enters this function and cannot disturb an
/// active reply. Once Core is selected, the Host handler must not run as well
/// because both paths can send a visible reply.
#[cfg(test)]
async fn select_message_owner<Interrupt, InterruptFuture, Admission>(
    core_supports_event: bool,
    interrupt_core: Interrupt,
    enqueue_core: impl FnOnce(&Admission) -> yunxi::bridge::EnqueueOutcome,
) -> (MessageOwner, Admission)
where
    Interrupt: FnOnce() -> InterruptFuture,
    InterruptFuture: std::future::Future<Output = Admission>,
{
    // This is the earliest common linearization point for supported and
    // Host-owned events. The exact admission is carried into the owner path;
    // later semantic refinement cannot revive a generation that was superseded.
    let admission = interrupt_core().await;

    if !core_supports_event {
        return (MessageOwner::Host, admission);
    }

    let owner = match enqueue_core(&admission) {
        yunxi::bridge::EnqueueOutcome::Accepted => MessageOwner::Core,
        yunxi::bridge::EnqueueOutcome::DroppedAtCapacity
        | yunxi::bridge::EnqueueOutcome::Blocked
        | yunxi::bridge::EnqueueOutcome::SkippedInvalid => MessageOwner::Dropped,
    };
    (owner, admission)
}

/// Select an owner when the admission may require Host-side serialization.
/// An already-generating reply cannot safely share its ticket with a Core
/// planner turn; Host's existing semantic queue is the single-owner path for
/// that case. Core still receives an observation from the Host branch.
#[cfg(test)]
async fn select_message_owner_with_admission_policy<
    Interrupt,
    InterruptFuture,
    Admission,
    HostPolicy,
>(
    core_supports_event: bool,
    interrupt_core: Interrupt,
    host_policy: HostPolicy,
    enqueue_core: impl FnOnce(&Admission) -> yunxi::bridge::EnqueueOutcome,
) -> (MessageOwner, Admission)
where
    Interrupt: FnOnce() -> InterruptFuture,
    InterruptFuture: std::future::Future<Output = Admission>,
    HostPolicy: FnOnce(&Admission) -> bool,
{
    let admission = interrupt_core().await;
    if !core_supports_event || host_policy(&admission) {
        return (MessageOwner::Host, admission);
    }

    let owner = match enqueue_core(&admission) {
        yunxi::bridge::EnqueueOutcome::Accepted => MessageOwner::Core,
        yunxi::bridge::EnqueueOutcome::DroppedAtCapacity
        | yunxi::bridge::EnqueueOutcome::Blocked
        | yunxi::bridge::EnqueueOutcome::SkippedInvalid => MessageOwner::Dropped,
    };
    (owner, admission)
}

/// 私聊里 Core 能接的消息**永远**归 Core，哪怕上一轮回复还在进行。
///
/// 这里曾经是 `admission.active_reply_preserved`：上一轮（比如一张图）还没发完时
/// 到的第二条，被整条送去宿主的旧私聊路径（`private_chat_claimed`）另起一次模型
/// 调用；那条回复不在 Core 的会话里，Core 下一轮便把它再答一遍、漏掉第三条
/// （2026-10-23 21:45 私聊 `oi` / `怎么说？`）。私聊每一条都是对她说的，语义上
/// 等同群聊的显式合批（#75/#78）：进 Core FIFO，由选择器交还活跃预留，前一轮
/// 先发完，这一条在 Core 里作为下一回合（并在上一轮的 `arrived_while_deciding`
/// 里可见）。
fn private_routes_to_host(_admission: &crate::model::IncomingAdmission) -> bool {
    false
}

/// Select an owner for a visible event whose Core ingress may wait for
/// capacity. Observation-only traffic deliberately keeps the synchronous
/// selector above; a message that is expected to receive a reply must not be
/// discarded merely because the bounded bridge queue is temporarily full.
async fn select_message_owner_with_async_admission_policy<
    Interrupt,
    InterruptFuture,
    HostPolicy,
    Enqueue,
    EnqueueFuture,
>(
    core_supports_event: bool,
    interrupt_core: Interrupt,
    host_policy: HostPolicy,
    enqueue_core: Enqueue,
) -> (MessageOwner, crate::model::IncomingAdmission)
where
    Interrupt: FnOnce() -> InterruptFuture,
    InterruptFuture: std::future::Future<Output = crate::model::IncomingAdmission>,
    HostPolicy: FnOnce(&crate::model::IncomingAdmission) -> bool,
    Enqueue: FnOnce(&crate::model::IncomingAdmission) -> EnqueueFuture,
    EnqueueFuture: std::future::Future<Output = yunxi::bridge::EnqueueOutcome>,
{
    let mut admission_guard = IncomingAdmissionGuard::new(interrupt_core().await);
    if !core_supports_event || host_policy(&admission_guard.admission()) {
        return (MessageOwner::Host, admission_guard.take());
    }
    // 显式 batch 会在活跃回复还在生成时仍把事件送进 Core。那条 active_incoming
    // 只能由后面的 Core 回合释放，而那个回合排在正在等它的发送后面。交还预留，
    // 所有权仍是 Core，前面的回复先发出去。
    if admission_guard.admission().active_reply_preserved {
        let detached = ConversationCoordinator::detach_active_reservation_for_core_fifo(
            admission_guard.take(),
        )
        .await;
        admission_guard = IncomingAdmissionGuard::new(detached);
    }

    let owner = match enqueue_core(&admission_guard.admission()).await {
        yunxi::bridge::EnqueueOutcome::Accepted => MessageOwner::Core,
        yunxi::bridge::EnqueueOutcome::DroppedAtCapacity
        | yunxi::bridge::EnqueueOutcome::Blocked
        | yunxi::bridge::EnqueueOutcome::SkippedInvalid => MessageOwner::Dropped,
    };
    let admission = admission_guard.take();
    (owner, admission)
}

/// An async queue send can be cancelled by the host during shutdown. Keep the
/// conversation reservation recoverable in that case instead of leaking it
/// behind a permanently active reply ticket.
struct IncomingAdmissionGuard {
    admission: Option<crate::model::IncomingAdmission>,
}

impl IncomingAdmissionGuard {
    fn new(admission: crate::model::IncomingAdmission) -> Self {
        Self {
            admission: Some(admission),
        }
    }

    fn admission(&self) -> crate::model::IncomingAdmission {
        self.admission
            .expect("an armed incoming admission guard must carry its admission")
    }

    fn take(&mut self) -> crate::model::IncomingAdmission {
        self.admission
            .take()
            .expect("an armed incoming admission guard must carry its admission")
    }
}

impl Drop for IncomingAdmissionGuard {
    fn drop(&mut self) {
        let Some(admission) = self.admission.take() else {
            return;
        };
        if let Ok(runtime) = kovi::tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                ConversationCoordinator::abandon_incoming(admission).await;
            });
        }
    }
}

/// Core 接续回合的完成度合批器：键是 `(群号, 发送者)`。
///
/// 与 Host 链路共用同一套 `[message_batch]` 语义：判"这句话说完了没"决定等
/// 多久——说完了立刻成轮，还在继续就等到 `max_wait`（有上限）。区别只在
/// 归属：Host 那份服务低频插话，这份服务"她正在跟某人对话"的接续。
static CORE_CONTINUATION_BATCHES: LazyLock<MessageCoalescer<(i64, i64)>> =
    LazyLock::new(Default::default);

/// 把一条"接续"消息推进完成度合批；攒够一轮后作为**一个**可见回合交给 Core。
///
/// 时序（2026-09-14 实测的失败形态）：@ 她一句 → 她 1 秒内回一句 → 对方接着
/// 连发三条。三条各自是独立入站：89% 连语义评估都进不去，进了评估的也会被
/// 90 秒未点名间隔静默。这里把三条合成一轮，并按接续档放行。
///
/// 降级：Core 入队被拒（队列满/超时）时，这批只留最后一条进观察流——合并正文
/// 会丢，但消息在 Host 观察记忆与跨群问答账本里仍有记录。这条路径只在 Core
/// 队列打满时走到，日志里带 `action=observe`。
async fn queue_group_continuation(
    event: &kovi::event::GroupMsgEvent,
    bot: &kovi::RuntimeBot,
    bridge: &Arc<yunxi::bridge::CoreBridge>,
) {
    let group_id = event.group_id;
    let user_id = event.user_id;
    let text = crate::media_context::compose_inbound_text(
        event.borrow_text().unwrap_or_default(),
        &event.message,
    )
    .trim()
    .to_owned();
    let sender_names = yunxi::memory_writeback::SenderNames::from_raw(
        event.sender.card.as_deref(),
        event.sender.nickname.as_deref(),
    );
    let context = crate::model::coalesce::TurnGateBatchContext {
        scope: yunxi_core::TurnScope::Group,
        // 接续本身就意味着对话活跃；这里沿用同一个"她刚说过话"的口径。
        conversation_active: crate::model::conversation_continuation_active_now(group_id),
        addressed_to_agent: false,
        replies_to_agent: false,
        pending_task: false,
        pending_outgoing: false,
    };
    let completion_text = text.clone();
    // 停留：判"说完了"也不立刻成轮，给连发的下一条留窗口——否则"三条一个请求"
    // 会被拆成三轮（第一条本身是完整句子时就成轮了）。
    let merge = crate::config::get().group_interjection().clone();
    let policy = crate::model::coalesce::BatchPolicy::from_config()
        .with_min_dwell(std::time::Duration::from_millis(
            merge.continuation_merge_dwell_ms(),
        ))
        .with_max_wait(std::time::Duration::from_millis(
            merge.continuation_merge_wait_ms().max(1),
        ));
    let batch = CORE_CONTINUATION_BATCHES
        .push_with_turn_gate_and_policy(
            (group_id, user_id),
            MessagePart {
                text: text.clone(),
                intent_text: text,
                addressed: false,
                plain_text: true,
                vision_requested: false,
                sticker_reaction: false,
                images: crate::vision::extract_image_attachments(&event.message),
                message_ids: vec![event.message_id],
            },
            context,
            policy,
            || async move {
                match crate::yunxi::intrinsic_runtime::get() {
                    Some(runtime) => runtime.classify_input_completion(&completion_text).await,
                    // 判不了就按"还没说完"处理：宁可多等一个有界的窗口，
                    // 也不把对方的半句话当成一轮请求。
                    None => yunxi_core::InputCompletion::Incomplete,
                }
            },
        )
        .await;
    let Some(batch) = batch else {
        // 还没轮到我：后面还有消息会把它补完。
        return;
    };
    let admission =
        ConversationCoordinator::begin_incoming(crate::model::ReplyScope::Group(group_id)).await;
    // 活跃回合还占着票据时，begin_incoming 会挂上 active_incoming。这条预留要等
    // 本回合在 Core FIFO 里跑起来才释放，而本回合排在持有者后面；持有者的
    // begin_outgoing_commit 又在等它。先交还，前面的回复才能发出去。票据仍留给
    // 这一轮，持有者结束后再认领。
    let admission =
        ConversationCoordinator::detach_active_reservation_for_core_fifo(admission).await;
    let mut guard = IncomingAdmissionGuard::new(admission);
    // 合并成一轮的可观测点：几个片段、多少字、引用哪条。验收"@一次+连发几条
    // 能不能当一个请求"就靠这行——没有它，只能从 [send] 反推。
    kovi::log::info!(
        "Yunxi Core continuation batched: group_id={} user_id={} parts={} chars={} last_message_id={:?} action=submit",
        group_id,
        user_id,
        batch.message_ids.len(),
        batch.text.chars().count(),
        batch.message_ids.last(),
    );
    let outcome = bridge
        .enqueue_group_continuation(
            group_id,
            user_id,
            batch.text,
            batch.message_ids.last().copied(),
            batch.images,
            sender_names,
            chrono::Utc::now(),
            guard.admission(),
            crate::model::utils::is_bot_admin(bot, user_id),
        )
        .await;
    match outcome {
        yunxi::bridge::EnqueueOutcome::Accepted => {
            // 所有权随事件进入 Core（同名上下文由 register_incoming 接管）。
            guard.take();
        }
        other => {
            // Core 没接住：这几条至少要留在观察流里，不能让消息凭空消失。
            kovi::log::warn!(
                "Yunxi Core continuation was not admitted: group_id={group_id} user_id={user_id} outcome={other:?} action=observe"
            );
            // 这一轮不是点名批次：入站闸门自行判定点名。（走到这里说明采样器
            // 压根没参与——这条是接续合批失败后的兜底观察。）
            let _ = bridge.enqueue_group_observation(event, None);
        }
    }
}

/// 把一轮门禁结果写进日志。
///
/// **`Fail` 与 `Inconclusive` 分开报**：`Fail` 是"数据出事了"，`Inconclusive` 是
/// "这一轮判不了"（库抖了、表还没建、窗口里没样本）。合成一句"未通过"，
/// 会让"判不了"在日志里长得像"出事了"——而这两件事要采取的行动完全不同。
/// 线上真的出现过一次：语料门禁报的是 `inconclusive`（窗口内没有 Core 回合），
/// 日志却写着"未通过"。
fn log_gate_alerts(alerts: &[yunxi::GateAlert], recorded: u64) {
    for alert in alerts {
        let reason = alert.reason.as_deref().unwrap_or("（没有给理由）");
        if alert.is_failure() {
            warn!(
                "门禁未通过 {}（本轮落库 {} 条）：{}",
                alert.name, recorded, reason
            );
        } else {
            // 判不了不是事故，别用 WARN：它会掩盖真正的 WARN。
            info!(
                "门禁判不了 {}（本轮落库 {} 条）：{}",
                alert.name, recorded, reason
            );
        }
    }
}

/// Bridge `tracing` into the host `log` logger without taking the global logger slot.
///
/// Kovi's `logger` feature already calls `log::set_logger`. `SubscriberInitExt::init`
/// and `LogTracer::init` both try to install a `log` logger and panic with
/// `SetLoggerError` when that slot is taken — that was the production crash after
/// `a04cf944`.
///
/// The workspace `tracing` crate enables the `log` feature, so `tracing::info!` /
/// `warn!` / `error!` from this crate, yunxi-core, and yunxi-neuro become ordinary
/// `log` records and follow Kovi's `RUST_LOG` / env_logger filter. A subscriber is
/// not installed: that would either panic (via `.init()`) or, with
/// `set_global_default`, swallow events away from the host logger.
///
/// Safe to call more than once; never panics on logger or subscriber registration.
#[doc(hidden)]
pub fn initialize_tracing() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // Forwarding is compiled in via `tracing`/`log`. Do not install
        // LogTracer or a subscriber: that is what crashed production.
        tracing::debug!("tracing events are forwarded to the host log logger");
    });
}

/// First logging step of `#[kovi::plugin] async fn main`.
///
/// Kept as the named plugin-init entry so tests can boot the same path the
/// runtime mounts, without constructing a full Kovi bot.
#[doc(hidden)]
pub fn boot_plugin_logging() {
    initialize_tracing();
}

/// 插件主入口函数
///
/// 初始化所有必要的组件并注册消息处理函数：
/// - 注册群聊和私聊消息处理函数
/// - 启动记忆管理器
/// - 初始化情绪系统
/// - 启动后台定期任务（自然情绪变化）
///
/// 主动聊天功能在插件初始化时启动。
#[kovi::plugin]
async fn main() {
    // Same logging prelude the tracing_init regression test boots.
    boot_plugin_logging();
    clear_ready_marker();
    // 数据库必须先加载完成，避免第一条消息在存储就绪前被处理。
    //
    // 这一步现在只做一件事：**建立连接池**（`yunxi::database`，全进程共享的基础设施）。
    // 它以前是 `MEMORY_MANAGER.initialize_database()`——用那个池把 `kovi_bot_*`
    // 旧表读进内存；旧表退役后整段删除。
    for attempt in 1..=DATABASE_INIT_MAX_ATTEMPTS {
        match yunxi::database::initialize().await {
            Ok(_) => break,
            Err(error) if attempt == DATABASE_INIT_MAX_ATTEMPTS => {
                panic!(
                    "PostgreSQL 存储连续 {} 次初始化失败，终止进程交由服务管理器重启: {}",
                    DATABASE_INIT_MAX_ATTEMPTS, error
                );
            }
            Err(error) => {
                let delay_secs = (1_u64 << (attempt - 1).min(5)).min(30);
                error!(
                    "PostgreSQL 存储初始化失败，第 {}/{} 次，{} 秒后重试: {}",
                    attempt, DATABASE_INIT_MAX_ATTEMPTS, delay_secs, error
                );
                kovi::tokio::time::sleep(kovi::tokio::time::Duration::from_secs(delay_secs)).await;
            }
        }
    }

    if let Err(error) = yunxi::initialize_database().await {
        panic!("Yunxi identity mapping 表初始化失败，拒绝写入 readiness: {error}");
    }

    if let Err(error) = reminders::initialize_database().await {
        panic!("提醒任务表初始化失败，拒绝写入 readiness: {error}");
    }

    if let Err(error) = agent_runtime::initialize_database().await {
        panic!("角色目标表初始化失败，拒绝写入 readiness: {error}");
    }

    if let Err(error) = agent_runs::initialize_database().await {
        panic!("Agent Run 表初始化失败，拒绝写入 readiness: {error}");
    }

    if let Err(error) = agent_tasks::initialize_database().await {
        panic!("跨群问答任务表初始化失败，拒绝写入 readiness: {error}");
    }

    if let Err(error) = sticker_memory::initialize_database().await {
        panic!("表情包记忆库初始化失败，拒绝写入 readiness: {error}");
    }

    // 社交引擎。legacy 不进入 surf。surf 还要 stage 不是 off 才接手对应会话。
    match crate::config::get().engine() {
        crate::config::Engine::Legacy => info!("社交引擎: legacy（surf 不拿锁、不发送）"),
        crate::config::Engine::Surf => {
            let stage = crate::config::get().surf_rollout().stage().as_str();
            info!("社交引擎: surf，灰度 stage={stage}（off 不接手；改回 legacy 即停）");
        }
    }

    // 表情包素材库目录：缺了就补建（幂等），部署完可以直接把素材丢进去，不必先
    // 手工 mkdir。建不出来**不 panic**——发表情包是可选能力，目录不可用只让她少一个
    // 出口，不该把整个机器人拦在 readiness 之外；但要在启动时把原因喊清楚。
    if crate::config::qq_sticker_enabled() {
        match sticker_library::ensure_directory() {
            Ok(path) => info!("表情包素材库目录已就绪: {}", path.display()),
            Err(error) => error!("表情包素材库目录不可用，她不会发表情包: {error}"),
        }
    }

    // Redis 只承载可丢失的运行态；连接失败时各模块会继续使用本地兜底。
    redis_store::initialize().await;

    // 群禁言状态已接入 Redis 持久层：重启后恢复，避免 #禁言 静默失效。
    model::utils::restore_group_pause_state().await;

    // 作息状态（睡眠压力、是否睡着、当天抖动、学到的相位）跨重启保留。
    circadian::restore().await;

    if let Err(error) = model::tool_access::initialize().await {
        error!("模型工具初始化失败，工具调用功能暂不可用: {}", error);
    }

    if let Err(error) = redis_store::check_readiness().await {
        panic!("Redis readiness 检查失败，拒绝写入 readiness: {error}");
    }

    // 注册聊天功能宏，定义消息处理函数映射
    let proactive_bot = PluginBuilder::get_runtime_bot();
    if let Err(error) = group_access::initialize(&proactive_bot).await {
        panic!("群聊白名单 PostgreSQL 初始化失败，拒绝写入 readiness: {error}");
    }

    let yunxi_bridge = yunxi::bridge::CoreBridge::start_with_open_loops_and_actions(
        yunxi::identity_store().expect("Yunxi identity store must be initialized before handlers"),
        yunxi::open_loop_store()
            .expect("Yunxi open-loop store must be initialized before handlers"),
        Arc::clone(&proactive_bot),
    );
    yunxi::install_core_bridge(Arc::clone(&yunxi_bridge))
        .expect("Yunxi CoreBridge must be installed exactly once");
    let group_bridge = Arc::clone(&yunxi_bridge);
    let private_bridge = Arc::clone(&yunxi_bridge);
    let group_bot = Arc::clone(&proactive_bot);
    let private_bot = Arc::clone(&proactive_bot);
    let group_message = move |event: Arc<kovi::event::GroupMsgEvent>| {
        let bridge = Arc::clone(&group_bridge);
        let bot = Arc::clone(&group_bot);
        let group_id = event.group_id;
        let ingress_event = Arc::clone(&event);
        let confirmed_data_erasure = event
            .borrow_text()
            .is_some_and(|text| text.trim() == "#删除本群数据 确认")
            && crate::model::utils::is_bot_admin(&bot, event.user_id);
        let data_erasure_token = confirmed_data_erasure
            .then(|| bridge.capture_group_data_erasure(group_id))
            .flatten();
        let handler_token = (!confirmed_data_erasure)
            .then(|| bridge.capture_group_handler(group_id))
            .flatten();
        async move {
            if event.user_id == event.self_id {
                println!(
                    "[INFO] 忽略群聊自发消息回流 (群组: {}, 消息: {})",
                    group_id, event.message_id
                );
                return;
            }
            let (_handler_permit, _data_erasure_permit) = if confirmed_data_erasure {
                let Some(token) = data_erasure_token else {
                    info!("群数据删除已在等待或执行，丢弃重复确认 (群组: {group_id})");
                    return;
                };
                let Some(permit) = token.enter().await else {
                    info!("群数据删除确认 epoch 已推进，停止执行 (群组: {group_id})");
                    return;
                };
                (None, Some(permit))
            } else {
                let Some(token) = handler_token else {
                    info!("群数据删除屏障期间丢弃入站 (群组: {group_id})");
                    return;
                };
                let Some(permit) = token.enter().await else {
                    info!("群数据删除 epoch 已推进，丢弃旧入站 (群组: {group_id})");
                    return;
                };
                (Some(permit), None)
            };
            if bridge.is_group_blocked(group_id) {
                info!("群数据删除屏障期间丢弃入站 (群组: {group_id})");
                return;
            }
            let core_supported = bridge.supports_group(&event);
            // 入站级副作用：群里刚说过什么。**与这一轮最后归 Host 还是归 Core 无关**——
            // Host 链原先只有"她和这个群的对话"，看不到别人同时在说什么，2026-09-14
            // 23:01 那条 QQ 通知就是在这个盲区里被当成"对我说的"（见 `group_context`
            // 模块头）。通知类消息不记：它不是谁说的话。
            {
                let raw = event.borrow_text().unwrap_or_default();
                if !crate::model::qq_reply_notice(&event.message, raw) {
                    crate::model::note_group_message(
                        group_id,
                        Some(event.message_id),
                        &crate::yunxi::memory_writeback::sender_label(
                            event.sender.card.as_deref(),
                            event.sender.nickname.as_deref(),
                        ),
                        &crate::media_context::compose_inbound_text(raw, &event.message),
                    );
                }
            }
            if !bridge.is_user_blocked(event.user_id) {
                // 入站级副作用：与这一轮最后归 Host 还是归 Core 无关。相处证据
                // 尤其不能挂在 Host 那条路上——"指向她"的消息正是判给 Core 的那批，
                // 挂上去等于这条通道永远不生效（`group.rs` 的注释里有完整来龙去脉）。
                // 判定是后台任务：它不改变这条消息的去向，也不占这一轮的延迟。
                record_group_target_experience(&event);
                if core_supported {
                    // Preserve the Host-era Agent Task observation contract even
                    // when Core traffic is throttled or its queue is full.
                    record_group_message_observation(&event).await;
                }
            }
            // 点名判据在选主之前算一次。这里曾经是"点名概率闸门"的唯一抽签点：
            // 被关系概率拦下的点名按未点名处理，且不计入连发点名封锁。那道门已
            // 于 2026-09-16 按用户口径整个拆掉（"很像概率机器……应该是她回复前
            // 默认调用工具查询那个人的好感度"），现在**点名就是点名**：谁被 @
            // 或正文叫了名字，就按点名对待，关系只作她判断的依据。
            let sender_is_admin = crate::model::utils::is_bot_admin(&bot, event.user_id);
            let directly_addressed = crate::yunxi::bridge::group_message_directly_addressed(&event);
            let inbound_text = event.borrow_text().unwrap_or_default().to_owned();
            let has_image = event.message.iter().any(|segment| segment.type_ == "image");
            let explicit_count = crate::yunxi::bridge::group_message_requests_explicit_batch(
                &event.message,
                &inbound_text,
            );
            let defer_side_work =
                if directly_addressed && !sender_is_admin && !has_image && !explicit_count {
                    let gap_secs = crate::config::get()
                        .group_interjection()
                        .effective_addressed_reply_gap_secs();
                    let snapshot = crate::model::group_reply_budget_snapshot(
                        group_id,
                        gap_secs,
                        crate::model::reply_budget_class(true, false),
                    )
                    .await;
                    crate::quiet_judge::addressed_group_side_work_waits_for_the_gap(
                        false,
                        true,
                        false,
                        false,
                        false,
                        snapshot.gap_remaining_ms,
                        snapshot.replies_in_window >= snapshot.rate_limit,
                    )
                } else {
                    false
                };
            if !defer_side_work {
                crate::quiet_judge::judge_group_inbound_now(
                    group_id,
                    event.user_id,
                    &inbound_text,
                    directly_addressed,
                )
                .await;
            }
            if core_supported
                && should_suppress_core_group_message(&event, &bot, directly_addressed).await
            {
                if defer_side_work {
                    crate::quiet_judge::judge_group_inbound_now(
                        group_id,
                        event.user_id,
                        &inbound_text,
                        directly_addressed,
                    )
                    .await;
                }
                println!(
                    "[INFO] Core 群聊入站流量已抑制 (群组: {}, 用户: {})",
                    group_id, event.user_id
                );
                return;
            }
            // 连发点名封锁也要在选主之前判：被它拦下的消息不该再走 Host 那条
            // 可见回复权限。只认真正的点名（at / 正文叫名字）——纯引用她那一支
            // 由 Host 链路在同一条消息上判，`!locally_addressed` 保证不重复计数。
            if directly_addressed
                && !sender_is_admin
                && suppress_repeat_direct_trigger(group_id, event.user_id).await
            {
                if defer_side_work {
                    crate::quiet_judge::judge_group_inbound_now(
                        group_id,
                        event.user_id,
                        &inbound_text,
                        directly_addressed,
                    )
                    .await;
                }
                return;
            }
            let group_paused = crate::model::utils::is_group_paused(group_id).await;
            // 接续分支：她正在跟这个人对话，这条既没 @ 也没引用，是接着往下说。
            // 这里先走完成度合批——"说完了没"决定等不等，而不是固定时间窗；
            // 攒够一轮（或对方停手）后再作为一个可见回合交给 Core。
            if core_supported
                && !group_paused
                && !bridge.is_user_blocked(event.user_id)
                && !crate::quiet_commitment::qq_person_is_quiet(Some(group_id), event.user_id)
                && !crate::quiet_commitment::qq_group_is_quiet(group_id)
                && crate::model::group_conversation_focus_user_now(group_id, event.user_id)
                && crate::yunxi::bridge::group_message_is_plain_continuation(&event)
            {
                if defer_side_work {
                    crate::quiet_judge::judge_group_inbound_now(
                        group_id,
                        event.user_id,
                        &inbound_text,
                        directly_addressed,
                    )
                    .await;
                }
                record_group_continuation_cooling(&event).await;
                queue_group_continuation(&event, &bot, &bridge).await;
                return;
            }
            let group_decision = bridge.classify_group(&event, group_paused, sender_is_admin);
            if group_decision.handling.ingress_route()
                == yunxi::bridge::GroupIngressRoute::IntentionalSilence
            {
                // 暂停群里的非管理员、且不是 # 命令：故意不回。
                // 记一份观察给 Core，不进旧聊天路径，也不当成投递失败。
                if !bridge.is_user_blocked(event.user_id) {
                    let _ = bridge
                        .enqueue_group_observation(&ingress_event, group_decision.ambient_kind);
                }
                info!(
                    "暂停群的非管理员消息保持静默 (群组: {}, 用户: {})",
                    group_id, event.user_id
                );
                return;
            }
            if group_decision.handling == yunxi::bridge::GroupCoreHandling::Observe {
                // Un-addressed group text is observed AND may occasionally be
                // answered by the host's group_interjection sampler. Routing it
                // through the host handler (rather than only the Core
                // observe-only channel) is what lets the low-frequency
                // interjection path run — previously that path was skipped, so
                // she never replied unless @-ed.
                let admission = ConversationCoordinator::begin_incoming(
                    crate::model::ReplyScope::Group(group_id),
                )
                .await;
                if !bridge.is_user_blocked(event.user_id) {
                    // Preserve the Host-era observation contract (used by agent
                    // tasks) and let the interjection sampler run.
                    //
                    // **这一条正是采样器的结论**（没抽中/还没攒够 ⇒ 只观察），
                    // 所以把结论一起带走：反事实读数要按 event_id 对到"哪条规则挡下的"。
                    let _ = bridge
                        .enqueue_group_observation(&ingress_event, group_decision.ambient_kind);
                    if defer_side_work {
                        crate::quiet_judge::judge_group_inbound_now(
                            group_id,
                            event.user_id,
                            &inbound_text,
                            directly_addressed,
                        )
                        .await;
                    }
                    group_message_event_after_ingress(event, bot, admission).await;
                } else if defer_side_work {
                    crate::quiet_judge::judge_group_inbound_now(
                        group_id,
                        event.user_id,
                        &inbound_text,
                        directly_addressed,
                    )
                    .await;
                }
                ConversationCoordinator::abandon_incoming(admission).await;
                return;
            }
            let core_supports_event =
                group_decision.handling == yunxi::bridge::GroupCoreHandling::Decide;
            let (owner, admission) = select_message_owner_with_async_admission_policy(
                core_supports_event,
                || async move {
                    ConversationCoordinator::begin_incoming(crate::model::ReplyScope::Group(
                        group_id,
                    ))
                    .await
                },
                |admission| {
                    admission.active_reply_preserved && !group_decision.explicit_batch_request
                },
                |admission| {
                    bridge.enqueue_group_reliably(
                        &ingress_event,
                        *admission,
                        group_decision.planner_attention_requested,
                        group_decision.ambient_kind,
                        // 静默门控要给管理员留通道，而 Core 侧只有 PersonId、
                        // 无法自己判管理员；在这里把结论带进去。
                        sender_is_admin,
                        defer_side_work,
                    )
                },
            )
            .await;
            if owner == MessageOwner::Host {
                if defer_side_work {
                    crate::quiet_judge::judge_group_inbound_now(
                        group_id,
                        event.user_id,
                        &inbound_text,
                        directly_addressed,
                    )
                    .await;
                }
                if !bridge.is_user_blocked(event.user_id) {
                    // Core observes unsupported events while the Host keeps the
                    // only visible reply permission for them.
                    let _ = bridge
                        .enqueue_group_observation(&ingress_event, group_decision.ambient_kind);
                    if let Err(error) = bridge.flush_group_collisions(&ingress_event).await {
                        kovi::log::warn!(
                            "Yunxi group collision flush failed before Host handling: {error}"
                        );
                    }
                    group_message_event_after_ingress(event, bot, admission).await;
                }
                // The erasure barrier can close after owner selection. Host
                // still owns the admission in that race and must release it.
                ConversationCoordinator::abandon_incoming(admission).await;
            } else if owner == MessageOwner::Dropped {
                if defer_side_work {
                    crate::quiet_judge::judge_group_inbound_now(
                        group_id,
                        event.user_id,
                        &inbound_text,
                        directly_addressed,
                    )
                    .await;
                }
                kovi::log::error!(
                    "Yunxi Core visible group event was not admitted: group_id={} user_id={} message_id={} action=drop",
                    group_id,
                    event.user_id,
                    event.message_id,
                );
                ConversationCoordinator::abandon_incoming(admission).await;
            }
        }
    };
    let private_message = move |event: Arc<kovi::event::PrivateMsgEvent>| {
        let bridge = Arc::clone(&private_bridge);
        let bot = Arc::clone(&private_bot);
        let user_id = event.user_id;
        let confirmed_data_erasure = event
            .borrow_text()
            .is_some_and(|text| text.trim() == "#删除我的数据 确认");
        let data_erasure_token = confirmed_data_erasure
            .then(|| bridge.capture_private_data_erasure(user_id))
            .flatten();
        let handler_token = (!confirmed_data_erasure)
            .then(|| bridge.capture_private_handler(user_id))
            .flatten();
        let core_supports_event = bridge.handles_private(&event);
        async move {
            if event.user_id == event.self_id {
                println!(
                    "[INFO] 忽略私聊自发消息回流 (用户: {}, 消息: {})",
                    user_id, event.message_id
                );
                return;
            }
            if confirmed_data_erasure {
                let admission = ConversationCoordinator::begin_incoming(
                    crate::model::ReplyScope::Private(user_id),
                )
                .await;
                let Some(token) = data_erasure_token else {
                    info!("私聊数据删除已在等待或执行，丢弃重复确认 (用户: {user_id})");
                    ConversationCoordinator::abandon_incoming(admission).await;
                    return;
                };
                let Some(_permit) = token.enter().await else {
                    info!("私聊数据删除确认已过期，停止执行 (用户: {user_id})");
                    ConversationCoordinator::abandon_incoming(admission).await;
                    return;
                };
                private_message_event_after_ingress(event, bot, admission).await;
                ConversationCoordinator::abandon_incoming(admission).await;
                return;
            }
            let Some(token) = handler_token else {
                info!("私聊数据删除屏障期间丢弃入站 (用户: {user_id})");
                return;
            };
            let Some(_permit) = token.enter().await else {
                info!("私聊数据删除 epoch 已推进，丢弃旧入站 (用户: {user_id})");
                return;
            };
            if bridge.is_user_blocked(user_id) {
                info!("私聊数据删除屏障期间丢弃入站 (用户: {user_id})");
                return;
            }
            crate::yunxi::events::note_host_self_id(event.self_id);
            // 入站级副作用：与这一轮最后归 Host 还是归 Core 无关。普通私聊文本归
            // Core，而 Core 那条路既不跑语义理解也没有相处证据通道，所以在入站这里
            // 补一次判据——否则私聊（信号最强的那条路）对关系与情绪完全没有输入。
            // 判定是后台任务：不改变消息去向，也不占这一轮延迟。
            record_private_target_experience(&event);
            crate::quiet_judge::judge_inbound_text(
                None,
                user_id,
                event.borrow_text().unwrap_or_default(),
                true,
                false,
            )
            .await;
            // 正在**和这个人通话**时，他在聊天窗口打的字进电话：由通话会话用语音回。
            //
            // 不这么做就会出现"电话里沉默、聊天窗口里却在说话"的割裂——2026-09-16
            // 用户实操时连着打了两次，第二次直接说"别发聊天说，在电话里说"，而她当时
            // 只能在聊天里回（还发了一条语音消息）。只接管**纯文本**（图片、语音、表情
            // 没法"说"）与**非命令**（`#…` 是控制指令，照常走原路）；送不进电话时也
            // 照常走文字，宁可回一条文字也不要把它吞掉。
            if !confirmed_data_erasure
                && event.message.iter().all(|segment| segment.type_ == "text")
                && let Some(text) = event.borrow_text()
                && !text.trim_start().starts_with('#')
                && crate::qq_call::deliver_typed_line(user_id, text)
            {
                info!("私聊文本已交给通话，电话里回 (用户: {user_id})");
                return;
            }
            let (owner, admission) = select_message_owner_with_async_admission_policy(
                core_supports_event,
                || async move {
                    ConversationCoordinator::begin_incoming(crate::model::ReplyScope::Private(
                        user_id,
                    ))
                    .await
                },
                private_routes_to_host,
                |admission| bridge.enqueue_private_reliably(&event, *admission),
            )
            .await;
            if owner == MessageOwner::Host {
                if !bridge.is_user_blocked(user_id) {
                    let _ = bridge.enqueue_private_observation(&event);
                    if let Err(error) = bridge.flush_private_collisions(&event).await {
                        kovi::log::warn!(
                            "Yunxi private collision flush failed before Host handling: {error}"
                        );
                    }
                    private_message_event_after_ingress(event, bot, admission).await;
                }
                // A concurrently-started erasure may block the Host handler after
                // owner selection; the reservation cannot be left to expire.
                ConversationCoordinator::abandon_incoming(admission).await;
            } else if owner == MessageOwner::Dropped {
                kovi::log::error!(
                    "Yunxi Core visible private event was not admitted: user_id={} message_id={} action=drop",
                    user_id,
                    event.message_id,
                );
                ConversationCoordinator::abandon_incoming(admission).await;
            }
        }
    };

    // 作息门（`circadian`）包在原处理器外面：睡着时消息先收着不回，醒来再挑着回。
    // 原处理器一个字没改；醒后重放就是把原事件再交给它。
    let group_message = Arc::new(group_message);
    let private_message = Arc::new(private_message);
    let gated_group_message = {
        let bridge = Arc::clone(&yunxi_bridge);
        let bot = Arc::clone(&proactive_bot);
        move |event: Arc<kovi::event::GroupMsgEvent>| {
            let inner = Arc::clone(&group_message);
            let bridge = Arc::clone(&bridge);
            let bot = Arc::clone(&bot);
            async move {
                if surf_entry::claims_group(event.group_id) {
                    surf_entry::on_group_message(&bot, &bridge, &event).await;
                    return;
                }
                if event.user_id == event.self_id {
                    return (*inner)(event).await;
                }
                let text = event.borrow_text().unwrap_or_default();
                let inbound = circadian::Inbound {
                    scope: circadian::Scope::Group(event.group_id),
                    sender: event.user_id,
                    sender_is_owner: crate::model::utils::is_bot_admin(&bot, event.user_id),
                    must_reply: crate::yunxi::bridge::group_message_directly_addressed(&event),
                    command: text.trim_start().starts_with('#'),
                };
                let observe: circadian::Observe = {
                    let event = Arc::clone(&event);
                    Box::new(move || {
                        let raw = event.borrow_text().unwrap_or_default();
                        if !crate::model::qq_reply_notice(&event.message, raw) {
                            crate::model::note_group_message(
                                event.group_id,
                                Some(event.message_id),
                                &crate::yunxi::memory_writeback::sender_label(
                                    event.sender.card.as_deref(),
                                    event.sender.nickname.as_deref(),
                                ),
                                &crate::media_context::compose_inbound_text(raw, &event.message),
                            );
                        }
                        if !bridge.is_user_blocked(event.user_id) {
                            let _ = bridge.enqueue_group_observation(&event, None);
                        }
                    })
                };
                let replay: circadian::Replay = {
                    let inner = Arc::clone(&inner);
                    let event = Arc::clone(&event);
                    Box::new(move || Box::pin(async move { (*inner)(event).await }))
                };
                if circadian::admit(inbound, observe, replay) == circadian::Admission::Pass {
                    (*inner)(event).await;
                }
            }
        }
    };
    let gated_private_message = {
        let bridge = Arc::clone(&yunxi_bridge);
        let bot = Arc::clone(&proactive_bot);
        move |event: Arc<kovi::event::PrivateMsgEvent>| {
            let inner = Arc::clone(&private_message);
            let bridge = Arc::clone(&bridge);
            let bot = Arc::clone(&bot);
            async move {
                if surf_entry::claims_private(event.user_id, || {
                    bot.get_main_admin()
                        .ok()
                        .map(|id| id.to_string())
                        .unwrap_or_default()
                }) {
                    surf_entry::on_private_message(&bot, &bridge, &event).await;
                    return;
                }
                if event.user_id == event.self_id {
                    return (*inner)(event).await;
                }
                let text = event.borrow_text().unwrap_or_default();
                let inbound = circadian::Inbound {
                    scope: circadian::Scope::Private(event.user_id),
                    sender: event.user_id,
                    sender_is_owner: crate::model::utils::is_bot_admin(&bot, event.user_id),
                    must_reply: true,
                    command: text.trim_start().starts_with('#'),
                };
                let observe: circadian::Observe = {
                    let event = Arc::clone(&event);
                    Box::new(move || {
                        if !bridge.is_user_blocked(event.user_id) {
                            let _ = bridge.enqueue_private_observation(&event);
                        }
                    })
                };
                let replay: circadian::Replay = {
                    let inner = Arc::clone(&inner);
                    let event = Arc::clone(&event);
                    Box::new(move || Box::pin(async move { (*inner)(event).await }))
                };
                if circadian::admit(inbound, observe, replay) == circadian::Admission::Pass {
                    (*inner)(event).await;
                }
            }
        }
    };
    // 注册群聊消息处理器
    PluginBuilder::on_group_msg(gated_group_message);
    // 注册私聊消息处理器
    PluginBuilder::on_private_msg(gated_private_message);

    // 插件启动即启动主动消息循环，不需要等待第一条群聊或私聊事件。
    let recall_bot = Arc::clone(&proactive_bot);
    PluginBuilder::on_notice({
        move |event| {
            let bot = Arc::clone(&recall_bot);
            async move {
                recall_notice_event(Arc::clone(&event), bot).await;
                poke::handle_notice(event).await;
            }
        }
    });
    if legacy_engine()
        && proactive_chat::startup::get_or_create_proactive_manager_with_bridge(Some(Arc::clone(
            &yunxi_bridge,
        )))
        .await
        .is_some()
    {
        info!("主动消息管理器已启动");
    }

    // 确保后台任务只启动一次
    if BACKGROUND_TASK_STARTED
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        let reminder_bot = Arc::clone(&proactive_bot);
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            reminders::start_scheduler(reminder_bot).await;
        });
        // surf 的 60 秒循环自己判断 engine 和 stage。legacy（以及 stage=off）
        // 每次 tick 在拿会话锁之前返回，也不经 OneBot 发消息。
        surf_entry::spawn_background(Arc::clone(&proactive_bot));
        kovi::tokio::spawn(async move {
            if legacy_engine() {
                circadian::run_loop().await;
            }
        });

        let world_sensor_bot = Arc::clone(&proactive_bot);
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            world_sensors::start_scheduler(world_sensor_bot).await;
        });

        // World Model v4 只喂 legacy 链路；surf 有自己的 ctx/purpose 组装。
        // 持久化是独立策略，失败也不阻塞对话。
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            yunxi::world_model::persistence_loop().await;
        });

        // World Model runtime status (observability only; the runtime itself
        // is fed from inbound events and world facts).
        if legacy_engine() {
            println!("[INFO] World Model v4 已启用");
        }
        if let Some((burst, per_hour)) = config::shadow_ask_limits()
            && let Some(warning) = config::shadow_probe_off_warning(burst, per_hour)
        {
            eprintln!("[WARN] {warning}");
        }

        let agent_task_bot = Arc::clone(&proactive_bot);
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            agent_tasks::start_scheduler(agent_task_bot).await;
        });

        let agent_run_bot = Arc::clone(&proactive_bot);
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            agent_runs::start_scheduler(agent_run_bot).await;
        });

        // QQ 语音通话调度器（配置门控；关闭时不创建桥客户端）。
        let qq_call_bot = Arc::clone(&proactive_bot);
        kovi::tokio::spawn(async move {
            qq_call::start_scheduler(qq_call_bot).await;
        });

        // 情绪漂移也只服务 legacy：surf 的节奏由 pacing/wake 自己算。
        // 主动聊天循环由 startup 模块单独管理（同样按引擎关门）。
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            // 定期执行自然情绪变化
            loop {
                if let Err(e) = mood_system::MOOD_SYSTEM.natural_mood_drift().await {
                    error!("自然情绪变化失败: {}", e);
                }

                let check_interval = config::get().mood().natural_drift_check_secs();
                kovi::tokio::time::sleep(kovi::tokio::time::Duration::from_secs(check_interval))
                    .await;
            }
        });

        // 群聊/私聊 waiting room 看门狗。
        //
        // 排队只在"有在途回合"时发生，排空由那个回合收尾时触发；但 Core 链路
        // 收尾、panic、取消都不走那条路径，队列一旦漏掉就会自锁：队列非空 →
        // 后面每条本该回的消息继续排队 → 永远没人排空（线上 2026-09-14 18:33
        // 主群静了四分多钟，journal 里"排队"8 次、"排空"0 次）。这里每
        // `traffic.window_drain_sweep_secs` 扫一遍"队列非空却没人管"的会话补踢
        // 一次。整轮加超时：看门狗自己卡住就等于没有看门狗（记忆向量回填那条
        // 循环上踩过同一个坑），超时只丢这一轮，下一轮照常。
        let window_drain_bot = Arc::clone(&proactive_bot);
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            loop {
                // 下限兜一层：配置校验已经拒绝 0，但这里再夹一次，避免任何
                // 热重载路径把它变成 0 之后这条循环变成空转。
                let sweep_secs = config::get().traffic().window_drain_sweep_secs().max(5);
                kovi::tokio::time::sleep(kovi::tokio::time::Duration::from_secs(sweep_secs)).await;
                let sweep = async {
                    sweep_group_window_queues(&window_drain_bot).await;
                    sweep_private_window_queues(&window_drain_bot).await;
                    // 影子档：把"停在同一步太久"的回合写成一行 `[STALL] shadow=true`，
                    // 不做任何回收动作。它是给自动回收攒判据的（阈值见 traffic.
                    // turn_stall_secs / turn_reclaim_secs），写成 0 即关闭。
                    let traffic = config::get().traffic().clone();
                    // 硬性时长上限（默认关闭）：一轮活得太久就判死这一轮，把支配权交回去。
                    // 它**不依赖影子档阈值**，判据是"活了多久"而不是"多久没推进"，
                    // 所以放在最前面——超时的那一轮往往正是"每一步都慢慢动、整轮早就废了"，
                    // 那种形态影子档不会报警。
                    let deadline_secs = traffic.turn_deadline_secs();
                    if deadline_secs > 0 {
                        let reclaimed = model::waiting_room::reclaim_expired(deadline_secs).await;
                        if reclaimed > 0 {
                            println!(
                                "[INFO] waiting room 超时回收完成：{reclaimed} 个回合超过 {deadline_secs} 秒上限被回收"
                            );
                        }
                    }
                    let stall_secs = traffic.turn_stall_secs();
                    if stall_secs > 0 {
                        let stall_after = std::time::Duration::from_secs(stall_secs);
                        let reclaim_after =
                            std::time::Duration::from_secs(traffic.turn_reclaim_secs());
                        model::waiting_room::scan_shadow(stall_after, reclaim_after).await;
                        // 自动回收：默认关闭（`traffic.turn_reclaim_enabled`）。它做的事
                        // 和后台那个手动按钮完全一样，只是由看门狗按同一套判据执行——
                        // 打开前先确认影子档的 `would_reclaim=true` 没有误报。
                        if traffic.turn_reclaim_enabled() {
                            let reclaimed =
                                model::waiting_room::reclaim_stalled(stall_after, reclaim_after)
                                    .await;
                            if reclaimed > 0 {
                                println!(
                                    "[INFO] waiting room 自动回收完成，本轮处理 {reclaimed} 个卡住的会话"
                                );
                            }
                        }
                    } else if traffic.turn_reclaim_enabled() {
                        // 影子档关了却打开了自动回收：判据的阈值来自影子档配置，
                        // 这时没有判据可用，只能不打点也不回收——但要说出来，
                        // 免得配置写着 true 却什么都不发生。
                        eprintln!(
                            "[WARN] traffic.turn_reclaim_enabled 已打开，但 turn_stall_secs=0：\
                             没有判定阈值，自动回收不会生效"
                        );
                    }
                };
                if kovi::tokio::time::timeout(
                    kovi::tokio::time::Duration::from_secs(WINDOW_DRAIN_SWEEP_TIMEOUT_SECS),
                    sweep,
                )
                .await
                .is_err()
                {
                    eprintln!(
                        "[WARN] waiting room 看门狗超时（{WINDOW_DRAIN_SWEEP_TIMEOUT_SECS} 秒未返回），下一轮继续"
                    );
                }
            }
        });

        kovi::tokio::spawn(async move {
            let mut health_checker = health_check::HealthChecker::new();
            health_checker.start_health_monitoring().await;
        });

        // 记忆向量回填（口径 3，2026-09-16）。
        //
        // 这曾是**两条**循环：一条补 legacy 表，一条补 Core。legacy 表退役后只剩这一条
        // ——生产回复路径读的是 `yunxi_memories`，而迁移进来的 3600 多条历史记忆一条
        // 向量都没有，不回填的话语义检索就只能看见新记忆（独立保留语义检索的意义就没了）。
        //
        // 单独跑一条**快**循环而不是并进每日维护：回填 1000 条按批 128 算要八天。
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            let mut consecutive_failures = 0_u32;
            let mut first_tick = true;
            loop {
                let delay = if first_tick { 45 } else { 300 };
                first_tick = false;
                kovi::tokio::time::sleep(kovi::tokio::time::Duration::from_secs(delay)).await;
                let Some(store) = yunxi::memory_store() else {
                    continue;
                };
                // 与上面同一条看门狗：嵌入服务活锁时不能让这条循环永远停在 await 上。
                let outcome = kovi::tokio::time::timeout(
                    kovi::tokio::time::Duration::from_secs(120),
                    store.backfill_embeddings(),
                )
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("回填超时（120 秒未返回）")));
                match outcome {
                    Ok(_) => consecutive_failures = 0,
                    Err(error) => {
                        consecutive_failures += 1;
                        if consecutive_failures == 1 || consecutive_failures.is_multiple_of(12) {
                            eprintln!(
                                "[ERROR] Core 记忆向量回填失败（连续 {consecutive_failures} 次）: {error}"
                            );
                        }
                    }
                }
            }
        });

        // **定期记忆维护只剩 Core 这一条。** 这里以前还有一次
        // `MEMORY_MANAGER.compact_memories()`（去重 + 保留期 + 写回旧表快照）；
        // 旧表退役后它维护的是一份没有读者的副本，而 Core 的 `cleanup` 早就在同一
        // 个循环里跑（见下）。少一趟全表读写，也少一次"两个库各自清理"的漂移机会。
        kovi::tokio::spawn(async move {
            if !legacy_engine() {
                return;
            }
            loop {
                if let Some(store) = yunxi::memory_store() {
                    match store.cleanup(chrono::Utc::now()).await {
                        Ok(removed) if removed > 0 => {
                            info!("Yunxi Core 记忆清理完成，移除 {} 条", removed);
                        }
                        Ok(_) => {}
                        Err(error) => error!("Yunxi Core 记忆清理失败: {}", error),
                    }
                }
                match sticker_memory::compact_expired().await {
                    Ok(removed) if removed > 0 => {
                        info!("过期表情标签清理完成，移除 {} 条", removed);
                    }
                    Ok(_) => {}
                    Err(error) => error!("定期表情标签清理失败: {}", error),
                }
                match agent_runtime::compact_expired().await {
                    Ok(removed) if removed > 0 => {
                        info!("过期角色目标清理完成，移除 {} 条", removed);
                    }
                    Ok(_) => {}
                    Err(error) => error!("定期角色目标清理失败: {}", error),
                }
                match agent_tasks::compact_expired().await {
                    Ok(removed) if removed > 0 => {
                        info!("过期跨群问答任务清理完成，移除 {} 条", removed);
                    }
                    Ok(_) => {}
                    Err(error) => error!("定期跨群问答任务清理失败: {}", error),
                }
                match agent_runs::compact_expired().await {
                    Ok(removed) if removed > 0 => {
                        info!("过期 Agent Run 清理完成，移除 {} 条", removed);
                    }
                    Ok(_) => {}
                    Err(error) => error!("定期 Agent Run 清理失败: {}", error),
                }
                if let Some(store) = yunxi::mind_store() {
                    match store.cleanup(chrono::Utc::now()).await {
                        Ok(removed) if removed > 0 => {
                            info!("Yunxi Mind 过期状态清理完成，移除 {} 条", removed);
                        }
                        Ok(_) => {}
                        Err(error) => error!("Yunxi Mind 定期清理失败: {}", error),
                    }
                }
                if let Some(store) = yunxi::identity_store() {
                    let retention = config::get().memory().retention_days().max(7);
                    match store
                        .cleanup_expired_message_mappings(chrono::Utc::now(), retention)
                        .await
                    {
                        Ok(removed) if removed > 0 => {
                            info!("Yunxi 消息映射清理完成，移除 {} 条", removed);
                        }
                        Ok(_) => {}
                        Err(error) => error!("Yunxi 消息映射清理失败: {}", error),
                    }
                }
                // P0 上线请求审计：与回放账本同批清理。
                match yunxi::prune_wire_audits().await {
                    Ok(removed) if removed > 0 => {
                        info!("上线请求审计清理完成，移除 {} 条", removed);
                    }
                    Ok(_) => {}
                    Err(error) => warn!("上线请求审计清理失败: {error}"),
                }
                // P0 回放账本：按保留期清理（训练数据不是事实来源，保留期比记忆短）。
                match yunxi::prune_turn_replays().await {
                    Ok(removed) if removed > 0 => {
                        info!("回合回放账本清理完成，移除 {} 条", removed);
                    }
                    Ok(_) => {}
                    Err(error) => warn!("回合回放账本清理失败: {error}"),
                }
                // 第 2 步的对话语料：同样按保留期老去。它是训练数据，
                // 而"训练数据不是事实来源"这条已经写在另外三张日志上。
                match yunxi::prune_dialogue_samples().await {
                    Ok(removed) if removed > 0 => {
                        info!("对话语料清理完成，移除 {} 条", removed);
                    }
                    Ok(_) => {}
                    Err(error) => warn!("对话语料清理失败: {error}"),
                }
                // P0 门禁：判据不是"清理函数说了什么"，而是**清理之后库长什么样**。
                // 清理全是 best-effort，静默失效时没有任何东西会变红——这一段就是
                // 那个变红的地方（计划 §7.2 / §8.3 D1）。
                match yunxi::record_hygiene_verdicts().await {
                    Ok((_, failing)) if failing.is_empty() => {}
                    Ok((recorded, alerts)) => {
                        // 门禁结果进日志，不能只躺在库里：没人会去看库。
                        // **`Fail` 与 `Inconclusive` 分开报**：前者是"数据出事了"，
                        // 后者是"这一轮判不了"——要采取的行动完全不同。
                        // 合成一句"未通过"会让判不了在日志里长得像出事了。
                        log_gate_alerts(&alerts, recorded);
                    }
                    Err(error) => warn!("记忆卫生门禁判定失败: {error}"),
                }
                // 零提示词闸门（计划 §6 / 第 2 步）：读的是**线上账本**，
                // 所以它回答的是"生产请求里到底还剩几条人写的指令"，不是源码里数常量。
                match yunxi::record_prompt_verdicts().await {
                    Ok((recorded, alerts, progress)) => {
                        log_gate_alerts(&alerts, recorded);
                        // 进度按 INFO 报：退役到零不做成门禁（长期红着的门等于没人看的门）。
                        // `None` = 这一窗口没有请求，进度无从谈起——**不能报成"全部退役"**。
                        //
                        // 措辞从"不在场"改成"可判退役 / 判不了"：账本从 2026-09-21 起
                        // 记了每一轮走的是哪几条路（`turn_paths`），于是"某条承载点没出现"
                        // 分得成两种——**那条路跑过而它没出现**（可判退役），
                        // 与**那条路压根没跑**（判不了）。§9.50 报"已退役 25 项"而实际 0 项，
                        // 就是因为当时只有前者一个说法。
                        match progress {
                            Some(progress) => info!("{}", progress.describe()),
                            None => info!("零提示词闸门：窗口内没有请求，进度未知"),
                        }
                    }
                    Err(error) => warn!("零提示词闸门判定失败: {error}"),
                }
                // 她的近况：**只报能机械数出来的**（需要标注的指标今天算不出来）。
                // 这一行是那几件只写不读的账本唯一的出口——没有它，
                // "她到底动没动"只能靠人去连库。
                match yunxi::activity_snapshot(7).await {
                    Ok(snapshot) => {
                        info!("{}", snapshot.describe(7));
                        if let Some(headline) = snapshot.headline() {
                            info!("{headline}");
                        }
                    }
                    Err(error) => warn!("近况快照失败: {error}"),
                }
                // **决策覆盖**（第 3 步的门挡住了多少）。放在基线前面：
                // 它回答的是"她有没有被问到"，而那决定了后面那些指标的分母。
                for window in [7_i64, 30] {
                    match yunxi::decision_coverage(window).await {
                        Ok(line) => info!("{line}"),
                        Err(error) => {
                            warn!("决策覆盖（近 {window} 天）失败: {error}")
                        }
                    }
                }
                // **旁听采样的结论分布**（第一道门各挡在哪个理由上）。放在覆盖与对拍
                // 之间：那两行说的是"问没问到她、她怎么答"，这一行说的是
                // "**门是按什么规则挡的**"——出现分歧时要靠它解释。
                info!("{}", yunxi::ambient_gate_tally());
                // **延后晋升的状态**（干跑与真补共用那条管子）。放在对拍前面：
                // 对拍说的是"她怎么答的"，这一行说的是"那条管子还活着吗"。
                info!("{}", yunxi::shadow_promotion_status());
                // **影子对拍**（第 3 步）。紧跟在"有没有问到她"后面：那一行是分母，
                // 这一行是分子——权重怎么答的。没有它，`would_*` 那一列就只是一本
                // 没有读者的账（本仓库最主导的一类缺口）。
                for window in [7_i64, 30] {
                    match yunxi::shadow_agreement(window).await {
                        Ok(lines) => {
                            for line in lines {
                                info!("{line}");
                            }
                        }
                        Err(error) => {
                            warn!("影子对拍（近 {window} 天）失败: {error}")
                        }
                    }
                }
                // **指标基线**（协议 §2 的 12 条）。它与近况快照的分工：那个报
                // "机器转了多少"，这个报"她的行为是什么样、还有哪几条量不出来"。
                //
                // 两个窗口都报（协议要求 7 天与 30 天双窗口）。抽样框只在 7 天窗口
                // 里报一次：三条要人判的指标是逐条复核，给人一份 30 天的抽样框
                // 只会让他不知道该标哪一批。
                for window in [7_i64, 30] {
                    match yunxi::metric_baseline(window).await {
                        Ok((baseline, frame, skipped)) => {
                            info!("{}", baseline.describe());
                            if let Some(headline) = baseline.headline() {
                                info!("{headline}");
                            }
                            if window == 7 {
                                // **筛掉多少要说出来**：筛掉的都是"按定义不会说话的
                                // 记录性事件"（如宿主晚到的解释结果）。这个数一变，
                                // 说明事件构成变了——而 §9.58 那 12 条假样本正是
                                // 没筛掉它们的结果。
                                println!(
                                    "[INFO] 要人判的三条指标抽样框（近 7 天，注意处置×选中动作×理由；\
                                     已筛掉 {skipped} 条按定义不会说话的记录性事件）：{}",
                                    yunxi::eval_metrics::LabelFrame::describe_all(&frame)
                                );
                            }
                        }
                        Err(error) => warn!("指标基线（近 {window} 天）失败: {error}"),
                    }
                }
                yunxi::observe_mind_maintenance_tick();
                let interval = config::get().memory().maintenance_interval_secs();
                kovi::tokio::time::sleep(kovi::tokio::time::Duration::from_secs(interval)).await;
            }
        });

        info!("后台任务已启动");
    }

    // 用量记账：先建表，再起周期落库任务。失败只降级成"读不到历史"，
    // 不影响聊天；每次读数前也会 flush 一次，所以界面上的数字是新鲜的。
    match metrics::ensure_schema().await {
        Ok(()) => {
            kovi::tokio::spawn(metrics::run_flush_loop());
        }
        Err(error) => warn!("用量指标表初始化失败，用量卡将只显示本周: {error}"),
    }

    image_caption::log_caption_provider();
    kovi::tokio::spawn(image_caption::run_summary_loop());

    // 管理后台依赖数据库与 Redis 就绪（配置页要写文件、记忆页要读表）。
    // 它自己只监听回环地址并要求 Token，起不来也不该拦住机器人本体。
    admin::spawn(
        &config::get().admin().clone(),
        Some(Arc::clone(&proactive_bot)),
    );

    if let Err(error) = write_ready_marker() {
        panic!("插件初始化完成但无法写入 readiness 标记: {error}");
    }
    info!("Kovi Bot 插件已就绪");
}

fn ready_file_path() -> Option<PathBuf> {
    std::env::var_os("KOVI_READY_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn clear_ready_marker() {
    let Some(path) = ready_file_path() else {
        return;
    };
    if let Err(error) = remove_ready_marker_at(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "[WARN] 清理旧 readiness 标记失败 ({}): {}",
            path.display(),
            error
        );
    }
}

/// 标记文件是**按显式路径**操作的：路径与 revision 都由调用方给出，不读全局环境变量。
/// 这样测试可以直接驱动真实文件，不必 `set_var` 改进程级环境——那在 edition 2024 里是
/// `unsafe`，而且并行测试会互相看见对方塞进去的假 `KOVI_READY_FILE`
/// （`config::runtime_dir()` 就是读它的）。
fn remove_ready_marker_at(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

fn write_ready_marker() -> std::io::Result<()> {
    let Some(path) = ready_file_path() else {
        return Ok(());
    };
    let revision = std::env::var("KOVI_DEPLOY_REVISION").unwrap_or_else(|_| "ready".to_string());
    write_ready_marker_at(&path, revision.trim())
}

fn write_ready_marker_at(path: &Path, revision: &str) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let temp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&temp_path, format!("{revision}\n"))?;
    std::fs::rename(temp_path, path)
}

#[cfg(test)]
mod tests {
    use super::{
        MessageOwner, remove_ready_marker_at, select_message_owner,
        select_message_owner_with_admission_policy,
        select_message_owner_with_async_admission_policy, write_ready_marker_at,
    };
    use crate::yunxi::bridge::EnqueueOutcome;
    use std::cell::Cell;
    use std::fs;

    #[test]
    fn unsupported_messages_stay_on_the_host_path() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        let interrupt_calls = Cell::new(0);
        let enqueue_calls = Cell::new(0);
        let (owner, _) = runtime.block_on(select_message_owner(
            false,
            || async {
                interrupt_calls.set(interrupt_calls.get() + 1);
            },
            |_| {
                enqueue_calls.set(enqueue_calls.get() + 1);
                EnqueueOutcome::Accepted
            },
        ));

        assert_eq!(owner, MessageOwner::Host);
        assert_eq!(interrupt_calls.get(), 1);
        assert_eq!(enqueue_calls.get(), 0);

        let unsupported_interrupt_calls = Cell::new(0);
        let unsupported_enqueue_calls = Cell::new(0);
        let (owner, _) = runtime.block_on(select_message_owner(
            false,
            || async {
                unsupported_interrupt_calls.set(unsupported_interrupt_calls.get() + 1);
            },
            |_| {
                unsupported_enqueue_calls.set(unsupported_enqueue_calls.get() + 1);
                EnqueueOutcome::Accepted
            },
        ));
        assert_eq!(owner, MessageOwner::Host);
        assert_eq!(unsupported_interrupt_calls.get(), 1);
        assert_eq!(unsupported_enqueue_calls.get(), 0);
    }

    #[test]
    fn bridge_rejected_private_events_stay_on_the_host() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        let interrupt_calls = Cell::new(0);
        let enqueue_calls = Cell::new(0);
        let (owner, _) = runtime.block_on(select_message_owner(
            false,
            || async {
                interrupt_calls.set(interrupt_calls.get() + 1);
            },
            |_| {
                enqueue_calls.set(enqueue_calls.get() + 1);
                EnqueueOutcome::Accepted
            },
        ));

        assert_eq!(owner, MessageOwner::Host);
        assert_eq!(interrupt_calls.get(), 1);
        assert_eq!(enqueue_calls.get(), 0);
    }

    #[test]
    fn core_ingress_failure_does_not_fall_back_to_the_host() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        for outcome in [
            EnqueueOutcome::DroppedAtCapacity,
            EnqueueOutcome::SkippedInvalid,
        ] {
            let order = Cell::new(0);
            let (owner, _) = runtime.block_on(select_message_owner(
                true,
                || async {
                    assert_eq!(order.get(), 0);
                    order.set(1);
                },
                |_| {
                    assert_eq!(order.get(), 1);
                    order.set(2);
                    outcome
                },
            ));
            assert_eq!(owner, MessageOwner::Dropped, "{outcome:?}");
            assert_eq!(order.get(), 2, "{outcome:?}");
        }
    }

    #[test]
    fn data_erasure_block_drops_core_private_handling() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        let interrupt_calls = Cell::new(0);
        let enqueue_calls = Cell::new(0);
        let (owner, _) = runtime.block_on(select_message_owner(
            true,
            || async {
                interrupt_calls.set(interrupt_calls.get() + 1);
            },
            |_| {
                enqueue_calls.set(enqueue_calls.get() + 1);
                EnqueueOutcome::Blocked
            },
        ));

        assert_eq!(owner, MessageOwner::Dropped);
        assert_eq!(enqueue_calls.get(), 1);
        assert_eq!(interrupt_calls.get(), 1);
    }

    #[test]
    fn accepted_core_message_has_exactly_one_reply_owner() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        let order = Cell::new(0);
        let enqueue_calls = Cell::new(0);
        let (owner, admission) = runtime.block_on(select_message_owner(
            true,
            || async {
                assert_eq!(order.get(), 0);
                order.set(1);
                42_u8
            },
            |admission| {
                assert_eq!(order.get(), 1);
                assert_eq!(*admission, 42);
                order.set(2);
                enqueue_calls.set(enqueue_calls.get() + 1);
                EnqueueOutcome::Accepted
            },
        ));

        assert_eq!(owner, MessageOwner::Core);
        assert_eq!(admission, 42);
        assert_eq!(order.get(), 2);
        assert_eq!(enqueue_calls.get(), 1);
        assert_ne!(owner, MessageOwner::Host);
    }

    #[test]
    fn active_admission_routes_core_capable_follow_up_to_host_queue() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Group(9_200_004);
            let active = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(active).await);
            let enqueue_calls = Cell::new(0);
            let (owner, admission) = select_message_owner_with_admission_policy(
                true,
                || async { crate::model::ConversationCoordinator::begin_incoming(scope).await },
                |admission| admission.active_reply_preserved,
                |_| {
                    enqueue_calls.set(enqueue_calls.get() + 1);
                    EnqueueOutcome::Accepted
                },
            )
            .await;

            assert_eq!(owner, MessageOwner::Host);
            assert_eq!(enqueue_calls.get(), 0);
            assert!(admission.active_reply_preserved);
            assert!(crate::model::ConversationCoordinator::abandon_incoming(admission).await);
            crate::model::finish(active).await;
        });
    }

    #[test]
    fn explicit_batch_keeps_core_ownership_while_another_reply_is_active() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Group(9_200_005);
            let active = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(active).await);
            let enqueue_calls = Cell::new(0);
            let (owner, admission) = select_message_owner_with_admission_policy(
                true,
                || async { crate::model::ConversationCoordinator::begin_incoming(scope).await },
                // The group ingress supplies this false value for a validated
                // explicit-count command, so it cannot fall through to Host's
                // single-message legacy handler.
                |_| false,
                |_| {
                    enqueue_calls.set(enqueue_calls.get() + 1);
                    EnqueueOutcome::Accepted
                },
            )
            .await;

            assert_eq!(owner, MessageOwner::Core);
            assert_eq!(enqueue_calls.get(), 1);
            assert!(admission.active_reply_preserved);
            assert!(crate::model::ConversationCoordinator::abandon_incoming(admission).await);
            crate::model::finish(active).await;
        });
    }

    /// 显式 batch 在活跃回复期间仍进 Core。生产用的异步选择器必须先交还
    /// `active_incoming`，否则前面的 `begin_outgoing_commit` 会等一个排在自己
    /// 后面的回合（2026-10-21 群 784469488）。
    #[test]
    fn explicit_batch_on_the_core_fifo_detaches_the_active_reservation() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Group(9_841_724);
            let active = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(active).await);
            let enqueue_calls = Cell::new(0);
            let (owner, admission) = select_message_owner_with_async_admission_policy(
                true,
                || async { crate::model::ConversationCoordinator::begin_incoming(scope).await },
                |_| false,
                |_| async {
                    enqueue_calls.set(enqueue_calls.get() + 1);
                    EnqueueOutcome::Accepted
                },
            )
            .await;

            assert_eq!(owner, MessageOwner::Core);
            assert_eq!(enqueue_calls.get(), 1);
            assert!(!admission.active_reply_preserved);
            assert_eq!(admission.ticket, active);
            let outgoing = crate::model::prepare_outgoing(
                active,
                crate::model::outgoing_fingerprint("显式合批不挡发送"),
                crate::model::OutgoingSource::Reply,
            )
            .await
            .expect("活跃回合应能准备出站");
            let committed = kovi::tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::model::begin_outgoing_commit(outgoing),
            )
            .await
            .expect("交还预留后提交不该超过 2 秒");
            assert!(
                committed.is_ok(),
                "显式 batch 进 Core FIFO 之后，前面的回合必须还能提交"
            );
            crate::model::finish(active).await;
            assert!(
                crate::model::mark_active(admission.ticket).await,
                "后续回合仍要能认领同一张票据"
            );
            crate::model::finish(admission.ticket).await;
        });
    }

    /// 2026-10-23 21:45 私聊：图片回合还在进行（活跃回复），`oi` 与 `怎么说？` 先后到。
    /// 两条都必须归 Core、各入队一次、从不落到宿主旧私聊路径；前一轮仍能提交出站。
    #[test]
    fn private_messages_during_an_active_core_turn_stay_on_the_core_fifo() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Private(9_841_726);
            let image_turn = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(image_turn).await);
            let enqueued = std::cell::RefCell::new(Vec::new());
            let mut admissions = Vec::new();
            for text in ["oi", "怎么说？"] {
                let (owner, admission) = select_message_owner_with_async_admission_policy(
                    true,
                    || async { crate::model::ConversationCoordinator::begin_incoming(scope).await },
                    super::private_routes_to_host,
                    |_| async {
                        enqueued.borrow_mut().push(text);
                        EnqueueOutcome::Accepted
                    },
                )
                .await;
                assert_eq!(owner, MessageOwner::Core, "{text} 不能落到宿主旧私聊路径");
                assert!(!admission.active_reply_preserved, "{text} 必须交还活跃预留");
                admissions.push(admission);
            }
            assert_eq!(*enqueued.borrow(), vec!["oi", "怎么说？"], "每条只入队一次");

            let outgoing = crate::model::prepare_outgoing(
                image_turn,
                crate::model::outgoing_fingerprint("图片那一轮的回复"),
                crate::model::OutgoingSource::Reply,
            )
            .await
            .expect("图片回合应能准备出站");
            let committed = kovi::tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::model::begin_outgoing_commit(outgoing),
            )
            .await
            .expect("后到消息进 Core FIFO 后，图片回合的提交不该被挡");
            assert!(committed.is_ok());
            crate::model::finish(image_turn).await;
            for admission in admissions {
                if crate::model::mark_active(admission.ticket).await {
                    crate::model::finish(admission.ticket).await;
                }
            }
        });
    }

    #[test]
    fn private_policy_never_routes_core_capable_messages_to_the_host() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Private(9_841_727);
            let active = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(active).await);
            let admission = crate::model::ConversationCoordinator::begin_incoming(scope).await;
            assert!(admission.active_reply_preserved);
            assert!(!super::private_routes_to_host(&admission));
            assert!(crate::model::ConversationCoordinator::abandon_incoming(admission).await);
            crate::model::finish(active).await;
        });
    }

    /// Host 串行路径在 Core 外面就能释放预留，不能在入队前把预留拆掉。
    #[test]
    fn async_host_path_keeps_the_active_reservation() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Group(9_841_725);
            let active = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(active).await);
            let (owner, admission) = select_message_owner_with_async_admission_policy(
                true,
                || async { crate::model::ConversationCoordinator::begin_incoming(scope).await },
                |admission| admission.active_reply_preserved,
                |_| async { EnqueueOutcome::Accepted },
            )
            .await;

            assert_eq!(owner, MessageOwner::Host);
            assert!(admission.active_reply_preserved);
            assert!(crate::model::ConversationCoordinator::abandon_incoming(admission).await);
            crate::model::finish(active).await;
        });
    }

    #[test]
    fn core_owner_invalidates_the_existing_private_reply_generation() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Private(9_200_001);
            let previous = crate::model::interrupt(scope).await;
            assert!(crate::model::is_current(previous).await);

            let (owner, _) = select_message_owner(
                true,
                || async {
                    let _ = crate::model::interrupt(scope).await;
                },
                |_| EnqueueOutcome::Accepted,
            )
            .await;

            assert_eq!(owner, MessageOwner::Core);
            assert!(!crate::model::is_current(previous).await);
        });
    }

    #[test]
    fn host_owned_ingress_freezes_then_supersedes_prepared_output() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Private(9_200_002);
            let previous = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(previous).await);
            let outgoing = crate::model::prepare_outgoing(
                previous,
                crate::model::outgoing_fingerprint("stale reply"),
                crate::model::OutgoingSource::Reply,
            )
            .await
            .expect("current reply should prepare");
            crate::model::finish(previous).await;

            let (owner, admission) = select_message_owner(
                false,
                || async { crate::model::ConversationCoordinator::begin_incoming(scope).await },
                |_| EnqueueOutcome::Accepted,
            )
            .await;

            assert_eq!(owner, MessageOwner::Host);
            assert_eq!(
                admission.decision,
                crate::model::OutgoingExecutiveDecision::Rewrite
            );
            assert!(admission.frozen_prepared);
            assert!(crate::model::is_current(previous).await);
            let refined = crate::model::ConversationCoordinator::refine_current_incoming(
                admission,
                crate::model::OutgoingExecutiveContext::default(),
            )
            .await
            .expect("Host semantic refinement should remain current");
            assert_eq!(
                refined.decision,
                crate::model::OutgoingExecutiveDecision::Rewrite
            );
            assert!(!crate::model::is_current(previous).await);
            assert!(!crate::model::commit_outgoing(outgoing).await);
            assert_eq!(
                crate::model::test_outgoing_state(outgoing).await,
                Some(crate::model::OutgoingState::Superseded)
            );
        });
    }

    #[test]
    fn owner_selection_returns_the_production_defer_admission() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        runtime.block_on(async {
            let scope = crate::model::ReplyScope::Private(9_200_003);
            let previous = crate::model::interrupt(scope).await;
            assert!(crate::model::mark_active(previous).await);
            let outgoing = crate::model::prepare_outgoing(
                previous,
                crate::model::outgoing_fingerprint("prepared proactive"),
                crate::model::OutgoingSource::Proactive,
            )
            .await
            .expect("proactive output should prepare");
            crate::model::finish(previous).await;

            let (owner, admission) = select_message_owner(
                false,
                || async { crate::model::ConversationCoordinator::begin_incoming(scope).await },
                |_| EnqueueOutcome::Accepted,
            )
            .await;

            assert_eq!(owner, MessageOwner::Host);
            assert_eq!(
                admission.decision,
                crate::model::OutgoingExecutiveDecision::Defer
            );
            assert!(admission.frozen_prepared);
            let refined = crate::model::ConversationCoordinator::refine_current_incoming(
                admission,
                crate::model::OutgoingExecutiveContext::default(),
            )
            .await
            .expect("Host semantic refinement should remain current");
            assert_eq!(
                refined.decision,
                crate::model::OutgoingExecutiveDecision::Defer
            );
            assert!(!crate::model::commit_outgoing(outgoing).await);
        });
    }

    #[test]
    fn tracing_init_is_idempotent_without_a_logger() {
        crate::boot_plugin_logging();
        crate::initialize_tracing();
        crate::boot_plugin_logging();
    }

    #[test]
    fn readiness_marker_contains_the_deployed_revision() {
        // 直接驱动真实文件，不碰进程级环境：并行测试共用同一个进程，
        // `set_var("KOVI_READY_FILE")` 会被 `config::runtime_dir()` 之类的读方看见。
        let path = std::env::temp_dir().join(format!(
            "kovi-ready-{}-{}.txt",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        write_ready_marker_at(&path, "test-revision").expect("应写入 readiness 标记");
        assert_eq!(
            fs::read_to_string(&path).expect("应读取 readiness 标记"),
            "test-revision\n"
        );
        // 覆盖写走的是"临时文件 + rename"：旧 revision 不能残留。
        write_ready_marker_at(&path, "next-revision").expect("应覆写 readiness 标记");
        assert_eq!(
            fs::read_to_string(&path).expect("应读取 readiness 标记"),
            "next-revision\n"
        );
        remove_ready_marker_at(&path).expect("应清理临时标记");
        assert!(!path.exists());
        // 清理必须容忍"本来就不存在"——启动路径无条件先清一次。
        assert!(
            remove_ready_marker_at(&path)
                .expect_err("重复清理应报 NotFound")
                .kind()
                == std::io::ErrorKind::NotFound
        );
    }
}
