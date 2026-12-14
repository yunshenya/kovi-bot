//! # 配置管理模块
//!
//! 提供完整的配置管理功能，包括：
//! - 配置文件加载和验证
//! - 默认配置生成
//! - 线程安全的配置访问
//! - 配置验证和错误处理

use crate::config::memory::MemoryConfig;
pub(crate) use crate::config::server::ServerConfig;
pub(crate) use crate::config::traffic::TrafficConfig;
use anyhow::Context;
use config::{Config, FileFormat};
use kovi::toml;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};
use tracing::info;

mod admin;
mod blog;
mod cognitive_model;
mod douyin_spark;
/// 延后晋升的档位（§9.81）：配置里那个三值键读出来的东西。
mod identity;
mod memory;
mod minecraft;
mod plans;
mod qq_call;
mod qq_sticker;
mod qq_voice;
mod server;
mod threat_intel;
mod traffic;

pub use admin::AdminConfig;
pub use blog::{BlogConfig, QzoneConfig};
pub use cognitive_model::{CognitiveModelConfig, IntrinsicConfig, ModelFallbackConfig};
pub use douyin_spark::DouyinSparkConfig;
pub use identity::IdentityConfig;
pub use minecraft::MinecraftConfig;
pub use plans::PlansConfig;
pub use qq_call::QqCallConfig;
pub use qq_sticker::QqStickerConfig;
pub use qq_voice::QqVoiceConfig;
pub use server::ApiKeySource;
pub use threat_intel::ThreatIntelConfig;

/// 全局配置实例
///
/// 使用LazyLock确保线程安全的单例模式，在首次访问时加载配置
/// 配置存储在RwLock中，支持多读单写访问
static MODEL_CONFIG: LazyLock<Arc<RwLock<ModelConfig>>> = LazyLock::new(|| {
    Arc::new(RwLock::new(
        ModelConfig::load().expect("Failed to load config file"),
    ))
});

/// 社交引擎。`surf` 是 surfcore 机制的 1:1 移植（`plugins/surf`），
/// 群聊/私聊交给 `surf_entry`（落库、跑 agent，经现有 OneBot 发送）。
///
/// legacy 社交引擎已整体退役：旧的 `engine = "legacy"` 现在会在加载配置时
/// 直接解析失败，而不是静默退回一条已经不存在的链路。
#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// surfcore 机制移植（唯一取值）。
    #[default]
    Surf,
}

/// 模型配置结构体
///
/// 包含机器人的所有配置信息，包括提示词和服务器配置
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
#[serde(default)]
pub struct ModelConfig {
    /// 社交引擎选择：只接受 `surf`（surfcore 机制移植，见 `plugins/surf`）。
    /// `surf` 还要 `[surf] stage` 不是 `off` 才会接手对应
    /// 会话，见 `docs/surf-rollout.md`。
    engine: Engine,
    /// P8 灰度。缺省 `stage = "off"`，即使 `engine = "surf"` 也不接手会话。
    surf: surf::rollout::RolloutConfig,
    /// Canonical Yunxi identity and owner mapping.
    identity: IdentityConfig,
    /// 服务器配置
    server_config: ServerConfig,
    /// 长期记忆与短期上下文配置
    memory: MemoryConfig,
    /// 入站流量、排队和模型响应资源上限。
    traffic: TrafficConfig,
    /// 图片理解 Provider 路由配置。
    /// 芸汐发表情包的自有素材库配置（默认关闭）。
    qq_sticker: QqStickerConfig,
    /// QQ 实时语音通话（默认关闭；依赖仓库外的桥与本机语音服务）。
    qq_call: QqCallConfig,
    /// 以 QQ 语音消息的形式说话（默认关闭）。
    qq_voice: QqVoiceConfig,
    /// Minecraft 具身后端（默认关闭；依赖同机跑的 mineflayer sidecar）。
    minecraft: MinecraftConfig,
    /// 抖音续火花（默认关闭；依赖同机跑的浏览器 sidecar）。
    douyin_spark: DouyinSparkConfig,
    /// Intrinsic model and bounded fallback configuration.
    #[serde(rename = "model")]
    model: CognitiveModelConfig,
    /// 自带 Web 管理后台（配置 + 记忆）。
    admin: AdminConfig,
    /// 她自己排的事：每日预算与安静时段（安排本身在她的表里）。
    plans: PlansConfig,
    /// 公开安全情报查询（默认关闭；凭据只从环境变量读）。
    threat_intel: ThreatIntelConfig,
    /// 博客创作（工具 `blog_*`）。默认关闭；令牌只从环境变量读。
    blog: BlogConfig,
    /// QQ 空间说说（工具 `qzone_*`）。默认关闭；走 NapCat 的 `send_qzone_msg`。
    qzone: QzoneConfig,
}

