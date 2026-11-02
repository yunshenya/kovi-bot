//! # 配置管理模块
//!
//! 提供完整的配置管理功能，包括：
//! - 配置文件加载和验证
//! - 默认配置生成
//! - 线程安全的配置访问
//! - 配置验证和错误处理

pub(crate) use crate::config::group_interjection::GroupInterjectionConfig;
use crate::config::memory::MemoryConfig;
use crate::config::message_batch::MessageBatchConfig;
pub(crate) use crate::config::mood::MoodConfig;
use crate::config::poke::PokeConfig;
pub(crate) use crate::config::proactive::ParsedSpeakWindow;
pub use crate::config::proactive::{
    MotiveScoringConfig, ProactiveConfig, SpeakGateConfig, SpeakGateWindow,
};
use crate::config::prompt::Prompt;
pub(crate) use crate::config::server::ServerConfig;
use crate::config::topic::TopicConfig;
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
mod agent_runs;
mod agent_tasks;
mod circadian;
mod cognition;
mod cognitive_model;
mod consent;
mod episode;
mod executive;
mod expression;
mod feeling;
mod gag_ledger;
mod group_interjection;
/// 延后晋升的档位（§9.81）：配置里那个三值键读出来的东西。
pub use group_interjection::ShadowPromotionScope;
mod bubble_shape;
mod identity;
mod later_followup;
mod memory;
mod message_batch;
mod mind;
mod mood;
mod poke;
mod proactive;
pub(crate) mod prompt;
mod qq_call;
mod qq_sing;
mod qq_sticker;
mod qq_voice;
mod reminders;
mod reply_pacing;
pub(crate) mod self_tune;
mod server;
mod shadow;
mod silence;
mod tools;
mod topic;
mod traffic;
mod understanding;
mod vision;
mod world_model;
mod world_sensors;

pub use admin::AdminConfig;
pub use agent_runs::AgentRunConfig;
pub use agent_tasks::AgentTaskConfig;
pub use bubble_shape::BubbleShapeConfig;
pub use circadian::CircadianConfig;
pub use cognition::CognitionConfig;
pub use cognitive_model::{CognitiveModelConfig, IntrinsicConfig, ModelFallbackConfig};
pub use consent::ConsentConfig;
pub use episode::EpisodeConfig;
pub use executive::{ExecutiveConfig, ExecutiveDecisionRecordConfig, ExecutiveExpectationConfig};
pub use expression::ExpressionConfig;
pub use feeling::FeelingConfig;
pub use gag_ledger::GagLedgerConfig;
pub use identity::IdentityConfig;
pub use later_followup::LaterFollowupConfig;
pub use mind::MindConfig;
pub use poke::PokeStrategy;
pub use qq_call::QqCallConfig;
pub use qq_sing::QqSingConfig;
pub use qq_sticker::QqStickerConfig;
pub use qq_voice::QqVoiceConfig;
pub use reminders::ReminderConfig;
pub use reply_pacing::ReplyPacingConfig;
pub use server::ApiKeySource;
pub use shadow::{ShadowConfig, shadow_probe_off_warning};
pub use silence::SilenceConfig;
pub use tools::{McpServerConfig, ToolsConfig};
pub use understanding::UnderstandingConfig;
pub use vision::VisionConfig;
pub use world_model::WorldModelConfig;
pub use world_sensors::{WorldSensorConfig, WorldSensorsConfig};

/// 全局配置实例
///
/// 使用LazyLock确保线程安全的单例模式，在首次访问时加载配置
/// 配置存储在RwLock中，支持多读单写访问
static MODEL_CONFIG: LazyLock<Arc<RwLock<ModelConfig>>> = LazyLock::new(|| {
    Arc::new(RwLock::new(
        ModelConfig::load().expect("Failed to load config file"),
    ))
});

/// 社交引擎。`surf` 是 surfcore 机制的 1:1 移植（`plugins/surf`）。选 `surf`
/// 时群聊/私聊交给 `surf_entry`（P6：落库、跑 agent，经现有 OneBot 发送）。
/// 默认 `legacy` 不进入这条路径，也不会因此发出消息。
#[derive(Debug, Deserialize, Serialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// 现有链路（默认）。
    #[default]
    Legacy,
    /// surfcore 机制移植。`engine = "surf"` 时才会把排队消息发到 QQ。
    Surf,
}

