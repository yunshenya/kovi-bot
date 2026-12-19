//! # Kovi Bot Model Plugin
//!
//! 基于 Kovi 框架的 QQ 聊天机器人宿主：记忆存储、管理与运维后台，以及
//! surf 引擎的入站适配。
//!
//! surf 是唯一的社交引擎。旧 Core 数据存储按需启用，供历史查询与离线导出使用。

// surf 的回合状态机嵌得较深，抬一点 rustc 的布局查询上限（编译期常量，不影响运行）。
#![recursion_limit = "256"]

use kovi::PluginBuilder;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tracing::{error, info, warn};

// 配置管理模块
pub mod config;
// surf 与宿主之间唯一的接缝
pub(crate) mod host;
// 自带 Web 管理后台（配置 + 记忆，Token 登录）
mod admin;
mod image_security;
// 旧后台用量卡的按日统计。
mod metrics;
mod model;
mod public_ip;
// QQ 实时语音通话：轮询 NapCat AV 桥，音频走隔离的 PulseAudio 设备。
mod qq_call;
// 以 QQ 语音消息的形式说话（qq_send_voice 的宿主实现）。
mod qq_voice;
// 收到的 QQ 语音条经 NapCat 转 WAV，再交给本机 ASR。
mod qq_record;
// 入站消息段 → 人眼看到的文本（@昵称、[图片]、[表情12]）。
mod qq_render;
mod redis_store;
// 本机语音服务客户端（ASR + TTS），通话与语音消息共用。
mod speech;
// surf 引擎的入站适配：唤醒后跑 agent loop，并经现有 OneBot 发送。
mod jarvis_bridge;
mod surf_agent;
mod surf_entry;
mod surf_memory;
pub(crate) mod yunxi;

/// 插件名只在插件初始化线程拿得到：`PluginBuilder` 用的是线程局部存储，换一个线程
/// 调用会直接 panic（`assert_right_place!`）。后台线程改访问名单后也要重刷 kovi 名单，
/// 所以启动时把名字存一份——这是 2026-11-30 发布后真实踩到的：后台把 POST /api/access
/// 打进来，worker 线程一取名字就 panic，连接直接断，而名单已经写进库了。
static PLUGIN_NAME: OnceLock<String> = OnceLock::new();

fn remember_plugin_name(name: String) {
    // 只记第一次；测试或重复初始化不该把名字改来改去。
    let _ = PLUGIN_NAME.set(name);
}

pub(crate) fn plugin_name() -> String {
    PLUGIN_NAME.get().cloned().unwrap_or_default()
}