impl ModelConfig {
    /// 加载配置文件
    ///
    /// 从 `bot.conf.toml` 文件加载配置，如果文件不存在则创建默认配置
    ///
    /// # 返回值
    /// 成功时返回配置实例，失败时返回错误
    pub fn load() -> anyhow::Result<Self> {
        let config_path = Self::config_path();
        if !config_path.exists() {
            println!(
                "[INFO] 配置文件不存在，创建默认配置文件: {}",
                config_path.display()
            );
            Self::create_default_config_file(&config_path)
                .with_context(|| anyhow::anyhow!("Failed to create default config file"))?;
        };
        let config = Self::try_deserialize_config()?;
        config.validate()?;
        surf::config_stamps::adopt_named(surf::config_stamps::MAIN_CONFIG, &Self::config_path());
        surf::config_stamps::adopt_named(
            surf::config_stamps::OVERRIDE_CONFIG,
            &override_file_path(),
        );
        Ok(config)
    }

    /// 验证配置的有效性
    pub fn validate(&self) -> anyhow::Result<()> {
        self.surf.validate()?;
        // 验证服务器配置
        self.server_config.validate()?;

        // 验证提示配置

        self.memory.validate()?;
        self.traffic.validate()?;
        self.qq_sticker.validate()?;
        self.qq_call.validate()?;
        self.qq_voice.validate()?;
        if self.qq_voice.transcribe_incoming() && !self.qq_call.enabled() {
            self.qq_call.validate_asr()?;
        }
        self.model.validate()?;
        self.admin.validate()?;
        self.douyin_spark.validate()?;
        info!("配置验证通过");
        Ok(())
    }

    pub fn identity(&self) -> &IdentityConfig {
        &self.identity
    }

    pub fn server_config(&self) -> &ServerConfig {
        &self.server_config
    }

    pub fn memory(&self) -> &MemoryConfig {
        &self.memory
    }

    pub fn traffic(&self) -> &TrafficConfig {
        &self.traffic
    }

    pub fn qq_sticker(&self) -> &QqStickerConfig {
        &self.qq_sticker
    }

    pub fn qq_call(&self) -> &QqCallConfig {
        &self.qq_call
    }

    pub fn qq_voice(&self) -> &QqVoiceConfig {
        &self.qq_voice
    }

    pub fn minecraft(&self) -> &MinecraftConfig {
        &self.minecraft
    }

    pub fn douyin_spark(&self) -> &DouyinSparkConfig {
        &self.douyin_spark
    }

    pub fn model(&self) -> &CognitiveModelConfig {
        &self.model
    }

    /// 配置的社交引擎。legacy 已退役，现在只接受 `"surf"`。
    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// P8 灰度阶段和四个独立的后台开关。
    pub fn surf_rollout(&self) -> &surf::rollout::RolloutConfig {
        &self.surf
    }

    pub fn admin(&self) -> &AdminConfig {
        &self.admin
    }

    /// 她自己那份安排的闸门（每日预算 / 安静时段）。
    pub fn plans_limits(&self) -> surf::plan::Limits {
        self.plans.limits()
    }

    /// 公开安全情报查询（`threat_lookup`）。
    pub fn threat_intel(&self) -> &ThreatIntelConfig {
        &self.threat_intel
    }

    /// 博客创作（`blog_*`）。
    pub fn blog(&self) -> &BlogConfig {
        &self.blog
    }