/// 模型配置结构体
///
/// 包含机器人的所有配置信息，包括提示词和服务器配置
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
#[serde(default)]
pub struct ModelConfig {
    /// 社交引擎选择：`legacy`（现有链路，默认）或 `surf`（surfcore 机制移植，
    /// 见 `plugins/surf`）。`legacy` 在拿 surf 会话锁之前返回。`surf` 还要
    /// `[surf] stage` 不是 `off` 才会接手对应会话，见 `docs/surf-rollout.md`。
    engine: Engine,
    /// P8 灰度。缺省 `stage = "off"`，即使 `engine = "surf"` 也不接手会话。
    surf: surf::rollout::RolloutConfig,
    /// Canonical Yunxi identity and owner mapping.
    identity: IdentityConfig,
    /// 提示词配置
    prompt: Prompt,
    /// 服务器配置
    server_config: ServerConfig,
    /// 随机主动消息配置
    proactive: ProactiveConfig,
    /// 群聊未点名接话配置
    group_interjection: GroupInterjectionConfig,
    /// 相处信号与静默门控配置（默认只影子观察，不改变可见行为）
    silence: SilenceConfig,
    /// Lasting feelings toward people / group atmosphere (speak + proactive).
    feeling: FeelingConfig,
    /// 双过程睡眠模型（作息）。没有开关，一直运行。
    circadian: CircadianConfig,
    /// Dated shared experiences (behavioral episodes). Kill switch included.
    episode: EpisodeConfig,
    /// 长期记忆与短期上下文配置
    memory: MemoryConfig,
    /// Persistent Mind v2 state and gradual behavior activation.
    mind: MindConfig,
    /// 连续消息气泡的本地合并配置
    message_batch: MessageBatchConfig,
    /// QQ 戳一戳的醒来策略（立刻 / 并进下一条 / 只记录）。
    poke: PokeConfig,
    /// 情绪缓存与自然漂移配置
    mood: MoodConfig,
    /// Core 接管回合的会话理解（情绪 / 兴趣 / 画像）配置
    understanding: UnderstandingConfig,
    /// 话题去重配置
    topic: TopicConfig,
    /// 入站流量、排队和模型响应资源上限。
    traffic: TrafficConfig,
    /// 模型可自主调用的受限工具。
    tools: ToolsConfig,
    /// 持久化提醒任务配置。
    reminders: ReminderConfig,
    /// 回复配速（第一条气泡之前的"读 + 打字"停顿）。
    reply_pacing: ReplyPacingConfig,
    /// 私聊 / 群聊每轮气泡上限的默认值（未明确要求条数时）。
    bubble_shape: BubbleShapeConfig,
    /// "补一刀"：私聊发完一轮后低概率延时补一句。
    later_followup: LaterFollowupConfig,
    /// 决策 shadow（反事实通道）的提问限额。
    shadow: ShadowConfig,
    /// 跨群问答任务配置。
    agent_tasks: AgentTaskConfig,
    /// 通用持久化 Agent Run 配置。
    agent_runs: AgentRunConfig,
    /// 世界传感器框架配置（默认关闭，增量化）。
    world_sensors: WorldSensorsConfig,
    /// World Model v4 运行时配置（shadow 模式，默认关闭）。
    world_model: WorldModelConfig,
    /// 梗账本配置（许诺/常驻梗/记仇的结构化有界状态）。
    gag_ledger: GagLedgerConfig,
    /// 图片理解 Provider 路由配置。
    vision: VisionConfig,
    /// QQ 实时语音通话配置（默认关闭）。
    qq_call: QqCallConfig,
    /// 芸汐主动发语音消息的配置（默认关闭）。
    qq_voice: QqVoiceConfig,
    /// 芸汐唱歌的配置（默认关闭）。
    qq_sing: QqSingConfig,
    /// 芸汐发表情包的自有素材库配置（默认关闭）。
    qq_sticker: QqStickerConfig,
    /// Executive v3 deterministic control configuration.
    executive: ExecutiveConfig,
    /// 表达判定的运维面阈值（默认值取自 Core 的判据表）。
    expression: ExpressionConfig,
    /// 认知节拍与证据判据（默认值取自 Core 的判据表）。
    cognition: CognitionConfig,
    /// Intrinsic model and bounded fallback configuration.
    #[serde(rename = "model")]
    model: CognitiveModelConfig,
    /// 自带 Web 管理后台（配置 + 记忆）。
    admin: AdminConfig,
    /// 高风险 QQ 动作的单次同意窗口。缺省即文档里的 10 分钟 / 5 分钟。
    consent: ConsentConfig,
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
        self.prompt.validate()?;

        self.proactive.validate()?;
        self.group_interjection.validate()?;
        self.shadow.validate()?;
        self.silence.validate()?;
        self.feeling.validate()?;
        self.circadian.validate()?;
        self.episode.validate()?;
        self.memory.validate()?;
        self.mind.validate()?;
        self.message_batch.validate()?;
        self.poke.validate()?;
        self.mood.validate()?;
        self.understanding.validate()?;
        self.topic.validate()?;
        self.traffic.validate()?;
        self.tools.validate()?;
        self.reminders.validate()?;
        self.reply_pacing.validate()?;
        self.bubble_shape.validate()?;
        self.later_followup.validate()?;
        self.agent_tasks.validate()?;
        self.agent_runs.validate()?;
        self.world_sensors.validate()?;
        self.world_model.validate()?;
        self.gag_ledger.validate()?;
        self.vision.validate()?;
        self.qq_call.validate()?;
        self.qq_voice.validate()?;
        self.qq_sing.validate()?;
        self.qq_sticker.validate()?;
        if self.qq_sing.enabled() && !self.qq_voice.enabled() {
            return Err(anyhow::anyhow!(
                "启用 qq_sing 需要同时启用 qq_voice：唱歌复用语音消息的暂存目录与 NapCat 路径映射"
            ));
        }
        self.executive.validate()?;
        self.expression.validate()?;
        self.cognition.validate()?;
        self.model.validate()?;
        self.admin.validate()?;
        self.consent.validate()?;
        if !self.vision.mcp_server().is_empty() && !self.tools.enabled() {
            return Err(anyhow::anyhow!(
                "配置 vision.mcp_server 时必须启用 tools.enabled"
            ));
        }
        if !self.vision.mcp_server().is_empty()
            && !self
                .tools
                .mcp_servers()
                .iter()
                .any(|server| server.name() == self.vision.mcp_server())
        {
            return Err(anyhow::anyhow!(
                "vision.mcp_server 必须对应 tools.mcp_servers 中已配置的服务"
            ));
        }

