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
// QQ 实时语音通话：轮询 NapCat AV 桥，音频走隔离的 PulseAudio 设备。
mod qq_call;
// 以 QQ 语音消息的形式说话（qq_send_voice 的宿主实现）。
mod qq_voice;
// 入站消息段 → 人眼看到的文本（@昵称、[图片]、[表情12]）。
mod qq_render;
mod redis_store;
// 本机语音服务客户端（ASR + TTS），通话与语音消息共用。
mod speech;
// surf 引擎的入站适配：唤醒后跑 agent loop，并经现有 OneBot 发送。
mod surf_agent;
mod surf_entry;
mod surf_memory;
pub(crate) mod yunxi;

/// kovi 的插件访问控制会在事件进入插件**之前**按 `kovi.plugin.toml` 的名单过滤；
/// 群/好友白名单的真正来源是数据库（`kovi_bot_authorized_*` 与 surf 的
/// `surf_access_list`）。legacy 引擎退役时，把「启动时把这些名单写回 kovi 运行时
/// 访问控制」那一步一并删掉了，而配置文件里 `groups = []`——于是 2026-11-04 00:09
/// 之后所有群消息在到达插件前就被 kovi 挡掉（11-03 还有 576 条 `[surf] group:`，
/// 11-04 只剩 4 条）。这里在注册 handler 之前补回来。
///
/// `Changes` 是整份替换，所以静态名单、DB 名单、surf 名单与主/副管理员必须一起
/// 写回；少写任何一类，那一类消息就会被挡在门外。
async fn sync_plugin_access_lists(bot: &kovi::RuntimeBot) {
    let plugin = PluginBuilder::get_plugin_name();
    let mut groups = std::collections::BTreeSet::new();
    let mut friends = std::collections::BTreeSet::new();
    if let Ok(infos) = bot.get_plugin_info()
        && let Some(info) = infos.into_iter().find(|info| info.name == plugin)
    {
        groups.extend(info.access_list.groups);
        friends.extend(info.access_list.friends);
    }
    match bot.get_main_admin() {
        Ok(owner) => {
            friends.insert(owner);
        }
        Err(error) => warn!("[access] 读取 Kovi 主管理员失败: {error}"),
    }
    match bot.get_deputy_admins() {
        Ok(admins) => friends.extend(admins),
        Err(error) => warn!("[access] 读取 Kovi 副管理员失败: {error}"),
    }

    let mut db_groups = Vec::new();
    let mut db_friends = Vec::new();
    let mut surf_rows = Vec::new();
    match crate::yunxi::database::pool_ref() {
        Some(pool) => {
            db_groups = sqlx_core::query_scalar::query_scalar(
                "SELECT group_id FROM kovi_bot_authorized_groups",
            )
            .fetch_all(pool)
            .await
            .unwrap_or_else(|error| {
                warn!("[access] 读取群授权表失败: {error}");
                Vec::new()
            });
            db_friends = sqlx_core::query_scalar::query_scalar(
                "SELECT user_id FROM kovi_bot_authorized_friends",
            )
            .fetch_all(pool)
            .await
            .unwrap_or_else(|error| {
                warn!("[access] 读取私聊授权表失败: {error}");
                Vec::new()
            });
            surf_rows = sqlx_core::query_as::query_as::<_, (String, i64)>(
                "SELECT kind, target_id FROM surf_access_list",
            )
            .fetch_all(pool)
            .await
            .unwrap_or_else(|error| {
                warn!("[access] 读取 surf 白名单失败: {error}");
                Vec::new()
            });
        }
        None => warn!("[access] 数据库连接池未就绪，kovi 访问名单只用静态配置"),
    }
    let (groups, friends) = merged_access_lists(groups, friends, db_groups, db_friends, surf_rows);
    let group_count = groups.len();
    let friend_count = friends.len();
    if let Err(error) = bot.set_plugin_access_control_list(
        plugin.clone(),
        true,
        kovi::bot::runtimebot::kovi_api::SetAccessControlList::Changes(groups),
    ) {
        warn!("[access] 应用 Kovi 群白名单失败: {error}");
    }
    if let Err(error) = bot.set_plugin_access_control_list(
        plugin,
        false,
        kovi::bot::runtimebot::kovi_api::SetAccessControlList::Changes(friends),
    ) {
        warn!("[access] 应用 Kovi 好友白名单失败: {error}");
    }
    info!("[access] Kovi 访问名单已同步: 群 {group_count} 个、好友 {friend_count} 个");
}

/// 静态配置 ∪ 数据库 ∪ surf 白名单。`Changes` 会整份替换，所以这里必须并全；
/// 主人的 QQ 由调用方先放进 `configured_friends`，否则私聊也会被挡。
fn merged_access_lists(
    configured_groups: std::collections::BTreeSet<i64>,
    configured_friends: std::collections::BTreeSet<i64>,
    db_groups: Vec<i64>,
    db_friends: Vec<i64>,
    surf_rows: Vec<(String, i64)>,
) -> (Vec<i64>, Vec<i64>) {
    let mut groups = configured_groups;
    let mut friends = configured_friends;
    groups.extend(db_groups);
    friends.extend(db_friends);
    for (kind, id) in surf_rows {
        match kind.as_str() {
            "group" => {
                groups.insert(id);
            }
            "friend" => {
                friends.insert(id);
            }
            _ => {}
        }
    }
    (groups.into_iter().collect(), friends.into_iter().collect())
}

#[cfg(test)]
mod access_list_tests {
    use super::merged_access_lists;
    use std::collections::BTreeSet;

    /// `Changes` 是整份替换：静态、DB、surf 三类来源少并一类，那一类消息就会被
    /// kovi 挡在插件外。变异：去掉 `friends.extend(db_friends)` 或 surf 循环即红。
    #[test]
    fn merged_access_lists_keeps_static_db_and_surf_entries() {
        let (groups, friends) = merged_access_lists(
            BTreeSet::from([1]),
            BTreeSet::from([7]),
            vec![2],
            vec![8],
            vec![
                ("group".to_string(), 3),
                ("friend".to_string(), 9),
                ("group".to_string(), 1),
            ],
        );
        assert_eq!(groups, vec![1, 2, 3]);
        assert_eq!(friends, vec![7, 8, 9]);
    }
}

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
    crate::host::mc::install();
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
    // 名单必须在 handler 注册前同步：kovi 在事件进入插件之前就按这份名单过滤。
    sync_plugin_access_lists(&bot).await;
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
        // 通话链路默认关闭；关闭时 spawn 只打一行日志。
        qq_call::spawn(bot.get_main_admin().ok());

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