    /// QQ 空间说说（`qzone_*`）。
    pub fn qzone(&self) -> &QzoneConfig {
        &self.qzone
    }

    fn create_default_config_file(config_path: &Path) -> anyhow::Result<()> {
        let default_config = ModelConfig::default();
        let toml_content = toml::to_string_pretty(&default_config)
            .with_context(|| anyhow::anyhow!("Failed to serialize default config"))?;
        fs::write(config_path, toml_content).with_context(|| {
            anyhow::anyhow!("Failed to write config file: {}", config_path.display())
        })?;
        Ok(())
    }

    fn try_deserialize_config() -> anyhow::Result<ModelConfig> {
        let config_path = Self::config_path();
        let override_path = override_file_path();
        let mut builder = Config::builder().add_source(
            config::File::from(config_path.clone())
                .format(FileFormat::Toml)
                .required(true),
        );
        if override_path.exists() {
            // 运行时覆盖配置：发布目录是只读的，运维的改动落在可写的运行时目录里，
            // 后加载的 source 覆盖先加载的（表按字段深合并）。
            builder = builder.add_source(
                config::File::from(override_path.clone())
                    .format(FileFormat::Toml)
                    .required(false),
            );
        }
        let merged = builder
            .build()
            .with_context(|| anyhow::anyhow!("Failed to load config from file"))?;
        // 先告警再反序列化：**未知键必须看得见**。
        //
        // 为什么需要它：`ModelConfig` 及其子结构都是 `#[serde(default)]` 且**没有**
        // `deny_unknown_fields`，所以拼错的键、或写错段落的键（例如把
        // `push_probability_percent` 写进 `[model]`）会被 serde 静默丢弃。用户看到
        // 的是"我明明配了却不生效"，而日志里一个字都没有——实测就撞到过这种夹具。
        // 这里只告警不拒绝：老配置里可能留着已废弃的键，拒绝启动会让升级变得危险。
        Self::warn_unknown_config_keys(&config_path, &override_path);
        merged
            .try_deserialize::<ModelConfig>()
            .with_context(|| anyhow::anyhow!("Failed to deserialize config from file"))
    }

    /// 获取当前配置的克隆
    pub fn get_current() -> anyhow::Result<Self> {
        let config_guard = MODEL_CONFIG
            .read()
            .map_err(|_| anyhow::anyhow!("Failed to acquire read lock for config"))?;

        Ok(config_guard.clone())
    }

    /// 找出配置文件里 `ModelConfig` 不认识的键，并逐条告警。
    ///
    /// 判据是"默认配置序列化出来的形状"——`ModelConfig` 全字段都有默认值，所以
    /// `default()` 能完整还原出合法键集合，不需要另一份手写 schema（手写的必然
    /// 会漂移，那正是这次要修的病）。
    ///
    /// 只打印路径，不改行为、不拒绝启动：配置错的代价应该是"看得见"，不是"起不来"。
    fn warn_unknown_config_keys(main_path: &Path, override_path: &Path) {
        for (path, key) in unknown_config_keys(main_path, override_path) {
            eprintln!(
                "[WARN] 配置键 {key} 不被识别（{}），该值会被忽略——检查是否拼写错误或写错了段落",
                path.display()
            );
        }
    }

    fn config_path() -> PathBuf {
        #[cfg(test)]
        {
            let build_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bot.conf.toml");
            if build_path.exists() {
                build_path
            } else {
                PathBuf::from("bot.conf.toml")
            }
        }
        #[cfg(not(test))]
        PathBuf::from("bot.conf.toml")
    }
}