        info!("配置验证通过");
        Ok(())
    }

    pub fn prompt(&self) -> &Prompt {
        &self.prompt
    }

    pub fn identity(&self) -> &IdentityConfig {
        &self.identity
    }

    pub fn server_config(&self) -> &ServerConfig {
        &self.server_config
    }

    pub fn proactive(&self) -> &ProactiveConfig {
        &self.proactive
    }

    pub fn group_interjection(&self) -> &GroupInterjectionConfig {
        &self.group_interjection
    }

    pub fn silence(&self) -> &SilenceConfig {
        &self.silence
    }

    pub fn circadian(&self) -> &CircadianConfig {
        &self.circadian
    }

    pub fn feeling(&self) -> &FeelingConfig {
        &self.feeling
    }

    pub fn episode(&self) -> &EpisodeConfig {
        &self.episode
    }

    pub fn memory(&self) -> &MemoryConfig {
        &self.memory
    }

    pub fn mind(&self) -> &MindConfig {
        &self.mind
    }

    pub fn message_batch(&self) -> &MessageBatchConfig {
        &self.message_batch
    }

    pub fn poke(&self) -> &PokeConfig {
        &self.poke
    }

    pub fn mood(&self) -> &MoodConfig {
        &self.mood
    }

    pub fn understanding(&self) -> &UnderstandingConfig {
        &self.understanding
    }

    pub fn topic(&self) -> &TopicConfig {
        &self.topic
    }

    pub fn traffic(&self) -> &TrafficConfig {
        &self.traffic
    }

    pub fn tools(&self) -> &ToolsConfig {
        &self.tools
    }

    pub fn reply_pacing(&self) -> &ReplyPacingConfig {
        &self.reply_pacing
    }

    pub fn bubble_shape(&self) -> &BubbleShapeConfig {
        &self.bubble_shape
    }

    pub fn later_followup(&self) -> &LaterFollowupConfig {
        &self.later_followup
    }

    pub fn reminders(&self) -> &ReminderConfig {
        &self.reminders
    }

    pub fn shadow(&self) -> &ShadowConfig {
        &self.shadow
    }

    /// **仅供测试**：就地改 `[group_interjection]` 那一节再装回去。
    ///
    /// 与 `set_shadow_limits_for_test` 同一个理由：拼一份全新默认配置再 `install`，
    /// 会把**别的节**也换成默认值，而 `install` 是进程级替换——并行跑的用例
    /// 在那几十微秒里读到的就是那份默认值。就地改则只动这一节。
    #[cfg(test)]
    pub(crate) fn set_group_interjection_for_test<F>(&mut self, edit: F)
    where
        F: FnOnce(&mut crate::config::GroupInterjectionConfig),
    {
        edit(&mut self.group_interjection);
    }

    /// **仅供测试**：就地改理解闸门那一节，避免 `install` 一份全新默认配置
    /// 把并行用例的其它节一起换掉。
    #[cfg(test)]
    pub(crate) fn set_understanding_for_test<F>(&mut self, edit: F)
    where
        F: FnOnce(&mut crate::config::UnderstandingConfig),
    {
        edit(&mut self.understanding);
    }

    /// **仅供测试**：就地改视觉 / 配图那一节。
    #[cfg(test)]
    pub(crate) fn set_vision_for_test<F>(&mut self, edit: F)
    where
        F: FnOnce(&mut crate::config::VisionConfig),
    {
        edit(&mut self.vision);
    }

    /// **仅供测试**：就地把 shadow 那一节的限额改掉。
    ///
    /// 为什么需要它，而不是让用例自己拼一份 TOML：拼出来的是一份**全新默认配置**
    /// （世界模型关、提示词空……），而 `install` 是进程级替换——**并行跑的其他用例**
    /// 在那几十微秒里读到的就是这份默认值。实测过：用 TOML 拼配置的那一版，
    /// 世界模型那条用例会以约 20% 的概率变红（20 轮 4 次），而基线 20 轮 0 次。
    /// 就地改一节则只动这一节。
    #[cfg(test)]
    pub(crate) fn set_shadow_limits_for_test(&mut self, ask_burst: u32, ask_per_hour: u32) {
        self.shadow = self
            .shadow
            .clone()
            .with_limits_for_test(ask_burst, ask_per_hour);
    }

    pub fn agent_tasks(&self) -> &AgentTaskConfig {
        &self.agent_tasks
    }

    pub fn agent_runs(&self) -> &AgentRunConfig {
        &self.agent_runs
    }

    pub fn world_sensors(&self) -> &WorldSensorsConfig {
        &self.world_sensors
    }

    pub fn world_model(&self) -> &WorldModelConfig {
        &self.world_model
    }

    pub fn gag_ledger(&self) -> &GagLedgerConfig {
        &self.gag_ledger
    }

    pub fn vision(&self) -> &VisionConfig {
        &self.vision
    }

    pub fn qq_call(&self) -> &QqCallConfig {
        &self.qq_call
    }

    pub fn qq_voice(&self) -> &QqVoiceConfig {
        &self.qq_voice
    }

    pub fn qq_sing(&self) -> &QqSingConfig {
        &self.qq_sing
    }

    pub fn qq_sticker(&self) -> &QqStickerConfig {
        &self.qq_sticker
    }

    pub fn executive(&self) -> &ExecutiveConfig {
        &self.executive
    }

    /// 表达判定的阈值（默认值就是 Core 那套判据表）。
    #[must_use]
    pub const fn expression(&self) -> &ExpressionConfig {
        &self.expression
    }

    /// 认知节拍与证据判据。
    #[must_use]
    pub const fn cognition(&self) -> &CognitionConfig {
        &self.cognition
    }

    pub fn model(&self) -> &CognitiveModelConfig {
        &self.model
    }

    /// 配置的社交引擎（`engine = "legacy" | "surf"`）。legacy 时入站链路完全不变。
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

    #[must_use]
    pub const fn consent(&self) -> &ConsentConfig {
        &self.consent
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
    let Ok(config) = toml_edit::de::from_str::<ModelConfig>(source) else {
        return Vec::new();
    };
    let Ok(round_trip) = toml_edit::ser::to_document(&config) else {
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
            // 前两条是"写错段落"与"拼错名字"；群聊续聊上限是合法键。
            "[model]
push_probability_percent = 35
typo_field = 1
[proactive]
autonomous_conversation_group_max_turns = 1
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
        let source = "[proactive]\nmain_admin = 3052405886\n[identity]\nowner_person_id = \"f3d83f2c-7619-43f5-b462-e0b2f2848902\"\n";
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
            unknown_keys_in_source("[proactive]\nmain_admni = 1\n"),
            vec!["proactive.main_admni".to_string()],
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

    #[test]
    fn removed_world_model_enable_switch_is_reported_as_unknown() {
        assert_eq!(
            unknown_keys_in_source("[world_model]\nenabled = false\n"),
            vec!["world_model.enabled".to_string()],
            "World Model 是必选模块，旧总开关必须被明确报为未知键"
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

/// 数据标注批次目录的默认名（相对运行时目录）。
pub const DEFAULT_ANNOTATION_DIR: &str = "turngate";

/// 数据标注批次目录（管理后台的「标注」页读写它）。
///
/// 相对路径以运行时目录为基准：生产部署里 `current/` 是只读发布目录
/// （systemd `ProtectSystem=strict`），只有运行时目录可写；开发机上没有
/// `KOVI_READY_FILE`，于是落在工作目录下。配置为绝对路径时原样使用。
pub fn annotation_dir_path() -> PathBuf {
    let configured = MODEL_CONFIG
        .read()
        .map(|config| config.admin().annotation_dir().trim().to_owned())
        .unwrap_or_default();
    let configured = if configured.is_empty() {
        DEFAULT_ANNOTATION_DIR.to_owned()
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

/// 只读一个档位：**延后晋升**（§9.81）开到哪一档。
///
/// 与 `qq_voice_enabled` 同一个形状：配置未就绪时返回 `Off`（= 不开），
/// 而不是 panic——它挂在入站路径上，那里绝不能因为配置还没装好就崩。
/// 反事实提问的令牌桶参数 `(burst, per_hour)`；配置没装好时返回 `None`。
///
/// 返回元组而不是 `ShadowAskPolicy`：那个类型在 `yunxi` 里是 crate 私有，
/// 为了一个读配置的入口去放宽它的可见性不划算。
pub fn shadow_ask_limits() -> Option<(u32, u32)> {
    let config = MODEL_CONFIG.read().ok()?;
    let shadow = config.shadow();
    Some((shadow.ask_burst(), shadow.ask_per_hour()))
}

/// 阳性对照的抽样百分比；配置没装好时返回 `None`（调用方按"不抽"处理）。
pub fn shadow_positive_control_percent() -> Option<u8> {
    let config = MODEL_CONFIG.read().ok()?;
    Some(config.shadow().positive_control_percent())
}

pub fn promote_shadow_candidates_scope() -> ShadowPromotionScope {
    MODEL_CONFIG
        .read()
        .map(|config| config.group_interjection().promote_shadow_candidates())
        .unwrap_or(ShadowPromotionScope::Off)
}

/// 只读一个布尔开关：调用方（提示词组装、投递）只需要问「能不能发语音」，
/// 不该为这一个 bit 克隆整份配置。配置未就绪时返回 false。
pub fn qq_voice_enabled() -> bool {
    MODEL_CONFIG
        .read()
        .map(|config| config.qq_voice().enabled())
        .unwrap_or(false)
}

/// 同上，问「能不能唱歌」。
pub fn qq_sing_enabled() -> bool {
    MODEL_CONFIG
        .read()
        .map(|config| config.qq_sing().enabled())
        .unwrap_or(false)
}

/// 同上，问「能不能发表情包」。
pub fn qq_sticker_enabled() -> bool {
    MODEL_CONFIG
        .read()
        .map(|config| config.qq_sticker().enabled())
        .unwrap_or(false)
}

/// 配置还没装好时返回 `None`，调用方用代码里的默认闸门。
pub(crate) fn loaded_mood_config() -> Option<MoodConfig> {
    MODEL_CONFIG.read().ok().map(|config| config.mood().clone())
}

#[cfg(test)]
mod tests {
    use super::{ModelConfig, Prompt, ShadowPromotionScope};
    use config::{Config, FileFormat};
    use std::path::Path;

    /// `engine` 缺省为 legacy；`surf` 可解析；其他值拒绝（P0 只解析）。
    #[test]
    fn engine_key_parses_and_defaults_to_legacy() {
        use super::Engine;
        let empty: ModelConfig = kovi::toml::from_str("").expect("空配置可解析");
        assert_eq!(empty.engine(), Engine::Legacy);
        let surf: ModelConfig = kovi::toml::from_str("engine = \"surf\"\n").expect("surf 可解析");
        assert_eq!(surf.engine(), Engine::Surf);
        let legacy: ModelConfig =
            kovi::toml::from_str("engine = \"legacy\"\n").expect("legacy 可解析");
        assert_eq!(legacy.engine(), Engine::Legacy);
        assert!(kovi::toml::from_str::<ModelConfig>("engine = \"other\"\n").is_err());
    }

    /// 灰度缺省是 off，且 `engine = "surf"` 单独并不打开 tick。阶段值写错则拒绝解析。
    #[test]
    fn surf_stage_defaults_off_and_does_not_open_the_tick() {
        use surf::rollout::RolloutStage;
        let empty: ModelConfig = kovi::toml::from_str("").expect("空配置可解析");
        assert_eq!(empty.engine(), super::Engine::Legacy);
        assert_eq!(empty.surf_rollout().stage(), RolloutStage::Off);
        assert!(!empty.surf_rollout().tick_open(false));
        assert!(!empty.surf_rollout().tick_open(true));
        assert!(empty.surf_rollout().purpose_enabled());
        assert!(!empty.surf_rollout().greetings_enabled());
        assert!(empty.surf_rollout().history_enabled());
        assert!(!empty.surf_rollout().slang_auto_apply());

        let owner: ModelConfig = kovi::toml::from_str(
            "engine = \"surf\"\n[surf]\nstage = \"owner\"\npurpose_enabled = false\n",
        )
        .expect("owner 阶段可解析");
        assert!(owner.surf_rollout().tick_open(true));
        assert!(!owner.surf_rollout().tick_open(false));
        assert!(owner.surf_rollout().claims_private(7, "7"));
        assert!(!owner.surf_rollout().claims_group(1));
        assert!(!owner.surf_rollout().purpose_enabled());
        assert!(owner.surf_rollout().history_enabled());

        let group: ModelConfig =
            kovi::toml::from_str("[surf]\nstage = \"group\"\npilot_group = 99\n")
                .expect("group 阶段可解析");
        assert!(group.surf_rollout().claims_group(99));
        assert!(!group.surf_rollout().claims_group(100));
        assert!(group.surf_rollout().claims_private(5, "5"));
        assert!(!group.surf_rollout().claims_private(6, "5"));

        let full: ModelConfig =
            kovi::toml::from_str("[surf]\nstage = \"full\"\n").expect("full 阶段可解析");
        assert!(full.surf_rollout().claims_group(1));
        assert!(full.surf_rollout().claims_private(1, ""));
        assert!(
            super::unknown_keys_in_source(
                "engine = \"legacy\"\n[surf]\nstage = \"off\"\npilot_group = 0\npurpose_enabled = true\ngreetings_enabled = false\nhistory_enabled = true\nslang_auto_apply = false\n"
            )
            .is_empty()
        );
        assert!(kovi::toml::from_str::<ModelConfig>("[surf]\nstage = \"everyone\"\n").is_err());
        let negative: ModelConfig =
            kovi::toml::from_str("[surf]\npilot_group = -1\n").expect("负数仍能反序列化");
        assert!(negative.surf_rollout().validate().is_err());
    }

    /// 主配置写入必须叠加磁盘上的运行时覆盖——那才是写完重新加载会得到的配置。
    ///
    /// 单独校验主配置的后果不只是"误判跨段规则"：管理后台 `install` 的是校验结果，
    /// 于是覆盖会**当场从内存里失效**（磁盘上还在），要等下次重启才回来。这条同时
    /// 钉住"旧行为会丢覆盖"，免得有人把合并那步删掉。
    /// 发布后要做的生产配置变更，先在这里按真实合并路径验一遍。
    ///
    /// 现场长这样：主配置 `bot.conf.toml` 里还是**旧的两段全文**（人格 + 场景各写一份，
    /// 且以"你叫芸汐…"开头），override 里新增 `[prompt]` 的 persona + 场景差异。
    /// 合并后必须满足两件事：三段都来自 override；`group_prompt()` 拼出来的人格**只出现
    /// 一次**——否则新代码会把 persona 接在旧全文前面，一轮里说两遍她是谁。
    #[test]
    fn persona_override_replaces_the_duplicated_legacy_prompts() {
        let dir = std::env::temp_dir().join(format!("kovi-persona-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("应建临时目录");
        let override_path = dir.join("bot.conf.override.toml");

        // 主配置：旧写法（人格抄进两份，且是线上那种开头）。
        let main = "[prompt]\n\
                    system_prompt = \"你叫芸汐，是一个温柔的女孩子。群聊规则若干。\"\n\
                    private_prompt = \"你叫芸汐，是一个温柔的女孩子。私聊规则若干。\"\n";

        std::fs::write(
            &override_path,
            "[prompt]\n\
             persona = \"你叫芸汐，是一个温柔、害羞、慢热而认真的女孩子。\"\n\
             system_prompt = \"群聊场景：在群里像朋友一样自然参与。\"\n\
             private_prompt = \"私聊场景：像熟悉已久的朋友一样亲近。\"\n",
        )
        .expect("应写临时覆盖");

        let merged = super::validate_main_candidate_with_override(main, &override_path)
            .expect("主配置 + 覆盖应通过校验");
        let prompt = merged.prompt();
        assert_eq!(
            prompt.persona(),
            "你叫芸汐，是一个温柔、害羞、慢热而认真的女孩子。"
        );
        assert_eq!(
            prompt.system_prompt(),
            "群聊场景：在群里像朋友一样自然参与。"
        );
        assert_eq!(
            prompt.private_prompt(),
            "私聊场景：像熟悉已久的朋友一样亲近。"
        );

        let group = prompt.group_prompt();
        let direct = prompt.direct_prompt();
        assert_eq!(
            group.matches("你叫芸汐").count(),
            1,
            "人格只能说一次：{group}"
        );
        assert_eq!(
            direct.matches("你叫芸汐").count(),
            1,
            "人格只能说一次：{direct}"
        );
        assert!(!group.contains("群聊规则若干"), "旧全文不该留下：{group}");
        assert!(group.contains("群聊场景："), "场景差异要跟上：{group}");

        // 对照：没有 override 时读到的还是旧写法——这正是发布后必须推配置的原因。
        let alone = super::validate_candidate(main).expect("候选主配置本身合法");
        assert_eq!(
            alone.prompt().persona(),
            Prompt::default().persona(),
            "旧主配置里没有 persona，读到的是代码默认值"
        );
        assert!(alone.prompt().system_prompt().contains("你叫芸汐"));

        std::fs::remove_file(&override_path).ok();
        std::fs::remove_dir(&dir).ok();
    }

    #[test]
    fn main_candidate_keeps_the_runtime_override() {
        let dir = std::env::temp_dir().join(format!("kovi-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("应建临时目录");
        let override_path = dir.join("bot.conf.override.toml");
        std::fs::write(&override_path, "[vision]\nprovider = \"intrinsic\"\n")
            .expect("应写临时覆盖");

        // 候选主配置里的**合法**键。原先这里写的是 `[model] push_probability_percent`，
        // 而那个键属于 `[proactive]`——`ModelConfig` 没有 `deny_unknown_fields`，于是它
        // 被静默忽略，测试却照样通过（等于没验证任何东西，还让日志刷出一条未知键告警）。
        // 改成真实存在的键，并顺手断言"覆盖没点名的键来自主配置"，这才是在验合并语义。
        let main = "[proactive]\npush_probability_percent = 35\n";

        // 合并后的结果里，覆盖说了算。
        let merged = super::validate_main_candidate_with_override(main, &override_path)
            .expect("候选主配置 + 覆盖应通过校验");
        assert_eq!(
            merged.vision().provider(),
            "intrinsic",
            "主配置里的缺省不该盖掉覆盖"
        );
        assert_eq!(
            merged.proactive().push_probability_percent(),
            35,
            "覆盖没点名的键必须来自主配置（合并是深合并不是整体替换）"
        );

        // 对照：单独解析候选主配置（旧行为）拿不到覆盖的值。
        let alone = super::validate_candidate(main).expect("候选主配置本身合法");
        assert_ne!(
            alone.vision().provider(),
            "intrinsic",
            "旧行为（只解析主配置）会丢掉覆盖——这正是要被修掉的地方"
        );

        // 覆盖不存在时就是纯主配置，不该报错。
        let missing = super::validate_main_candidate_with_override(main, &dir.join("nope.toml"))
            .expect("没有覆盖文件时应按纯主配置处理");
        assert_eq!(missing.vision().provider(), alone.vision().provider());

        std::fs::remove_file(&override_path).ok();
        std::fs::remove_dir(&dir).ok();
    }

    #[test]
    fn complete_default_configuration_is_valid() {
        assert!(ModelConfig::default().validate().is_ok());
    }

    #[test]
    fn repository_configuration_loads_with_all_sections() {
        let config = ModelConfig::load().expect("仓库配置应可加载");
        assert_eq!(config.server_config().thinking_mode(), "disabled");
        assert_eq!(config.memory().max_entries(), 50_000);
        assert_eq!(config.mood().cache_ttl_secs(), 300);
        assert!(
            config.understanding().core_owned_enabled(),
            "仓库配置里 Core 回合的会话理解默认开启"
        );
        assert_eq!(config.topic().recent_topic_cooldown_secs(), 604_800);
        // 新加的两段真的被读到了（配置默认值 = Core 默认值，所以这里比的是 Core）。
        assert_eq!(
            config
                .expression()
                .apply(yunxi_core::CognitiveParameters::default()),
            yunxi_core::CognitiveParameters::default(),
            "仓库配置里的 [expression] 应与 Core 判据表一致"
        );
        assert_eq!(
            config.cognition().tick_tuning().expect("valid ticks"),
            yunxi_core::TickTuning::default(),
            "仓库配置里的 [cognition.ticks] 应与 Core 节拍表一致"
        );
        assert_eq!(
            config.cognition().confidence_tuning(),
            yunxi_core::ConfidenceTuning::default(),
            "仓库配置里的 [cognition.evidence] 应与 Core 证据表一致"
        );
        assert!(!config.prompt().system_prompt().contains("NEXT_MESSAGE"));
        assert!(!config.prompt().private_prompt().contains("NEXT_MESSAGE"));
        assert!(!config.prompt().system_prompt().contains("回复协议"));
        assert!(!config.prompt().private_prompt().contains("回复协议"));
        assert!(!config.prompt().system_prompt().contains("silent 决策"));
        assert!(!config.prompt().private_prompt().contains("silent 决策"));
        assert!(!config.prompt().system_prompt().contains("REPLY_ACTION"));
        assert!(!config.prompt().private_prompt().contains("REPLY_ACTION"));
        // 结构化动作的契约随 `reply_action` 工具下发（AGENTS.md 第 6 条），
        // 不许再回到常驻提示词里；字段名同样不该在提示词里出现。
        assert!(!config.prompt().system_prompt().contains("reply_action"));
        assert!(!config.prompt().private_prompt().contains("reply_action"));
        assert!(
            !config
                .prompt()
                .system_prompt()
                .contains("at_current_sender")
        );
        assert!(
            !config
                .prompt()
                .private_prompt()
                .contains("at_current_sender")
        );
    }

    /// **发布出去的群聊节奏必须仍然是"收着"的，而且三只表不能套反。**
    ///
    /// 未点名插话仍至少两分钟一条、概率不超过 15%、延后晋升不是 `all`。
    /// 接续间隔是正数（0 会逐条接），并且短于焦点寿命和接续窗口，否则
    /// 「正在跟这个人说话」的整段时间都坐在「还不许开口」里面。
    /// 点名是短停顿，不是一分钟冷却。
    ///
    /// 变异：把 `continuation_reply_gap_secs` 改回 0，或改得 ≥ 焦点寿命 ⇒ 这条红。
    #[test]
    fn shipped_group_pacing_keeps_unsolicited_replies_rationed() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for name in ["bot.conf.toml", "bot.conf.example.toml"] {
            let path = root.join(name);
            if !path.exists() {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("读配置");
            let config = Config::builder()
                .add_source(config::File::from_str(&source, FileFormat::Toml))
                .build()
                .and_then(|config| config.try_deserialize::<ModelConfig>())
                .unwrap_or_else(|error| panic!("{name} 应可反序列化：{error}"));
            let group = config.group_interjection();
            group
                .validate()
                .unwrap_or_else(|error| panic!("{name} 的群聊节奏配置自身不合法：{error}"));
            let continuation_gap = group.effective_continuation_reply_gap_secs();
            assert!(
                continuation_gap > 0,
                "{name}: 接续间隔被放回 0——那是「每句都接」的主通道",
            );
            assert!(
                continuation_gap < group.continuation_focus_ttl_secs(),
                "{name}: 接续间隔 {continuation_gap}s 不短于焦点 {}s，窗口在她能开口前就关了",
                group.continuation_focus_ttl_secs(),
            );
            assert!(
                continuation_gap < group.continuation_window_secs(),
                "{name}: 接续间隔 {continuation_gap}s 不短于接续窗口 {}s",
                group.continuation_window_secs(),
            );
            assert!(
                group.reply_gap_secs() >= 120,
                "{name}: 未点名主动开口的下限只有 {} 秒",
                group.reply_gap_secs(),
            );
            assert!(
                group.continuation_window_secs() <= group.reply_gap_secs(),
                "{name}: 接续窗口({}) 超过未点名回复间隔({})——窗口会变成常开，低频抽样作废",
                group.continuation_window_secs(),
                group.reply_gap_secs(),
            );
            assert!(
                group.promote_shadow_candidates() != ShadowPromotionScope::All,
                "{name}: 延后晋升又开成 all 了——它会把「已经决定不接」的消息补回 Core",
            );
            let addressed_gap = group.effective_addressed_reply_gap_secs();
            assert!(
                (1..=30).contains(&addressed_gap),
                "{name}: 点名停顿应是 1..=30 秒的短拍，现在是 {addressed_gap} 秒",
            );
            assert!(
                group.response_probability_percent() <= 15,
                "{name}: 未点名接话概率又抬到 {}%",
                group.response_probability_percent(),
            );
            assert!(
                group.group_max_output_tokens() <= 60,
                "{name}: 群聊输出长度又放到 {} tokens",
                group.group_max_output_tokens(),
            );
        }
    }

    /// 群里刚说完可以再补一句，而且这一拍是短的。0 句等于没有第二拍；
    /// 把空闲或冷却抬回未点名的两分钟，补句又会和插话用同一只表。
    #[test]
    fn shipped_group_second_beat_is_one_short_turn() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for name in ["bot.conf.toml", "bot.conf.example.toml"] {
            let path = root.join(name);
            if !path.exists() {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("读配置");
            let config = Config::builder()
                .add_source(config::File::from_str(&source, FileFormat::Toml))
                .build()
                .and_then(|config| config.try_deserialize::<ModelConfig>())
                .unwrap_or_else(|error| panic!("{name} 应可反序列化：{error}"));
            let proactive = config.proactive();
            assert_eq!(
                proactive.autonomous_conversation_group_max_turns(),
                1,
                "{name}: 群第二拍应恰好 1 句，现在是 {}",
                proactive.autonomous_conversation_group_max_turns(),
            );
            assert!(
                proactive.autonomous_conversation_group_idle_secs() <= 20,
                "{name}: 群第二拍的安静窗口又长回 {} 秒",
                proactive.autonomous_conversation_group_idle_secs(),
            );
            assert!(
                proactive.autonomous_conversation_group_cooldown_secs()
                    <= config
                        .group_interjection()
                        .effective_continuation_reply_gap_secs()
                        .max(20),
                "{name}: 群第二拍冷却 {} 秒长过接续间隔",
                proactive.autonomous_conversation_group_cooldown_secs(),
            );
        }
    }

    #[test]
    fn shipped_example_configuration_deserializes() {
        // bot.conf.example.toml 是发布流程实际使用的生产模板（部署工作流会把它
        // 拷成 bot.conf.toml 再按 Secrets 打补丁）。它里面的地址是故意不可用的
        // 占位值，所以这里只校验语法与字段类型，不跑 validate()。
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bot.conf.example.toml");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("无法读取 {}: {error}", path.display()));
        let config = Config::builder()
            .add_source(config::File::from_str(&source, FileFormat::Toml))
            .build()
            .and_then(|config| config.try_deserialize::<ModelConfig>())
            .expect("仓库示例配置应可反序列化");
        // 通话段已随部署启用，这里确认它填的是真实可用的地址形态（回环 + 完整路径），
        // 避免把占位值带进生产。
        assert!(
            config.qq_call().validate().is_ok(),
            "示例配置里的通话配置必须通过校验"
        );
    }

    #[test]
    fn legacy_executive_sections_are_tolerated() {
        // Existing deployments still carry the now-removed Executive sections
        // (their consumers, the CandidateEvaluator, ReflectionController,
        // GoalArbitrator and SelfConsistencyMonitor, were removed). serde
        // without deny_unknown_fields must ignore those keys so a live
        // bot.conf.toml keeps loading.
        //
        // 2026-09-19 又删了三段，它们是同一条路上的后来者，所以一并钉在这里：
        // `[executive.confidence]`（读者是已被 `calibration.rs` 取代的
        // `executive::confidence`）、`[executive.attention_budget]`（唯一入口
        // `try_consume_attention` 从没有调用方）、`[executive.conflict]`
        // （冲突那条线整体删除：没有生产端登记过任何一条冲突）、`[executive.plan]`
        // （计划那份投影同样没有生产端，端口与类型一起删了）。线上那份
        // bot.conf.toml 还留着这几段，**加载必须照样成功**——否则一次二进制
        // 升级就会让已经在跑的部署起不来。
        let source = r#"
            [executive]
            enabled = true
            [executive.priority]
            aging_enabled = true
            [executive.consistency]
            severe_threshold = 0.70
            blocking_threshold = 0.92
            [executive.candidate]
            max_candidates = 4
            [executive.reflection]
            deep_budget_per_day = 4
            [executive.confidence]
            max_normal_delta = 0.20
            [executive.attention_budget]
            capacity = 20.0
            critical_reserve = 6.0
            [executive.conflict]
            threshold = 0.60
            max_active = 16
            [executive.plan]
            max_revisions = 3
        "#;
        let config = Config::builder()
            .add_source(config::File::from_str(source, FileFormat::Toml))
            .build()
            .and_then(|config| config.try_deserialize::<ModelConfig>())
            .expect("legacy executive sections must be tolerated");
        assert!(config.executive().validate().is_ok());
    }
}