/// kovi 的插件访问控制会在事件进入插件**之前**过滤：名单里的群/好友根本到不了
/// surf 层。2026-11-30 起这套名单是**黑名单**——空名单 = 全部放行，只有在
/// `surf_block_list` 里登记过的才被挡。
///
/// 名单只有一个来源：数据库的 `surf_block_list`。`kovi.plugin.toml` 里的
/// `[model.access_list]` 是白名单时代的遗留，运行时不再读它（把旧白名单当黑名单
/// 读，会把现在能说话的群全部禁掉）。`list_mode` 也必须在这里显式改成 BlackList：
/// 文件里若还是 WhiteList，空名单会把所有人挡在门外。
///
/// 主/副管理员永远不参与黑名单：那是唯一的运维通道，被自己拉黑就再也叫不应了。
pub(crate) async fn sync_plugin_block_list(bot: &kovi::RuntimeBot) {
    let plugin = plugin_name();
    let mut rows = Vec::new();
    match crate::yunxi::database::pool_ref() {
        Some(pool) => {
            // 表与 SQL 都归 surf：这里只消费它的存储层，不再自己拼一份 SELECT。
            rows = surf::pg::session::block_entries(pool).await.map_or_else(
                |error| {
                    // 读不到就按空名单（全放行）处理：黑名单的失败方向不该是"谁都别说话"。
                    warn!("[access] 读取访问黑名单失败，按空名单继续（全部放行）: {error}");
                    Vec::new()
                },
                |entries| {
                    entries
                        .into_iter()
                        .map(|entry| (entry.kind, entry.target_id))
                        .collect()
                },
            );
        }
        None => warn!("[access] 数据库连接池未就绪，访问黑名单按空处理（全部放行）"),
    }

    let (groups, friends) = classify_block_rows(rows);

    let mut protected = std::collections::BTreeSet::new();
    match bot.get_main_admin() {
        Ok(owner) => {
            protected.insert(owner);
        }
        Err(error) => warn!("[access] 读取 Kovi 主管理员失败: {error}"),
    }
    match bot.get_deputy_admins() {
        Ok(admins) => protected.extend(admins),
        Err(error) => warn!("[access] 读取 Kovi 副管理员失败: {error}"),
    }
    let friend_total = friends.len();
    let friends = without_protected(friends, &protected);
    if friends.len() != friend_total {
        warn!(
            "[access] 黑名单里包含 {} 个主/副管理员，已忽略：那会把运维通道锁死",
            friend_total - friends.len()
        );
    }

    let group_count = groups.len();
    let friend_count = friends.len();
    if let Err(error) = bot.set_plugin_access_control_mode(
        plugin.clone(),
        kovi::bot::runtimebot::kovi_api::AccessControlMode::BlackList,
    ) {
        warn!("[access] 把 Kovi 名单模式设为黑名单失败: {error}");
    }
    if let Err(error) = bot.set_plugin_access_control_list(
        plugin.clone(),
        true,
        kovi::bot::runtimebot::kovi_api::SetAccessControlList::Changes(
            groups.into_iter().collect(),
        ),
    ) {
        warn!("[access] 应用 Kovi 群黑名单失败: {error}");
    }
    if let Err(error) = bot.set_plugin_access_control_list(
        plugin,
        false,
        kovi::bot::runtimebot::kovi_api::SetAccessControlList::Changes(friends),
    ) {
        warn!("[access] 应用 Kovi 好友黑名单失败: {error}");
    }
    info!(
        "[access] Kovi 访问黑名单已同步: 群 {group_count} 个、好友 {friend_count} 个（空名单=全部放行）"
    );
}

