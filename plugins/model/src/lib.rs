//! # Kovi Bot Model Plugin
//!
//! 基于 Kovi 框架的 QQ 聊天机器人宿主：记忆存储、管理与运维后台，以及
//! surf 引擎的入站适配。
//!
//! legacy 社交引擎（Core 回合、主动链路、语音/唱歌/通话、提醒、agent run/task、
//! 世界模型、情绪系统等）已于 2026-11 整体退役，仓库里只保留 surf 一条链路。

// surf 的回合状态机嵌得较深，抬一点 rustc 的布局查询上限（编译期常量，不影响运行）。
#![recursion_limit = "256"]

use kovi::PluginBuilder;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tracing::{error, info, warn};

// 配置管理模块
pub mod config;
// surf 与宿主之间唯一的接缝
pub(crate) mod host;
// 自带 Web 管理后台（配置 + 记忆，Token 登录）
mod admin;
// 按日累计的用量记账（管理后台的用量卡要"对比上周"，必须有历史）
mod image_security;
mod metrics;
mod model;
mod public_ip;
mod redis_store;
// surf 引擎的入站适配：唤醒后跑 agent loop，并经现有 OneBot 发送。
mod surf_agent;
mod surf_entry;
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
// 表情包素材库（她自己能发出去的那些图）
pub(crate) mod sticker_library;

#[cfg(feature = "integration-tests")]
#[doc(hidden)]
pub mod test_support {
    use crate::image_security::validate_remote_image_url;
    use crate::redis_store;
    use std::time::Duration;

    pub fn accepts_public_image_url(raw_url: &str) -> bool {
        validate_remote_image_url(raw_url).is_ok()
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
const DATABASE_INIT_MAX_ATTEMPTS: u32 = 8;

/// The workspace `tracing` crate enables the `log` feature, so `tracing::info!` /
/// `warn!` / `error!` from this crate and yunxi-core become ordinary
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
    crate::host::search::install();
    clear_ready_marker();
    // 数据库必须先加载完成，避免第一条消息在存储就绪前被处理。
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

    // 社交引擎只剩 surf。stage 仍是独立的一道门：off 时 surf 不接手会话。
    let stage = crate::config::get().surf_rollout().stage().as_str();
    info!("社交引擎: surf，灰度 stage={stage}（off 不接手）");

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
    // 因此 readiness 失败只告警、不 panic：panic 会让 readiness 文件不落盘、
    // 部署回滚，而机器人本来可以带着内存兜底继续跑（README 的承诺）。
    redis_store::initialize().await;
    if let Err(error) = redis_store::check_readiness().await {
        error!("Redis readiness 检查失败，短期运行态回退到进程内: {error}");
    }

    // 注册聊天功能宏，定义消息处理函数映射。
    let bot = PluginBuilder::get_runtime_bot();
    let group_bot = Arc::clone(&bot);
    let private_bot = Arc::clone(&bot);
    PluginBuilder::on_group_msg(move |event| {
        let bot = Arc::clone(&group_bot);
        async move {
            surf_entry::on_group_message(&bot, &event).await;
        }
    });
    PluginBuilder::on_private_msg(move |event| {
        let bot = Arc::clone(&private_bot);
        async move {
            surf_entry::on_private_message(&bot, &event).await;
        }
    });

    // 确保后台任务只启动一次
    if BACKGROUND_TASK_STARTED
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        // surf 的 60 秒循环自己判断 stage；off 时在拿会话锁之前返回。
        surf_entry::spawn_background(Arc::clone(&bot));
        surf_entry::spawn_workshop_watch(Arc::clone(&bot));

        info!("后台任务已启动");
    }

    // 用量记账：legacy 数据面退役后不再建表/起 flush 循环（当前用量走
    // surf_token_daily，由 /api/surf/state 读取）。需要旧表时设 KOVI_LEGACY_STORES=1。
    if yunxi::legacy_stores_enabled() {
        match metrics::ensure_schema().await {
            Ok(()) => {
                kovi::tokio::spawn(metrics::run_flush_loop());
            }
            Err(error) => warn!("用量指标表初始化失败，用量卡将只显示本周: {error}"),
        }
    } else {
        info!("legacy 用量表已退役，跳过建表与 flush 循环");
    }

    // 管理后台依赖数据库与 Redis 就绪（配置页要写文件、记忆页要读表）。
    // 它自己只监听回环地址并要求 Token，起不来也不该拦住机器人本体。
    admin::spawn(&config::get().admin().clone(), Some(Arc::clone(&bot)));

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