/// 找出配置文件里 `ModelConfig` 不认识的键，返回 `(文件, 键路径)`。
///
/// 抽成不打印的纯函数是为了让它可测——"告警本身是否正确"与"告警有没有打出来"
/// 是两件事，前者才是这条审计要保住的性质。
fn unknown_config_keys(main_path: &Path, override_path: &Path) -> Vec<(PathBuf, String)> {
    let mut unknown = Vec::new();
    for path in [main_path, override_path] {
        if !path.exists() {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        unknown.extend(
            unknown_keys_in_source(&content)
                .into_iter()
                .map(|key| (path.to_path_buf(), key)),
        );
    }
    unknown
}

/// 原文里 `ModelConfig` 认不下的键路径（已排序）。
///
/// **判据是往返**：把这个文件反序列化成 `ModelConfig`，再序列化回 TOML——写进去的键
/// 如果回写时没了，就说明它没被认下（拼错、写错段落、或已废弃），这正是
/// "该值会被忽略"那句话的准确含义。
///
/// 为什么不用"默认配置序列化出来的形状"当合法键集合（旧写法）：TOML 没有 null，
/// `Option::None` 会被整条丢弃，于是 `identity.owner_person_id`、`proactive.main_admin`、
/// `tools.cwd` 这三个**合法键永远不在集合里**——线上实测 `bot.conf.toml` 里的
/// `main_admin`（2026-09-16）每次启动都被报"不被识别、该值会被忽略"，管理后台保存时
/// 更会被当成未知键**拒收**。往返判定不依赖任何静态键表，也不受 `skip_serializing_if`
/// 之类序列化细节影响。
///
/// 与文件路径版分开，是因为管理后台拿到的是**编辑器里的文本**、还没有落盘：
/// 它需要在写盘之前就能判断这次改动会不会引入一个会被静默忽略的键。
pub fn unknown_keys_in_source(source: &str) -> Vec<String> {
    // 语法错误由调用方的反序列化负责报，这里不重复。
    let Ok(document) = source.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    // 类型/取值不合法也由调用方报，这里不重复判。
    let Ok(config) = toml::from_str::<ModelConfig>(source) else {
        return Vec::new();
    };
    let Some(round_trip) = toml::to_string(&config)
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
    else {
        return Vec::new();
    };
    let mut present = HashSet::new();
    collect_config_key_paths(document.as_table(), "", &mut present);
    let mut accepted = HashSet::new();
    collect_config_key_paths(round_trip.as_table(), "", &mut accepted);
    let mut keys = present
        .difference(&accepted)
        .cloned()
        .collect::<Vec<String>>();
    keys.sort();
    keys
}

/// 递归收集 TOML 的键路径（`a.b.c`）。数组按下标逐项展开成同一前缀，
/// 因此 `[[x]]` 里的键仍然报成 `x.y`，不会被当成未知路径。
fn collect_config_key_paths(table: &toml_edit::Table, prefix: &str, out: &mut HashSet<String>) {
    for (key, item) in table {
        let path = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        match item {
            toml_edit::Item::Table(inner) => {
                out.insert(path.clone());
                collect_config_key_paths(inner, &path, out);
            }
            toml_edit::Item::ArrayOfTables(array) => {
                out.insert(path.clone());
                for entry in array.iter() {
                    collect_config_key_paths(entry, &path, out);
                }
            }
            toml_edit::Item::Value(toml_edit::Value::InlineTable(inner)) => {
                // 内联表要按表处理：`x = { a = 1 }` 里的 `x.a` 才是真正的键。
                out.insert(path.clone());
                for (inner_key, inner_item) in inner.iter() {
                    let inner_path = format!("{path}.{inner_key}");
                    out.insert(inner_path.clone());
                    if let toml_edit::Value::InlineTable(deeper) = inner_item {
                        collect_inline_table_paths(deeper, &inner_path, out);
                    }
                }
            }
            _ => {
                out.insert(path);
            }
        }
    }
}

fn collect_inline_table_paths(
    table: &toml_edit::InlineTable,
    prefix: &str,
    out: &mut HashSet<String>,
) {
    for (key, value) in table.iter() {
        let path = format!("{prefix}.{key}");
        out.insert(path.clone());
        if let toml_edit::Value::InlineTable(inner) = value {
            collect_inline_table_paths(inner, &path, out);
        }
    }
}

/// 当前配置文件的路径（管理后台读写的对象）。
pub fn config_file_path() -> PathBuf {
    ModelConfig::config_path()
}

/// 运行时状态目录。
///
/// 生产部署把二进制与 `bot.conf.toml` 放在只读的 release 目录里
/// （systemd 的 `ProtectSystem=strict` + `ReadOnlyPaths`），只有
/// `KOVI_READY_FILE` 所在的 `runtime/` 可写。开发机上没有这个变量，
/// 就退回工作目录，行为不变。
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("KOVI_READY_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 运行时覆盖配置的路径。
///
/// 它叠在主配置之上（同名字段以它为准），因此运维在管理后台里的改动既能立即
/// 生效，也不会因为下一次发布覆盖 release 目录而丢失。
pub fn override_file_path() -> PathBuf {
    std::env::var_os("YUNXI_CONFIG_OVERRIDE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| runtime_dir().join(OVERRIDE_FILE))
}

/// 运行时覆盖配置的文件名。
pub const OVERRIDE_FILE: &str = "bot.conf.override.toml";

/// 表情包素材目录的默认名（相对运行时目录）。
pub const DEFAULT_STICKER_DIR: &str = "stickers";

/// 表情包素材目录（芸汐能发的那些图就放在这里）。
///
/// 相对路径的基准与 [`annotation_dir_path`] 一致：生产部署里只有运行时目录可写，
/// 开发机上没有 `KOVI_READY_FILE`，于是落在工作目录下。素材是运维手工丢进去的，
/// 不是运行时写出来的，所以这个目录不要求存在——不存在就是"暂时没有素材"。
pub fn sticker_library_path() -> PathBuf {
    let configured = MODEL_CONFIG
        .read()
        .map(|config| config.qq_sticker().dir().trim().to_owned())
        .unwrap_or_default();
    let configured = if configured.is_empty() {
        DEFAULT_STICKER_DIR.to_owned()
    } else {
        configured
    };
    let path = Path::new(&configured);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        runtime_dir().join(path)
    }
}

/// 主配置文件路径。测试里优先用仓库根的 `bot.conf.toml`。
pub fn main_config_path() -> PathBuf {
    ModelConfig::config_path()
}

/// 把内存中的配置替换为给定实例。
///
/// 只应由管理后台在「候选配置已经通过 `validate_candidate` 校验并原子落盘」
/// 之后调用，否则运行中的进程会和磁盘上的文件不一致。
pub fn install(config: ModelConfig) -> anyhow::Result<()> {
    let mut guard = MODEL_CONFIG
        .write()
        .map_err(|_| anyhow::anyhow!("Failed to acquire write lock for config"))?;
    *guard = config;
    drop(guard);
    // 供应商健康是进程级单份状态：换端点/换密钥/改配置后必须清零，否则新配置
    // 继续背旧配置的连续失败（最长 5 分钟冷却）。配置安装本来就是低频人工动作。
    crate::host::llm::health::reset_state();
    Ok(())
}

/// 校验一段候选 TOML 是否能成为合法配置，但不改动任何状态。
///
/// 管理后台用它做「先校验、后落盘」：校验失败时磁盘与内存都保持原样。
pub fn validate_candidate(source: &str) -> anyhow::Result<ModelConfig> {
    let config = Config::builder()
        .add_source(config::File::from_str(source, FileFormat::Toml))
        .build()
        .with_context(|| anyhow::anyhow!("候选配置不是合法的 TOML"))?
        .try_deserialize::<ModelConfig>()
        .with_context(|| anyhow::anyhow!("候选配置的字段类型或取值不合法"))?;
    config
        .validate()
        .with_context(|| anyhow::anyhow!("候选配置未通过业务校验"))?;
    Ok(config)
}

/// 校验一段候选的**主配置**文本，并叠加磁盘上现存的运行时覆盖，但不改动任何状态。
///
/// 主配置不能单独校验。磁盘上的覆盖会叠在主配置之上（加载顺序见
/// `try_deserialize_config`），所以"这次写入之后，这个进程重新加载会得到什么"必须是
/// `候选主配置 + 现存覆盖`。单独校验主配置有两个后果：
///
/// 1. 跨段规则会被误判——某条规则的另一半只在覆盖里时，一个本来合法的改动会被拒；
/// 2. 更糟的是通过之后：管理后台 `install` 的是这个"主配置单独"的结果，于是**覆盖
///    当场从内存配置里失效**（磁盘上还在），要等下次重启才回来。运维在后台改一个主
///    配置字段，实际连带把覆盖里的设置全丢了，而界面上看不出任何异常。
pub fn validate_main_candidate(source: &str) -> anyhow::Result<ModelConfig> {
    validate_main_candidate_with_override(source, &override_file_path())
}

/// [`validate_main_candidate`] 的实现，覆盖文件路径由调用方给出。
///
/// 路径做成参数而不是在里面读环境变量，是为了能直接测：进程级环境是并行测试互相
/// 污染的来源，这里没必要付那个代价。
pub(crate) fn validate_main_candidate_with_override(
    source: &str,
    override_path: &Path,
) -> anyhow::Result<ModelConfig> {
    let mut builder =
        Config::builder().add_source(config::File::from_str(source, FileFormat::Toml));
    if override_path.exists() {
        builder = builder.add_source(config::File::from(override_path).format(FileFormat::Toml));
    }
    let config = builder
        .build()
        .with_context(|| anyhow::anyhow!("候选主配置不是合法的 TOML"))?
        .try_deserialize::<ModelConfig>()
        .with_context(|| anyhow::anyhow!("候选主配置的字段类型或取值不合法"))?;
    config
        .validate()
        .with_context(|| anyhow::anyhow!("候选主配置 + 运行时覆盖未通过业务校验"))?;
    Ok(config)
}

/// 校验一段候选的运行时覆盖配置，但不改动任何状态。
///
/// 覆盖配置本身是稀疏的（只写要改的字段），所以必须与主配置合并之后再校验，
/// 否则会误判成"字段缺失"。
pub fn validate_override_candidate(source: &str) -> anyhow::Result<ModelConfig> {
    let config = Config::builder()
        .add_source(
            config::File::from(ModelConfig::config_path())
                .format(FileFormat::Toml)
                .required(true),
        )
        .add_source(config::File::from_str(source, FileFormat::Toml))
        .build()
        .with_context(|| anyhow::anyhow!("候选覆盖配置不是合法的 TOML"))?
        .try_deserialize::<ModelConfig>()
        .with_context(|| anyhow::anyhow!("候选覆盖配置的字段类型或取值不合法"))?;
    config
        .validate()
        .with_context(|| anyhow::anyhow!("主配置 + 候选覆盖未通过业务校验"))?;
    Ok(config)
}

/// 按磁盘上的文件重新加载配置并热替换。
pub fn reload_from_disk() -> anyhow::Result<ModelConfig> {
    let config = ModelConfig::load()?;
    install(config.clone())?;
    Ok(config)
}

/// 获取当前配置的克隆
/// 配置是**进程级全局**：一个测试 `install` 之后，并行跑的其它测试也会看到它。
///
/// 所以凡是在测试里装配置的地方都要先拿这把锁。以前没有它——四个测试各装各的，
/// 彼此都在别人的配置窗口里跑（2026-09-16 定位偶发失败时发现的同类隐患：共享全局 +
/// 没有串行化）。锁毒化仍然放行："串行"这个意图不因上个测试 panic 而失效。
#[cfg(test)]
pub(crate) static CONFIG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 见 [`CONFIG_TEST_LOCK`]。守卫要活过整个"装配置 → 断言 → 还原"的窗口。
#[cfg(test)]
pub(crate) fn config_test_lock() -> std::sync::MutexGuard<'static, ()> {
    CONFIG_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn get() -> ModelConfig {
    ModelConfig::get_current().expect("Failed to get current config")
}

/// 同上，问「能不能发表情包」。
pub fn qq_sticker_enabled() -> bool {
    MODEL_CONFIG
        .read()
        .map(|config| config.qq_sticker().enabled())
        .unwrap_or(false)
}

#[cfg(test)]
mod unknown_key_tests {
    use super::*;

    /// 这条用例直接测**发现未知键**这件事——它守的是本次审计暴露的那个静默行为：
    /// `#[serde(default)]` + 没有 `deny_unknown_fields` 会把拼错或写错段落的键
    /// 悄悄丢掉（`push_probability_percent` 写进 `[model]` 就是实例）。
    ///
    /// 顺带钉住"已废弃但结构里仍保留的键**不算**未知"——否则每次启动都会刷一堆
    /// 噪音告警，等于把真问题淹掉。
    #[test]
    fn unknown_keys_are_reported_and_deprecated_ones_are_not() {
        let dir = std::env::temp_dir().join(format!("kovi-unknown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("应建临时目录");
        let main_path = dir.join("main.toml");
        std::fs::write(
            &main_path,
            // 前两条是"写错段落"与"拼错名字"；记忆保留期是合法键。
            "[model]
push_probability_percent = 35
typo_field = 1
[memory]
retention_days = 30
",
        )
        .expect("应写主配置");

        let found = unknown_config_keys(&main_path, &dir.join("missing-override.toml"));
        let keys = found
            .iter()
            .map(|(_, key)| key.as_str())
            .collect::<Vec<_>>();
        assert!(
            keys.contains(&"model.push_probability_percent"),
            "写错段落的键必须被报出来：{keys:?}"
        );
        assert!(keys.contains(&"model.typo_field"), "拼错的键必须被报出来");
        assert_eq!(keys.len(), 2, "合法键不该被当成未知：{keys:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// 回归（2026-09-16 线上实测）：`Option` 型字段默认 `None`，而 TOML 没有 null、
    /// 序列化会把它们整条丢掉——旧判据（"默认配置的形状"当合法键集合）于是把
    /// `proactive.main_admin` 这种**合法键**报成"不被识别、该值会被忽略"，管理后台
    /// 保存时更会当成未知键**拒收**。
    ///
    /// 判据改成"反序列化再序列化"的往返之后，这些键必须平静通过。
    #[test]
    fn option_typed_keys_are_not_reported_as_unknown() {
        let source = "[identity]\nowner_person_id = \"f3d83f2c-7619-43f5-b462-e0b2f2848902\"\n";
        let found = unknown_keys_in_source(source);
        assert!(
            found.is_empty(),
            "Option 字段是合法键，不该被报成未知：{found:?}"
        );
    }

    /// 上一条不许把门改松：同一个段落里**拼错**的键仍然要报出来。
    #[test]
    fn a_typo_next_to_an_option_key_is_still_reported() {
        assert_eq!(
            unknown_keys_in_source("[identity]\nowner_persno_id = 1\n"),
            vec!["identity.owner_persno_id".to_string()],
            "拼错的键必须仍然被报出来"
        );
    }

    /// 删掉的两个死键（审计 A12）在旧配置里会被报成未知键——这正是要的行为：
    /// 后台保存会**拒收**并指出是哪两行，而不是把它们静默忽略掉。
    #[test]
    fn removed_memory_ttl_keys_are_reported_as_unknown() {
        assert_eq!(
            unknown_keys_in_source("[memory]\nprofile_ttl_days = 90\nsummary_ttl_days = 30\n"),
            vec![
                "memory.profile_ttl_days".to_string(),
                "memory.summary_ttl_days".to_string()
            ]
        );
    }

    /// 对**仓库里那份真实 bot.conf.toml** 跑一遍：它历史上就有错位键
    /// （`push_probability_percent` 写在 `[model]` 段），正好当正样本。
    /// 这条同时是"本地配置与结构体不漂移"的回归检查。
    #[test]
    fn repository_configs_have_no_unknown_keys() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for name in ["bot.conf.toml", "bot.conf.example.toml"] {
            let config = root.join(name);
            if !config.exists() {
                continue;
            }
            let found = unknown_config_keys(&config, &config.with_extension("missing"));
            let keys = found
                .iter()
                .map(|(_, key)| key.as_str())
                .collect::<Vec<_>>();
            assert!(
                keys.is_empty(),
                "{name} 里有结构体不认识的键（会被静默忽略）：{keys:?}"
            );
        }
    }
}