/// 把 `surf_block_list` 的行按 kind 分类。未知 kind 直接丢：表上有 CHECK，
/// 走到这里说明库被手工改过，猜一个方向比丢掉更危险。
fn classify_block_rows(
    rows: Vec<(String, i64)>,
) -> (
    std::collections::BTreeSet<i64>,
    std::collections::BTreeSet<i64>,
) {
    let mut groups = std::collections::BTreeSet::new();
    let mut friends = std::collections::BTreeSet::new();
    for (kind, id) in rows {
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
    (groups, friends)
}

/// 主/副管理员不进好友黑名单。群号与 QQ 号是两套编号空间，不在这里做交集。
fn without_protected(
    friends: std::collections::BTreeSet<i64>,
    protected: &std::collections::BTreeSet<i64>,
) -> Vec<i64> {
    friends
        .into_iter()
        .filter(|id| !protected.contains(id))
        .collect()
}

#[cfg(test)]
mod access_block_tests {
    use super::{classify_block_rows, plugin_name, remember_plugin_name, without_protected};
    use std::collections::BTreeSet;

    /// 分类漏掉一种 kind，那一类在 kovi 层就漏挡。
    /// 变异：删掉 `"friend"` 分支 → 本条红。
    #[test]
    fn block_rows_split_into_groups_and_friends() {
        let (groups, friends) = classify_block_rows(vec![
            ("group".into(), 42),
            ("friend".into(), 7),
            ("group".into(), 43),
            ("group".into(), 42),
            ("mystery".into(), 9),
        ]);
        assert_eq!(groups, BTreeSet::from([42, 43]));
        assert_eq!(friends, BTreeSet::from([7]));
    }

    /// 管理员豁免：漏掉它，写错一条名单就把唯一的运维通道锁死。
    /// 变异：去掉 `filter` → 本条红。
    #[test]
    fn protected_admins_stay_out_of_the_friend_block_list() {
        let friends = BTreeSet::from([7, 8, 9]);
        let protected = BTreeSet::from([7, 8]);
        assert_eq!(without_protected(friends, &protected), vec![9]);
    }

    /// 后台线程改名单时要读插件名。直接调 `PluginBuilder::get_plugin_name()` 会在
    /// 非初始化线程 panic（线程局部不在），后台请求就会断连而名单已写库。
    /// 变异：把 `plugin_name` 改回 `PluginBuilder::get_plugin_name()` → 子线程 panic，
    /// `join` 返回 Err，本条红。
    #[test]
    fn plugin_name_is_readable_off_the_init_thread() {
        remember_plugin_name("kovi-bot-model-test".into());
        let name = std::thread::spawn(plugin_name)
            .join()
            .expect("子线程读插件名不应 panic");
        assert_eq!(name, "kovi-bot-model-test");
        // 再记一次不覆盖已有值：重复初始化不该让名字漂移。
        remember_plugin_name("另一个名字".into());
        assert_eq!(plugin_name(), "kovi-bot-model-test");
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

    pub fn accepts_public_image_url(raw_url: &str) -> bool {
        validate_remote_image_url(raw_url).is_ok()
    }

    pub async fn redis_health_check() -> anyhow::Result<()> {
        redis_store::check_readiness().await?;
        anyhow::ensure!(
            redis_store::health_status().await == "已启用且连通",
            "Redis 应已配置且连通"
        );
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

// 启用 surf 时必须能恢复完整会话，表能建好还不足以说明存量数据可读。
// off 仍需尝试迁移黑名单表，但不让暂时用不到的会话存储阻断启动。
async fn prepare_surf_storage<F: Future<Output = anyhow::Result<()>>>(
    enabled: bool,
    retry_delay: std::time::Duration,
    mut initialize: impl FnMut() -> F,
) -> anyhow::Result<()> {
    const MAX_ATTEMPTS: u32 = 3;
    for attempt in 1..MAX_ATTEMPTS {
        match initialize().await {
            Ok(()) => return Ok(()),
            Err(error) if !enabled => {
                warn!("[surf] stage=off，启动时迁移黑名单表失败: {error:#}");
                return Ok(());
            }
            Err(error) => {
                warn!("[surf] 第 {attempt}/{MAX_ATTEMPTS} 次恢复会话失败，将重试: {error:#}");
                kovi::tokio::time::sleep(retry_delay * attempt).await;
            }
        }
    }
    initialize().await
}

/// 初始化宿主工具和存储，恢复 Surf 会话并注册消息处理与后台任务。
#[kovi::plugin]
async fn main() {
    // Same logging prelude the tracing_init regression test boots.
    boot_plugin_logging();
    crate::host::search::install();
    crate::host::mc::install();
    crate::host::douyin_spark::install();
    crate::host::threat_intel::install();
    crate::host::blog::install();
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

    let rollout = crate::config::get().surf_rollout().clone();
    let stage = rollout.stage().as_str();
    let use_jarvis_bridge = jarvis_bridge::is_enabled();
    info!(
        "QQ 大脑模式: {}（legacy surf stage={stage}）",
        jarvis_bridge::status_summary()
    );
    let pool = yunxi::database::pool_ref().expect("PostgreSQL 初始化后缺少连接池");
    let enabled = !use_jarvis_bridge && rollout.tick_open();
    prepare_surf_storage(enabled, std::time::Duration::from_secs(1), || async {
        if enabled {
            surf_entry::initialize_session(pool.clone()).await
        } else {
            surf::pg::migrate(pool).await?;
            Ok(())
        }
    })
    .await
    .unwrap_or_else(|error| panic!("surf 会话初始化失败，拒绝写入 readiness: {error:#}"));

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
    // 插件名先存下来：后台线程（管理后台）之后要重刷名单时不能再走线程局部。
    remember_plugin_name(PluginBuilder::get_plugin_name());
    let bot = PluginBuilder::get_runtime_bot();
    // 名单必须在 handler 注册前同步：kovi 在事件进入插件之前就按这份名单过滤。
    sync_plugin_block_list(&bot).await;
    let group_bot = Arc::clone(&bot);
    let private_bot = Arc::clone(&bot);
    PluginBuilder::on_group_msg(move |event| {
        let bot = Arc::clone(&group_bot);
        async move {
            if jarvis_bridge::is_enabled() {
                jarvis_bridge::on_group_message(&bot, &event).await;
            } else {
                surf_entry::on_group_message(&bot, &event).await;
            }
        }
    });
    PluginBuilder::on_private_msg(move |event| {
        let bot = Arc::clone(&private_bot);
        async move {
            if jarvis_bridge::is_enabled() {
                jarvis_bridge::on_private_message(&bot, &event).await;
            } else {
                surf_entry::on_private_message(&bot, &event).await;
            }
        }
    });

    // 确保后台任务只启动一次
    if BACKGROUND_TASK_STARTED
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        if !use_jarvis_bridge {
            // surf 的 60 秒循环自己判断 stage；off 时在拿会话锁之前返回。
            surf_entry::spawn_background(Arc::clone(&bot));
            surf_entry::spawn_workshop_watch(Arc::clone(&bot));
        }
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

/// 脱离 QQ / OneBot 的无头服务器运行模式（由 `kovi-bot --headless` 或 `KOVI_NO_QQ=1` 触发）。
///
/// 不连接 NapCat/OneBot，也不依赖 Kovi 聊天适配器，直接拉起宿主工具、数据库、Redis 与
/// 管理后台（含全部 `/api/yunxi/*` 控制台与数据接口），写入 readiness 标记并常驻等待退出信号。
pub fn run_headless() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("创建 headless Tokio 运行时失败");
    rt.block_on(async {
        boot_plugin_logging();
        crate::host::search::install();
        crate::host::mc::install();
        crate::host::douyin_spark::install();
        crate::host::threat_intel::install();
        crate::host::blog::install();
        clear_ready_marker();

        eprintln!("[kovi-bot] 无头模式（headless / KOVI_NO_QQ）启动中：跳过 QQ/OneBot 网关");
        for attempt in 1..=DATABASE_INIT_MAX_ATTEMPTS {
            match yunxi::database::initialize().await {
                Ok(_) => break,
                Err(error) if attempt == DATABASE_INIT_MAX_ATTEMPTS => {
                    eprintln!(
                        "[kovi-bot] PostgreSQL 连续 {} 次初始化失败（无头模式降级继续提供管理台）: {}",
                        DATABASE_INIT_MAX_ATTEMPTS, error
                    );
                    break;
                }
                Err(error) => {
                    let delay_secs = (1_u64 << (attempt - 1).min(5)).min(30);
                    eprintln!(
                        "[kovi-bot] PostgreSQL 初始化失败（第 {}/{} 次），{} 秒后重试: {}",
                        attempt, DATABASE_INIT_MAX_ATTEMPTS, delay_secs, error
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                }
            }
        }
        if yunxi::database::pool_ref().is_some()
            && let Err(error) = yunxi::initialize_database().await
        {
            eprintln!("[kovi-bot] Yunxi identity mapping 初始化告警: {error}");
        }

        redis_store::initialize().await;
        if let Err(error) = redis_store::check_readiness().await {
            eprintln!("[kovi-bot] Redis 未就绪，短期运行态使用进程内兜底: {error}");
        }

        // bot = None：管理后台所有非 QQ 接口、模型配置、影子/习惯网接口均可独立使用。
        admin::spawn(&config::get().admin().clone(), None);
        if let Err(error) = write_ready_marker() {
            panic!("headless 初始化完成但无法写入 readiness 标记: {error}");
        }
        eprintln!("[kovi-bot] 无头模式已就绪（管理后台与数据面独立运行中，按 Ctrl-C 退出）");

        let _ = tokio::signal::ctrl_c().await;
        eprintln!("[kovi-bot] 无头模式收到退出信号，正常停止");
    });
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
mod readiness_tests {
    use super::{prepare_surf_storage, write_ready_marker_at};
    use std::{future::ready, time::Duration};

    #[tokio::test]
    async fn enabled_surf_requires_session_recovery_before_readiness() {
        let path = std::env::temp_dir().join(format!("kovi-ready-{}", uuid::Uuid::new_v4()));
        let mut attempts = 0;
        let mut fail = || {
            attempts += 1;
            ready(Err(anyhow::anyhow!("会话恢复失败")))
        };
        prepare_surf_storage(false, Duration::ZERO, &mut fail)
            .await
            .unwrap();
        let result = prepare_surf_storage(true, Duration::ZERO, fail)
            .await
            .and_then(|()| Ok(write_ready_marker_at(&path, "failed")?));
        assert!(!path.exists());
        assert_eq!(result.unwrap_err().to_string(), "会话恢复失败");
        assert_eq!(attempts, 1 + 3);

        let mut attempts = 0;
        prepare_surf_storage(true, Duration::ZERO, || {
            attempts += 1;
            ready(if attempts == 1 {
                Err(anyhow::anyhow!("暂时不可用"))
            } else {
                Ok(())
            })
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        write_ready_marker_at(&path, "recovered").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "recovered\n");
        std::fs::remove_file(path).unwrap();
    }
}
