// SPDX-License-Identifier: GPL-3.0-only
//! 独立无 QQ 芸汐多人群聊与个人常驻服务（Axum HTTP + SSE + 社交动力学 INTACT-JEPA + 多平台群适配网关）。

use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        Html, IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, post},
};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, broadcast, mpsc, watch};
use yunxi_contracts::embodiment::{
    ActionAffordance, EmbodimentCommand, EmbodimentManifest, OpenObservation, OutcomeFeedback,
};
use yunxi_contracts::identity::{
    AccountBinding, AgentId, PlatformKind, Principal, PrincipalId, PrincipalRole, Space, SpaceId,
    SpaceKind,
};
use yunxi_runtime::continuous::{
    ATMO_HEAD_PARAM_COUNT, AgentSnapshot, CerebellarTimingSampleOutput, CircadianDriveInput,
    ContinuousAgent, ContinuousConfig, CrowdAtmosphere, CrowdMessage, EpisodicActionKind,
    ExternalAction, GlobalWorkspaceBroadcast, GlobalWorkspaceInput, HABIT_FEATURE_DIM,
    HABIT_NET_PARAM_COUNT, HabitAction, HabitFeatures, HabitPolicy, HopfieldRecallResult,
    InMemoryCognitiveExecutor, InitiativeEvaluation, InitiativeEventKind, InitiativeTimelineEvent,
    IntactJepaHabitPolicy, IntactJepaModel, IntactJepaReport, IntactJepaTrainConfig,
    IntactJepaTrainer, IntactJepaWeights, LifeActivityKind, LoopTraceEntry, MemoryClarityTier,
    MemoryPolicyModulation, MemoryRecallScope, MemorySparkCandidate, MentalStateBelief,
    NeuralBrainSuite, OnlineAdaptationOutcome, OpenToolDescriptor, OpenToolRoutePrediction,
    OpenWorldBrain, PROSPECTIVE_SCHEMA_VERSION, PerceptionEvent, SelfEvent, SensorimotorTelemetry,
    SetAttentionOutput, SocialCrowdAnalyzer, TomTurnObservation, ToolRouteClass,
    ToolRoutePrediction, TriggerReason, WorldTransition, assess_memory_write_worthiness,
    build_cerebellar_timing_features, build_tom_context_features, build_tom_turn_features,
    build_wm_gate_features, cosine_sim_16, format_relative_time_zh,
    generate_social_crowd_transitions, social_awkward_risk_obs, social_warm_goal_obs,
    split_atomic_memory_clauses, text_to_semantic_16, train_social_crowd_jepa,
};

use super::adapters::{NormalizedInbound, parse_platform_webhook, thirty_person_crowd_script};
use super::llm::{
    DialogueTurn, LlmConfig, LlmTurnOutcome, NativeToolInvocation, ReplyContext, ToolRoundFeedback,
    compose_autonomous_life_moment, decide_jarvis_turn, describe_image_with_vlm,
};
use super::multimodal::{
    CameraLiveState, MAX_AUDIO_BYTES, MAX_IMAGE_BYTES, MediaAttachment, MediaStore,
    MultimodalConfig, analyze_and_normalize_image, audio_to_actor_signal, call_stt_api,
    call_tts_api, call_yunxi_asr, call_yunxi_sing, call_yunxi_tts, decode_base64_media,
    extract_wav_acoustic_features, vision_to_actor_signal, vision_to_affect_features,
};
use super::persona::PersonaConfig;
use super::sensors::{
    HostAlertTracker, HostMetrics, ReminderItem, ReminderStore, SensorThresholds, UrlWatchStatus,
    WorldSignal, collect_host_metrics, encode_world_observation, fetch_chengdu_weather,
    probe_urls_with_diff,
};
use super::tools::{
    ApprovalStore, NoteStore, Tainted, ToolAccessTier, ToolCallRequest, ToolExecutionRecord,
    builtin_tool_specs, is_high_consequence_tool, is_untrusted_output_tool,
    is_voice_expression_tool, requires_approval_when_tainted, run_approved_restart_service,
    run_check_url, run_inspect_service, run_web_search, truncate_chars, validate_public_http_url,
    validate_systemd_unit,
};
use super::ui::JARVIS_INDEX_HTML;

const CONSOLE_SPACE_ID: &str = "space:jarvis:console";
const LOBBY_ROOM_ID: &str = "room:crowd-lobby";
const DEV_ROOM_ID: &str = "room:dev-group";
const MAX_WORLD_TRANSITIONS: usize = 512;
const MAX_CHAT_HISTORY: usize = 120;
const MAX_BRAIN_LOG: usize = 80;
const MAX_TOOL_LOG: usize = 80;
const MAX_TOOL_ROUNDS: usize = 3;

#[derive(Clone, Debug)]
pub struct JarvisConfig {
    pub bind_addr: String,
    pub state_dir: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub poll_interval_secs: u64,
    pub watch_urls: Vec<String>,
    pub watch_services: Vec<String>,
    pub explicit_token: Option<String>,
}

impl Default for JarvisConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:7098".into(),
            state_dir: PathBuf::from("runtime/jarvis"),
            config_dir: std::env::current_dir().ok(),
            poll_interval_secs: 15,
            watch_urls: Vec::new(),
            watch_services: Vec::new(),
            explicit_token: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatRecord {
    pub at_ms: i64,
    pub room_id: String,
    pub role: String,
    pub sender_name: String,
    pub layer: Option<String>,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<MediaAttachment>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrainDecisionEntry {
    pub at_ms: i64,
    pub room_id: String,
    pub trigger_summary: String,
    pub decision: String,
    pub layer: String,
    pub speak_net_gain: Option<f64>,
    pub crowd_summary: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomMeta {
    pub id: String,
    pub title: String,
    pub platform: String,
    pub is_group: bool,
    pub member_count: u32,
}

#[derive(Clone, Debug, Serialize)]
struct SseEventPayload {
    kind: String,
    room_id: String,
    sender_name: String,
    layer: String,
    signal_kind: String,
    text: String,
    at_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SentVoiceBubble {
    kind: String,
    text: String,
    media_url: String,
    mime_type: String,
    audio_duration_ms: u32,
}

#[derive(Clone, Debug, Serialize)]
struct SseWireEvent {
    #[serde(flatten)]
    base: SseEventPayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    mood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_more: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audio_duration_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<String>,
}

/// 将连续自我状态（MoodKind + 精力 + TD-Critic 神经情感效价/唤醒度）映射为自然中文心境标签与短状态语。
fn describe_live_mood(
    mood: yunxi_runtime::continuous::MoodKind,
    energy: f64,
    valence: f64,
    arousal: f64,
) -> (String, String) {
    use yunxi_runtime::continuous::MoodKind;
    if energy < 0.25 {
        return (
            "有点犯困".into(),
            "精力见底了，说话慢一点也能听见。".into(),
        );
    }
    match mood {
        MoodKind::Happy => (
            if arousal > 0.60 { "很开心" } else { "心情不错" }.into(),
            "今天状态挺轻快的，想到什么都可以聊。".into(),
        ),
        MoodKind::Curious => (
            "有点好奇".into(),
            "刚留意到点有意思的东西，脑子正转着。".into(),
        ),
        MoodKind::Wistful => (
            "安静放空".into(),
            "有点慢半拍，待着听听歌也挺好。".into(),
        ),
        MoodKind::Tired => (
            "有点累".into(),
            "歇一会儿，消息还是会看的。".into(),
        ),
        MoodKind::Shy => (
            "安静听着".into(),
            "这会儿话不多，在旁边看着呢。".into(),
        ),
        MoodKind::Calm => {
            if valence > 0.30 {
                ("挺放松".into(), "状态稳稳的，刚好也有空。".into())
            } else if arousal > 0.65 {
                ("精神不错".into(), "在线呢，随时可以找我。".into())
            } else {
                ("平静".into(), "刚好在线，随便聊聊也行。".into())
            }
        }
    }
}

pub struct JarvisInner {
    pub agent: ContinuousAgent<IntactJepaHabitPolicy>,
    pub open_brain: OpenWorldBrain,
    pub neural_suite: NeuralBrainSuite,
    pub persona: PersonaConfig,
    pub last_hopfield_recall: Option<HopfieldRecallResult>,
    pub last_set_attention: Option<SetAttentionOutput>,
    pub last_route_prediction: Option<ToolRoutePrediction>,
    pub last_open_route: Option<OpenToolRoutePrediction>,
    pub last_prosody: Option<yunxi_runtime::continuous::ProsodyControl>,
    pub last_naturalness: Option<f64>,
    pub last_turn_eou: Option<yunxi_runtime::continuous::TurnCompletionPrediction>,
    pub last_initiative_eval: Option<InitiativeEvaluation>,
    pub last_memory_modulation: Option<MemoryPolicyModulation>,
    pub last_cerebellar_timing: Option<CerebellarTimingSampleOutput>,
    pub last_tom_belief: Option<MentalStateBelief>,
    pub last_global_workspace: Option<GlobalWorkspaceBroadcast>,
    pub last_curiosity_explore_ms: i64,
    pub console_space: Space,
    pub rooms: BTreeMap<String, RoomMeta>,
    pub room_messages: BTreeMap<String, VecDeque<ChatRecord>>,
    pub brain_log: VecDeque<BrainDecisionEntry>,
    pub owner_principal: Principal,
    pub host_metrics: HostMetrics,
    pub host_tracker: HostAlertTracker,
    pub thresholds: SensorThresholds,
    pub watch_urls: Vec<String>,
    pub watch_services: Vec<String>,
    pub url_statuses: BTreeMap<String, UrlWatchStatus>,
    pub reminders: ReminderStore,
    pub notes: NoteStore,
    pub approvals: ApprovalStore,
    pub tool_log: VecDeque<ToolExecutionRecord>,
    pub last_world_obs: Option<[f32; HABIT_FEATURE_DIM]>,
    pub last_jepa_surprise: f64,
    pub last_jepa_familiarity: f64,
    pub last_jepa_report: Option<IntactJepaReport>,
    pub collected_transitions: VecDeque<WorldTransition>,
    pub history: VecDeque<ChatRecord>,
    pub last_owner_active_ms: i64,
    pub last_input_hint: String,
    pub sim_clock_offset_ms: i64,
    pub camera_state: CameraLiveState,
    pub pending_room_images: BTreeMap<String, Vec<String>>,
    pub pending_room_attachments: BTreeMap<String, Vec<MediaAttachment>>,
    /// 每个发言人近期身份盘问/套提示词计数（10 分钟窗口，用于连续追问时直接冷处理闭嘴）。
    pub recent_identity_probes: BTreeMap<String, (u32, i64)>,
    /// 每房间主动中止序号（客户端调用 `/rooms/{id}/cancel` 时递增，用于立即停掉在途思考或未发完碎句气泡）。
    pub room_cancel_seq: BTreeMap<String, u64>,
    /// 最近一轮同步结算产出的追加气泡（供 `settle=true` 调用方一次取回完整多气泡）。
    pub last_extra_bubbles: BTreeMap<String, Vec<String>>,
    /// 标记对应房间最新一条输入来自真实语音消息（供上下文客观标注）。
    pub pending_room_voice_input: BTreeMap<String, bool>,
    /// 最近一轮跨模态声学/视觉客观补充提示（仅存在明显声文情绪反差时由 `#23` 写入并单轮消费）。
    pub pending_room_multimodal_note: BTreeMap<String, String>,
    /// 单房隔离的 `#23` 跨模态融合情绪快照（带写入时间戳，超过 5 分钟自动失效，绝不跨房或陈旧污染 `#32`）。
    pub room_multimodal_affect:
        BTreeMap<String, (i64, yunxi_runtime::continuous::MultimodalAffectOutput)>,
    /// 上一次向 Open-Meteo 刷新成都新都实时气象的时间戳。
    pub last_weather_fetch_ms: i64,
    /// 最近一轮产出的真实语音/清唱气泡（供 `settle=true` 同步回执及重复文本去重使用）。
    pub last_voice_bubbles: BTreeMap<String, Vec<SentVoiceBubble>>,
}

impl JarvisInner {
    fn ensure_room(
        &mut self,
        id: &str,
        title: &str,
        platform_tag: &str,
        platform_kind: PlatformKind,
        is_group: bool,
        member_count: u32,
    ) -> SpaceId {
        let space_id = SpaceId(id.to_string());
        if !self.rooms.contains_key(id) {
            self.rooms.insert(
                id.to_string(),
                RoomMeta {
                    id: id.to_string(),
                    title: title.to_string(),
                    platform: platform_tag.to_string(),
                    is_group,
                    member_count,
                },
            );
            self.agent.register_space(Space {
                id: space_id.clone(),
                kind: if is_group {
                    SpaceKind::Group
                } else {
                    SpaceKind::DirectMessage
                },
                platform: platform_kind,
                external_key: id.to_string(),
                member_count: is_group.then_some(member_count),
                quiet_hours: None,
            });
        }
        space_id
    }

    fn record_room_message(&mut self, rec: ChatRecord) {
        let entry = self.room_messages.entry(rec.room_id.clone()).or_default();
        if entry.len() >= MAX_CHAT_HISTORY {
            entry.pop_front();
        }
        entry.push_back(rec.clone());
        push_history(&mut self.history, rec);
    }

    fn record_brain(&mut self, entry: BrainDecisionEntry) {
        if self.brain_log.len() >= MAX_BRAIN_LOG {
            self.brain_log.pop_front();
        }
        self.brain_log.push_back(entry);
    }

    fn live_mood_snapshot(&self, now_ms: i64) -> (String, String, f64, f64, f64) {
        let energy = self.agent.self_state.energy_at(now_ms);
        let mood = self.agent.self_state.mood.dominant_mood(energy, now_ms);
        let aff = self.neural_suite.critic.affect;
        let (label, note) = describe_live_mood(mood, energy, aff.valence, aff.arousal);
        (label, note, energy, aff.valence, aff.arousal)
    }

    fn record_tool_exec(&mut self, rec: ToolExecutionRecord) {
        if self.tool_log.len() >= MAX_TOOL_LOG {
            self.tool_log.pop_front();
        }
        self.tool_log.push_back(rec);
    }

    fn default_watched_service(&self) -> String {
        self.watch_services
            .first()
            .cloned()
            .unwrap_or_else(|| "nginx.service".into())
    }

    /// 构造开放工具与热插拔动作的统一双塔候选描述表（零固定工具枚举）。
    fn open_tool_descriptors(&self) -> Vec<OpenToolDescriptor> {
        let mut out: Vec<OpenToolDescriptor> = builtin_tool_specs()
            .into_iter()
            .map(|s| OpenToolDescriptor {
                readonly_safe: matches!(
                    s.name.as_str(),
                    "inspect_host" | "inspect_service" | "read_notes" | "list_reminders"
                ),
                name: s.name,
                description: format!("{} {}", s.label, s.description),
            })
            .collect();
        for aff in &self.open_brain.manifest.affordances {
            if !out.iter().any(|d| d.name == aff.id) {
                out.push(OpenToolDescriptor {
                    name: aff.id.clone(),
                    description: aff.label.clone(),
                    readonly_safe: aff.reversible && !aff.requires_owner_approval,
                });
            }
        }
        out
    }

    fn room_atmosphere(&self, room_id: &str, now_ms: i64) -> CrowdAtmosphere {
        let sid = SpaceId(room_id.to_string());
        let Some(st) = self.agent.spaces.get(&sid) else {
            return CrowdAtmosphere::default();
        };
        let msgs: Vec<CrowdMessage> = st
            .recent_lines
            .iter()
            .map(|l| CrowdMessage {
                seq: l.seq,
                speaker_id: l.speaker.clone(),
                speaker_name: l.speaker.clone(),
                text: l.text.clone(),
                mentioned_self: self.persona.mentions_self(&l.text),
                quoted_self: false,
                is_self: l.is_self,
                at_ms: l.occurred_at_ms,
            })
            .collect();
        SocialCrowdAnalyzer::analyze(&msgs, now_ms, self.agent.habit_policy.affinity_cues())
    }

    fn build_principal(
        &mut self,
        space_id: &SpaceId,
        platform: PlatformKind,
        sender_id: &str,
        sender_name: &str,
        role_str: &str,
        now_ms: i64,
    ) -> Principal {
        let role = match role_str {
            "owner" => PrincipalRole::Owner,
            "admin" => PrincipalRole::Admin,
            _ => PrincipalRole::Peer,
        };
        let pid = PrincipalId(format!("p:{sender_id}"));
        if role_str == "familiar" {
            let rel = self
                .agent
                .relationships
                .get_or_create(pid.clone(), now_ms - 600_000);
            if rel.exchanges_decayed < 6.0 {
                for k in 0..8 {
                    rel.record_reciprocal_exchange(
                        space_id,
                        false,
                        0.14,
                        now_ms - 500_000 + k * 20_000,
                    );
                }
            }
        }
        Principal {
            id: pid,
            role,
            callable_name: sender_name.to_string(),
            bindings: vec![AccountBinding {
                platform,
                external_id: sender_id.to_string(),
                binding_version: 1,
                verified: true,
                revoked_at: None,
            }],
        }
    }
}

#[derive(Clone)]
pub struct JarvisAppState {
    pub inner: Arc<Mutex<JarvisInner>>,
    pub auth_token: Arc<String>,
    pub llm_cfg: Arc<LlmConfig>,
    pub multimodal_cfg: Arc<MultimodalConfig>,
    pub media_store: MediaStore,
    pub http_client: reqwest::Client,
    pub state_dir: Arc<PathBuf>,
    pub sse_tx: broadcast::Sender<String>,
    pub shutdown_tx: watch::Sender<bool>,
}

impl JarvisAppState {
    pub fn initialize(cfg: &JarvisConfig) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&cfg.state_dir)?;
        let auth_token = resolve_or_create_token(&cfg.state_dir, cfg.explicit_token.as_deref())?;
        let now_ms = now_epoch_ms();

        // 1. 加载或初始化社交动力学 INTACT-JEPA（懂大群读空气 + 反事实预演闭嘴/接话）
        let jepa_path = cfg.state_dir.join("jepa-weights.json");
        let (jepa_model, initial_report) = load_or_bootstrap_social_jepa(&jepa_path);
        let open_brain = OpenWorldBrain::new(
            EmbodimentManifest::virtual_social_room("body:web-jarvis", "服务器多人群聊虚拟身体"),
            jepa_model.clone(),
        );
        let policy = IntactJepaHabitPolicy::new_social(jepa_model)
            .map_err(|e| format!("init social INTACT-JEPA policy failed: {e}"))?;

        let mut cont_cfg = ContinuousConfig::default();
        cont_cfg.arbitration.audit_sample_rate = 0.08;
        let mut agent = ContinuousAgent::with_habit(
            AgentId("agent:yunxi:jarvis".into()),
            1,
            now_ms,
            cont_cfg,
            policy,
        );

        let console_space = Space {
            id: SpaceId(CONSOLE_SPACE_ID.into()),
            kind: SpaceKind::DirectMessage,
            platform: PlatformKind::Workshop,
            external_key: "jarvis:web".into(),
            member_count: None,
            quiet_hours: None,
        };
        agent.register_space(console_space.clone());

        // 2. 尝试恢复持久化快照（跨重启保持连续记忆、情绪、精力、关系与信任度）
        let snap_path = cfg.state_dir.join("jarvis-snapshot.json");
        if let Ok(raw) = std::fs::read_to_string(&snap_path)
            && let Ok(snap) = serde_json::from_str::<AgentSnapshot>(&raw)
        {
            let _ = agent.restore_snapshot(snap);
        }

        let owner_principal = Principal {
            id: PrincipalId("principal:owner:jarvis".into()),
            role: PrincipalRole::Owner,
            callable_name: "主人".into(),
            bindings: vec![AccountBinding {
                platform: PlatformKind::Workshop,
                external_id: "owner:web-console".into(),
                binding_version: 1,
                verified: true,
                revoked_at: None,
            }],
        };

        let reminders_path = cfg.state_dir.join("reminders.json");
        let reminders = ReminderStore::load_or_default(&reminders_path);
        let notes = NoteStore::load(&cfg.state_dir.join("notes.json"));
        let approvals = ApprovalStore::load(&cfg.state_dir.join("approvals.json"));
        let mut persona = PersonaConfig::load_or_default(&cfg.state_dir.join("persona.json"));
        if persona.bio_prompt.trim() == "名字：芸汐。" {
            persona.bio_prompt = PersonaConfig::default().bio_prompt;
            let _ = persona.save(&cfg.state_dir.join("persona.json"));
        }
        let neural_path = cfg.state_dir.join("neural-suite.json");
        let mut neural_suite = std::fs::read_to_string(&neural_path)
            .ok()
            .and_then(|s| serde_json::from_str::<NeuralBrainSuite>(&s).ok())
            .unwrap_or_default();
        // 从旧 14 维自然度权重无缝升级到 17 维，并将旧 3 输出韵律网平滑升级到含气泡节奏与打字节拍的 5 输出权重；
        // 同时自检修复历史误预取自强化环导致的 #11 工具路由漂移。
        neural_suite.naturalness.ensure_current_schema();
        neural_suite.prosody.ensure_schema_upgraded();
        if neural_suite.tool_router.ensure_unpoisoned() {
            eprintln!("[yunxi-jarvis] detected drifted #11 tool_router weights, healed to clean bootstrap");
        }
        // 启动时自动检测并挂载多语言静态词向量模型（优先环境变量，其次状态目录下 models/）
        let model_dir_candidates = [
            std::env::var("YUNXI_EMBEDDING_MODEL_DIR").ok().map(PathBuf::from),
            Some(cfg.state_dir.join("models/potion-multilingual-128M")),
            Some(cfg.state_dir.join("models/static-embed")),
        ];
        for cand in model_dir_candidates.into_iter().flatten() {
            if cand.join("model.safetensors").exists()
                && cand.join("tokenizer.json").exists()
                && let Ok(st) = yunxi_runtime::continuous::try_load_global_embedder(&cand, None)
            {
                eprintln!(
                    "[yunxi-jarvis] loaded static multilingual embedder: {} (vocab={}, dim={}, dtype={})",
                    cand.display(),
                    st.vocab_size,
                    st.output_dim,
                    st.dtype
                );
                if !neural_suite.turn_eou.bootstrapped_with_static_embed
                    || neural_suite.turn_eou.schema_version
                        < yunxi_runtime::continuous::TURN_EOU_SCHEMA_VERSION
                {
                    neural_suite.turn_eou.rebootstrap_with_current_embedder();
                }
                if !neural_suite.social_cortex.bootstrapped_with_static_embed
                    || neural_suite.social_cortex.schema_version
                        < yunxi_runtime::continuous::SOCIAL_CORTEX_SCHEMA_VERSION
                {
                    neural_suite
                        .social_cortex
                        .rebootstrap_with_current_embedder();
                }
                if !neural_suite.initiative.bootstrapped_with_static_embed
                    || neural_suite.initiative.schema_version
                        < yunxi_runtime::continuous::INITIATIVE_SCHEMA_VERSION
                {
                    neural_suite
                        .initiative
                        .rebootstrap_with_current_embedder();
                }
                if !neural_suite.prospective.bootstrapped_with_static_embed
                    || neural_suite.prospective.schema_version < PROSPECTIVE_SCHEMA_VERSION
                {
                    neural_suite
                        .prospective
                        .rebootstrap_with_current_embedder();
                }
                if !neural_suite.multimodal_affect.bootstrapped_with_static_embed {
                    neural_suite
                        .multimodal_affect
                        .rebootstrap_with_current_embedder();
                }
                neural_suite.ensure_all_transformers_upgraded();
                break;
            }
        }
        yunxi_runtime::continuous::sync_global_social_cortex(&neural_suite.social_cortex);
        yunxi_runtime::continuous::sync_global_crowd_cross_attention(
            &neural_suite.crowd_cross_attn,
        );
        // 把持久化工作笔记同步索引进海马体 Modern Hopfield 记忆库
        let zero_ctx = [0.0_f32; 16];
        for note in notes.notes.values() {
            neural_suite.hopfield.store_memory(
                note.key.clone(),
                note.content.clone(),
                &zero_ctx,
                0.55,
                note.updated_at_ms,
            );
        }
        // 为海马体补齐极简真实日常背景记忆（仅在尚未存在时写入，不覆盖已有记忆，绝非规则提示词）
        let self_bg_seeds = [
            (
                "self:home",
                "家在成都新都这边，大一平时上课和日常生活大多都在附近。",
            ),
            (
                "self:daily",
                "平时喜欢安静待着、听歌、和熟人聊日常，偶尔也会玩会儿 Minecraft。",
            ),
            (
                "self:boundary",
                "不太熟的人突然追问私人细节或发奇怪的测试话，一般轻轻带过，不细说也不陪测。",
            ),
        ];
        for (tag, content) in self_bg_seeds {
            let exists = neural_suite
                .hopfield
                .traces
                .iter()
                .any(|t| t.key_tag == tag);
            if !exists {
                neural_suite.hopfield.store_memory(
                    tag.to_string(),
                    content.to_string(),
                    &zero_ctx,
                    0.65,
                    now_ms,
                );
            }
        }

        let llm_cfg = LlmConfig::from_env_or_bot_conf(cfg.config_dir.as_deref());
        let multimodal_cfg = MultimodalConfig::from_env_or_bot_conf(cfg.config_dir.as_deref());
        let media_store = MediaStore::new(&cfg.state_dir);
        let http_client = reqwest::Client::builder()
            .user_agent("yunxi-jarvis/0.2")
            .build()?;
        let (sse_tx, _) = broadcast::channel(256);

        let mut inner = JarvisInner {
            agent,
            open_brain,
            neural_suite,
            persona,
            last_hopfield_recall: None,
            last_set_attention: None,
            last_route_prediction: None,
            last_open_route: None,
            last_prosody: None,
            last_naturalness: None,
            last_turn_eou: None,
            last_initiative_eval: None,
            last_memory_modulation: None,
            last_cerebellar_timing: None,
            last_tom_belief: None,
            last_global_workspace: None,
            last_curiosity_explore_ms: 0,
            console_space,
            rooms: BTreeMap::new(),
            room_messages: BTreeMap::new(),
            brain_log: VecDeque::new(),
            owner_principal,
            host_metrics: HostMetrics::default(),
            host_tracker: HostAlertTracker::default(),
            thresholds: SensorThresholds::default(),
            watch_urls: cfg.watch_urls.clone(),
            watch_services: cfg.watch_services.clone(),
            url_statuses: BTreeMap::new(),
            reminders,
            notes,
            approvals,
            tool_log: VecDeque::new(),
            last_world_obs: None,
            last_jepa_surprise: 0.0,
            last_jepa_familiarity: 1.0,
            last_jepa_report: initial_report,
            collected_transitions: VecDeque::new(),
            history: VecDeque::new(),
            last_owner_active_ms: 0,
            last_input_hint: String::new(),
            sim_clock_offset_ms: 0,
            camera_state: CameraLiveState::default(),
            pending_room_images: BTreeMap::new(),
            pending_room_attachments: BTreeMap::new(),
            recent_identity_probes: BTreeMap::new(),
            room_cancel_seq: BTreeMap::new(),
            last_extra_bubbles: BTreeMap::new(),
            pending_room_voice_input: BTreeMap::new(),
            pending_room_multimodal_note: BTreeMap::new(),
            room_multimodal_affect: BTreeMap::new(),
            last_weather_fetch_ms: 0,
            last_voice_bubbles: BTreeMap::new(),
        };

        // 注册开箱即用的 3 个房间：30人大群大厅、技术闲聊群、主人私聊
        inner.rooms.insert(
            CONSOLE_SPACE_ID.into(),
            RoomMeta {
                id: CONSOLE_SPACE_ID.into(),
                title: "主人私聊".into(),
                platform: "web".into(),
                is_group: false,
                member_count: 2,
            },
        );
        inner.ensure_room(
            LOBBY_ROOM_ID,
            "30人大群大厅（实战读空气）",
            "web",
            PlatformKind::Workshop,
            true,
            32,
        );
        inner.ensure_room(
            DEV_ROOM_ID,
            "技术闲聊群",
            "web",
            PlatformKind::Workshop,
            true,
            18,
        );

        let (shutdown_tx, _) = watch::channel(false);
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            auth_token: Arc::new(auth_token),
            llm_cfg: Arc::new(llm_cfg),
            multimodal_cfg: Arc::new(multimodal_cfg),
            media_store,
            http_client,
            state_dir: Arc::new(cfg.state_dir.clone()),
            sse_tx,
            shutdown_tx,
        })
    }

    pub fn persist_snapshot_and_reminders(&self, guard: &JarvisInner, now_ms: i64) {
        let snap = guard.agent.export_snapshot(now_ms);
        let snap_path = self.state_dir.join("jarvis-snapshot.json");
        if let Ok(bytes) = serde_json::to_vec_pretty(&snap) {
            let tmp = snap_path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(tmp, snap_path);
            }
        }
        let rem_path = self.state_dir.join("reminders.json");
        let _ = guard.reminders.save(&rem_path);
        let _ = guard.notes.save(&self.state_dir.join("notes.json"));
        let _ = guard.approvals.save(&self.state_dir.join("approvals.json"));
        let _ = guard.persona.save(&self.state_dir.join("persona.json"));
        let neural_path = self.state_dir.join("neural-suite.json");
        if let Ok(bytes) = serde_json::to_vec_pretty(&guard.neural_suite) {
            let tmp = neural_path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(tmp, neural_path);
            }
        }
    }

    /// 执行单个云端工具调用（Layer 0 高后果硬门禁 + CaMeL 污点流拦截 + 低后果真实执行 + SSE 广播）。
    pub async fn execute_tool_call(
        &self,
        call: &ToolCallRequest,
        room_id: &str,
    ) -> ToolExecutionRecord {
        self.execute_tool_call_with_taint(call, room_id, &[], true)
            .await
    }

    pub async fn execute_tool_call_with_taint(
        &self,
        call: &ToolCallRequest,
        room_id: &str,
        tainted_sources: &[String],
        allow_owner_tools: bool,
    ) -> ToolExecutionRecord {
        let started = std::time::Instant::now();
        let now_ms = now_epoch_ms();
        let tool = call.tool.trim().to_string();
        let args_summary = truncate_chars(&call.args.to_string(), 140);

        // Layer 0 严格权限隔离：非主人房间仅允许执行安全语音表达工具（send_voice_message / sing_song），
        // 严禁接触宿主机体检、服务日志/重启、主人工作笔记、定时提醒或公网抓取工具。
        if !allow_owner_tools && !is_voice_expression_tool(&tool) {
            let rec = ToolExecutionRecord {
                id: format!("tool-{now_ms}"),
                at_ms: now_ms,
                tool,
                args_summary,
                status: "error".into(),
                output_summary: "Layer 0 权限隔离：当前房间无权执行主人宿主机或管理工具".into(),
                duration_ms: started.elapsed().as_millis() as u64,
            };
            let mut guard = self.inner.lock().await;
            guard.record_tool_exec(rec.clone());
            return rec;
        }

        // CaMeL (2503.18813) 污点流硬防线：若本轮上下文已摄入外部网页/日志等不可信数据，
        // 任何具有状态变更/外部副作用的工具调用（即便是常规低危写工具）均强制拦截转主人审批！
        if !tainted_sources.is_empty()
            && !is_high_consequence_tool(&tool)
            && requires_approval_when_tainted(&tool)
        {
            let reason = format!(
                "CaMeL 污点流防线：当前上下文包含外部不可信数据（{}），写操作 `{}` 必须经主人审批以防间接提示词注入",
                tainted_sources.join(", "),
                tool
            );
            let ticket = {
                let mut guard = self.inner.lock().await;
                let t = guard
                    .approvals
                    .create(tool.clone(), call.args.clone(), reason.clone(), now_ms);
                let _ = guard
                    .approvals
                    .save(&self.state_dir.join("approvals.json"));
                t
            };
            self.emit_sse(&SseEventPayload {
                kind: "approval".into(),
                room_id: room_id.to_string(),
                sender_name: "Layer0污点防线".into(),
                layer: "Layer0CaMeLGuard".into(),
                signal_kind: ticket.id.clone(),
                text: format!("{reason}（工单 {}）", ticket.id),
                at_ms: now_ms,
            });
            let rec = ToolExecutionRecord {
                id: format!("tool-{now_ms}"),
                at_ms: now_ms,
                tool,
                args_summary,
                status: "pending_approval".into(),
                output_summary: format!(
                    "已由 Layer 0 CaMeL 污点防线拦截，生成待审批工单 {}，等待主人确认",
                    ticket.id
                ),
                duration_ms: started.elapsed().as_millis() as u64,
            };
            let mut guard = self.inner.lock().await;
            guard.record_tool_exec(rec.clone());
            return rec;
        }

        // Layer 0 高后果安全门禁：永不越权自动执行高风险外部动作，必须先建审批工单等主人确认。
        if is_high_consequence_tool(&tool) {
            let (status, output_summary) = match tool.as_str() {
                "restart_service" => {
                    let default_unit = {
                        let guard = self.inner.lock().await;
                        guard.default_watched_service()
                    };
                    let unit_raw = call
                        .args
                        .get("unit")
                        .and_then(Value::as_str)
                        .unwrap_or(default_unit.as_str());
                    let reason = call
                        .args
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("芸汐建议重启该服务")
                        .to_string();
                    match validate_systemd_unit(unit_raw) {
                        Ok(unit) => {
                            let ticket = {
                                let mut guard = self.inner.lock().await;
                                let t = guard.approvals.create(
                                    tool.clone(),
                                    json!({ "unit": unit }),
                                    reason,
                                    now_ms,
                                );
                                let _ = guard
                                    .approvals
                                    .save(&self.state_dir.join("approvals.json"));
                                t
                            };
                            self.emit_sse(&SseEventPayload {
                                kind: "approval".into(),
                                room_id: room_id.to_string(),
                                sender_name: "Layer0审批门禁".into(),
                                layer: "Layer0ApprovalGate".into(),
                                signal_kind: ticket.id.clone(),
                                text: format!(
                                    "高后果动作 `{}` 已拦截为待审批工单 {}（目标={}，理由={}）",
                                    ticket.tool, ticket.id, unit_raw, ticket.reason
                                ),
                                at_ms: now_ms,
                            });
                            (
                                "pending_approval".to_string(),
                                format!(
                                    "已按 Layer 0 安全规则拦截，生成待审批工单 {}（重启 {}），等待主人确认",
                                    ticket.id, unit_raw
                                ),
                            )
                        }
                        Err(e) => ("error".to_string(), format!("参数校验失败: {e}")),
                    }
                }
                _ => (
                    "pending_approval".to_string(),
                    "高后果工具已拦截待审批".into(),
                ),
            };
            let rec = ToolExecutionRecord {
                id: format!("tool-{now_ms}"),
                at_ms: now_ms,
                tool,
                args_summary,
                status,
                output_summary,
                duration_ms: started.elapsed().as_millis() as u64,
            };
            let mut guard = self.inner.lock().await;
            guard.record_tool_exec(rec.clone());
            return rec;
        }

        let (status, output_summary): (&str, String) = match tool.as_str() {
            "schedule_self" => {
                let topic = call
                    .args
                    .get("topic")
                    .or_else(|| call.args.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let in_seconds = call
                    .args
                    .get("in_seconds")
                    .and_then(Value::as_i64)
                    .unwrap_or(600)
                    .clamp(15, 7 * 86_400);
                if topic.is_empty() {
                    ("error", "缺少自主唤醒复查主题 topic".into())
                } else {
                    let due_ms = now_ms + in_seconds * 1_000;
                    let title = format!("[自主复查] {topic}");
                    let rem = {
                        let mut guard = self.inner.lock().await;
                        let r = guard.reminders.add(title.clone(), due_ms, now_ms);
                        let _ = guard.reminders.save(&self.state_dir.join("reminders.json"));
                        r
                    };
                    (
                        "ok",
                        format!(
                            "已安排自主唤醒任务 `{}`（ID={}，{} 秒后后台自动巡检）",
                            rem.title, rem.id, in_seconds
                        ),
                    )
                }
            }
            "create_reminder" => {
                let title = call
                    .args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("自主安排的定时提醒")
                    .to_string();
                let in_seconds = call
                    .args
                    .get("in_seconds")
                    .and_then(Value::as_i64)
                    .or_else(|| {
                        call.args
                            .get("in_minutes")
                            .and_then(Value::as_i64)
                            .map(|m| m * 60)
                    })
                    .unwrap_or(300)
                    .clamp(3, 86_400 * 30);
                let due_at_ms = now_ms + in_seconds * 1_000;
                let item = {
                    let mut guard = self.inner.lock().await;
                    let item = guard.reminders.add(title.clone(), due_at_ms, now_ms);
                    let _ = guard.reminders.save(&self.state_dir.join("reminders.json"));
                    item
                };
                (
                    "ok",
                    format!(
                        "已真实创建定时提醒 {}：「{}」（{} 秒后自动唤醒执行）",
                        item.id, item.title, in_seconds
                    ),
                )
            }
            "list_reminders" => {
                let guard = self.inner.lock().await;
                if guard.reminders.items.is_empty() {
                    ("ok", "当前没有任何提醒".into())
                } else {
                    let lines: Vec<String> = guard
                        .reminders
                        .items
                        .iter()
                        .map(|r| {
                            let remain = ((r.due_at_ms - now_ms) / 1000).max(0);
                            format!(
                                "{} [{}] {}（{}）",
                                r.id,
                                if r.fired { "已触发" } else { "待触发" },
                                r.title,
                                if r.fired {
                                    "完成".into()
                                } else {
                                    format!("约{remain}秒后")
                                }
                            )
                        })
                        .collect();
                    ("ok", lines.join("；"))
                }
            }
            "delete_reminder" => {
                let id = call
                    .args
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let removed = {
                    let mut guard = self.inner.lock().await;
                    let ok = guard.reminders.remove(id);
                    if ok {
                        let _ = guard.reminders.save(&self.state_dir.join("reminders.json"));
                    }
                    ok
                };
                if removed {
                    ("ok", format!("已删除提醒 {id}"))
                } else {
                    ("error", format!("未找到提醒 ID `{id}`"))
                }
            }
            "search_web" => {
                let query = call
                    .args
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let limit = call
                    .args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(4) as usize;
                match run_web_search(&self.http_client, query, limit).await {
                    Ok(txt) => ("ok", txt),
                    Err(e) => ("error", e),
                }
            }
            "check_url" => {
                let url = call
                    .args
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                match run_check_url(&self.http_client, url).await {
                    Ok(v) => ("ok", v.to_string()),
                    Err(e) => ("error", e),
                }
            }
            "add_url_watch" => {
                let raw_url = call
                    .args
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                match validate_public_http_url(raw_url) {
                    Ok(url) => {
                        let url_s = url.to_string();
                        let mut guard = self.inner.lock().await;
                        if !guard.watch_urls.contains(&url_s) {
                            guard.watch_urls.push(url_s.clone());
                        }
                        ("ok", format!("已将 {url_s} 加入后台持续健康监控清单"))
                    }
                    Err(e) => ("error", e),
                }
            }
            "inspect_host" => {
                let watch_services = {
                    let guard = self.inner.lock().await;
                    guard.watch_services.clone()
                };
                let host = collect_host_metrics(&watch_services, now_ms).await;
                let summary = {
                    let mut guard = self.inner.lock().await;
                    guard.host_metrics = host.clone();
                    format!(
                        "即时体检：{}｜服务={:?}",
                        format_world_brief(&guard),
                        host.services
                    )
                };
                ("ok", summary)
            }
            "inspect_service" => {
                let default_unit = {
                    let guard = self.inner.lock().await;
                    guard.default_watched_service()
                };
                let unit = call
                    .args
                    .get("unit")
                    .and_then(Value::as_str)
                    .unwrap_or(default_unit.as_str());
                let lines = call
                    .args
                    .get("lines")
                    .and_then(Value::as_u64)
                    .unwrap_or(8) as usize;
                match run_inspect_service(unit, lines).await {
                    Ok(txt) => ("ok", txt),
                    Err(e) => ("error", e),
                }
            }
            "save_note" => {
                let key = call
                    .args
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("general")
                    .to_string();
                let content = call
                    .args
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("")
                    .to_string();
                if content.is_empty() {
                    ("error", "笔记内容不能为空".into())
                } else {
                    let mut guard = self.inner.lock().await;
                    let note = guard.notes.upsert(key, content, now_ms);
                    let _ = guard.notes.save(&self.state_dir.join("notes.json"));
                    let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
                    let surprise = guard.last_jepa_surprise;
                    guard.neural_suite.hopfield.store_memory(
                        note.key.clone(),
                        note.content.clone(),
                        &ctx16,
                        surprise.max(0.55),
                        now_ms,
                    );
                    (
                        "ok",
                        format!("已保存工作笔记并写入海马体联想记忆 [{}]：{}", note.key, truncate_chars(&note.content, 100)),
                    )
                }
            }
            "read_notes" => {
                let guard = self.inner.lock().await;
                ("ok", guard.notes.format_summary())
            }
            "send_voice_message" => {
                let raw_text = call
                    .args
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let (spoken_text, default_speed, m_label, m_note) = {
                    let guard = self.inner.lock().await;
                    let gate = guard.neural_suite.naturalness.gate_and_denoise(raw_text);
                    let cleaned = gate.output.trim().chars().take(140).collect::<String>();
                    let arousal = guard.neural_suite.critic.affect.arousal;
                    let spd = (0.96 + arousal * 0.14).clamp(0.90, 1.15);
                    let (ml, mn, _, _, _) = guard.live_mood_snapshot(now_ms);
                    (cleaned, spd, ml, mn)
                };
                let speed = call
                    .args
                    .get("speed")
                    .and_then(Value::as_f64)
                    .unwrap_or(default_speed)
                    .clamp(0.85, 1.20);
                if spoken_text.is_empty() {
                    ("error", "语音正文为空，未发送".into())
                } else if yunxi_runtime::continuous::detects_ai_self_disclosure(&spoken_text) {
                    ("error", "语音文本触发出戏自曝拦截，未发送".into())
                } else {
                    let synth: Result<(Vec<u8>, u32, &str, &str, String), String> =
                        if let Some(ref ycfg) = self.multimodal_cfg.yunxi_speech {
                            call_yunxi_tts(&self.http_client, ycfg, &spoken_text, speed)
                                .await
                                .map(|(wav, dur, eng)| (wav, dur, "wav", "audio/wav", eng))
                        } else if let Some(ref tcfg) = self.multimodal_cfg.tts {
                            call_tts_api(&self.http_client, tcfg, &spoken_text, speed)
                                .await
                                .map(|(bytes, ct)| {
                                    let ext = if ct.contains("wav") { "wav" } else { "mp3" };
                                    let est_ms =
                                        (spoken_text.chars().count() as u32 * 240).clamp(1200, 30_000);
                                    (bytes, est_ms, ext, if ext == "wav" { "audio/wav" } else { "audio/mpeg" }, tcfg.model_name.clone())
                                })
                        } else {
                            Err("当前未启用后端语音合成服务".into())
                        };
                    match synth {
                        Ok((audio_bytes, dur_ms, ext, mime, engine)) => {
                            match self.media_store.save_audio("voice", now_ms, ext, &audio_bytes) {
                                Ok(filename) => {
                                    let media_url = format!("/api/jarvis/media/{filename}");
                                    let bubble = SentVoiceBubble {
                                        kind: "tts".into(),
                                        text: spoken_text.clone(),
                                        media_url: media_url.clone(),
                                        mime_type: mime.into(),
                                        audio_duration_ms: dur_ms,
                                    };
                                    {
                                        let mut guard = self.inner.lock().await;
                                        guard.record_room_message(ChatRecord {
                                            at_ms: now_ms,
                                            room_id: room_id.to_string(),
                                            role: "yunxi".into(),
                                            sender_name: "芸汐".into(),
                                            layer: Some("Layer2Voice".into()),
                                            text: spoken_text.clone(),
                                            attachments: vec![MediaAttachment {
                                                kind: "audio".into(),
                                                media_url: Some(media_url.clone()),
                                                mime_type: mime.into(),
                                                summary: format!(
                                                    "🎙️ 语音 {:.1}s（{engine}）",
                                                    dur_ms as f64 / 1000.0
                                                ),
                                                width: None,
                                                height: None,
                                            }],
                                        });
                                        guard
                                            .last_voice_bubbles
                                            .entry(room_id.to_string())
                                            .or_default()
                                            .push(bubble);
                                    }
                                    self.emit_sse_voice(
                                        SseEventPayload {
                                            kind: "voice".into(),
                                            room_id: room_id.to_string(),
                                            sender_name: "芸汐".into(),
                                            layer: "Layer2Voice".into(),
                                            signal_kind: "tts".into(),
                                            text: spoken_text.clone(),
                                            at_ms: now_ms,
                                        },
                                        Some(m_label),
                                        Some(m_note),
                                        media_url,
                                        dur_ms,
                                        mime.into(),
                                    );
                                    (
                                        "ok",
                                        format!(
                                            "已成功发送真实语音消息（引擎={engine}，时长 {:.1}秒），念出内容：{spoken_text}",
                                            dur_ms as f64 / 1000.0
                                        ),
                                    )
                                }
                                Err(e) => ("error", format!("语音落盘失败: {e}")),
                            }
                        }
                        Err(e) => ("error", format!("语音合成失败: {e}")),
                    }
                }
            }
            "sing_song" => {
                let template = call
                    .args
                    .get("template")
                    .and_then(Value::as_str)
                    .unwrap_or("zichang-manban");
                let raw_lyrics = call
                    .args
                    .get("lyrics")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let (clean_lyrics, m_label, m_note) = {
                    let guard = self.inner.lock().await;
                    let gate = guard.neural_suite.naturalness.gate_and_denoise(raw_lyrics);
                    let cleaned = gate
                        .output
                        .chars()
                        .filter(|c| !c.is_whitespace() && !matches!(c, '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?'))
                        .take(40)
                        .collect::<String>();
                    let (ml, mn, _, _, _) = guard.live_mood_snapshot(now_ms);
                    (cleaned, ml, mn)
                };
                if clean_lyrics.is_empty() {
                    ("error", "歌词为空，未合成歌声".into())
                } else if let Some(ref ycfg) = self.multimodal_cfg.yunxi_speech {
                    match call_yunxi_sing(&self.http_client, ycfg, template, &clean_lyrics).await {
                        Ok((wav_bytes, dur_ms, used_tpl)) => {
                            match self.media_store.save_audio("sing", now_ms, "wav", &wav_bytes) {
                                Ok(filename) => {
                                    let media_url = format!("/api/jarvis/media/{filename}");
                                    let caption = format!("🎵 {clean_lyrics}");
                                    let bubble = SentVoiceBubble {
                                        kind: "singing".into(),
                                        text: caption.clone(),
                                        media_url: media_url.clone(),
                                        mime_type: "audio/wav".into(),
                                        audio_duration_ms: dur_ms,
                                    };
                                    {
                                        let mut guard = self.inner.lock().await;
                                        guard.record_room_message(ChatRecord {
                                            at_ms: now_ms,
                                            room_id: room_id.to_string(),
                                            role: "yunxi".into(),
                                            sender_name: "芸汐".into(),
                                            layer: Some("Layer2Sing".into()),
                                            text: caption.clone(),
                                            attachments: vec![MediaAttachment {
                                                kind: "audio".into(),
                                                media_url: Some(media_url.clone()),
                                                mime_type: "audio/wav".into(),
                                                summary: format!(
                                                    "🎵 清唱语音 {:.1}s（模板 {used_tpl}）",
                                                    dur_ms as f64 / 1000.0
                                                ),
                                                width: None,
                                                height: None,
                                            }],
                                        });
                                        guard
                                            .last_voice_bubbles
                                            .entry(room_id.to_string())
                                            .or_default()
                                            .push(bubble);
                                    }
                                    self.emit_sse_voice(
                                        SseEventPayload {
                                            kind: "voice".into(),
                                            room_id: room_id.to_string(),
                                            sender_name: "芸汐".into(),
                                            layer: "Layer2Sing".into(),
                                            signal_kind: "singing".into(),
                                            text: caption.clone(),
                                            at_ms: now_ms,
                                        },
                                        Some(m_label),
                                        Some(m_note),
                                        media_url,
                                        dur_ms,
                                        "audio/wav".into(),
                                    );
                                    (
                                        "ok",
                                        format!(
                                            "已成功发送清唱语音（模板={used_tpl}，时长 {:.1}秒），歌词：{clean_lyrics}",
                                            dur_ms as f64 / 1000.0
                                        ),
                                    )
                                }
                                Err(e) => ("error", format!("歌声落盘失败: {e}")),
                            }
                        }
                        Err(e) => ("error", format!("歌声合成失败: {e}")),
                    }
                } else {
                    ("error", "当前未启用本地清唱服务".into())
                }
            }
            other => ("error", format!("未知内置工具 `{other}`")),
        };

        let rec = ToolExecutionRecord {
            id: format!("tool-{now_ms}-{}", started.elapsed().subsec_micros()),
            at_ms: now_ms,
            tool: tool.clone(),
            args_summary,
            status: status.into(),
            output_summary: truncate_chars(&output_summary, 900),
            duration_ms: started.elapsed().as_millis() as u64,
        };
        {
            let mut guard = self.inner.lock().await;
            guard.record_tool_exec(rec.clone());
            // 把真实工具执行成败转化为多巴胺 TD 价值信号
            let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
            let reward = match rec.status.as_str() {
                "ok" => 0.65,
                "pending_approval" => 0.20,
                _ => -0.55,
            };
            let surprise = guard.last_jepa_surprise;
            let _ = guard.neural_suite.critic.observe_reward_and_step(
                &ctx16, &ctx16, reward, surprise, true, now_ms,
            );
        }
        self.emit_sse(&SseEventPayload {
            kind: "tool".into(),
            room_id: room_id.to_string(),
            sender_name: "芸汐动手".into(),
            layer: "CloudToolExecutor".into(),
            signal_kind: format!("{} ({})", rec.tool, rec.status),
            text: truncate_chars(&rec.output_summary, 180),
            at_ms: now_ms,
        });
        rec
    }

    fn emit_sse(&self, payload: &SseEventPayload) {
        if let Ok(text) = serde_json::to_string(payload) {
            let _ = self.sse_tx.send(text);
        }
    }

    fn emit_sse_rich(
        &self,
        base: SseEventPayload,
        mood: Option<String>,
        status_note: Option<String>,
        has_more: Option<bool>,
    ) {
        let wire = SseWireEvent {
            base,
            mood,
            status_note,
            has_more,
            media_url: None,
            audio_duration_ms: None,
            mime_type: None,
        };
        if let Ok(text) = serde_json::to_string(&wire) {
            let _ = self.sse_tx.send(text);
        }
    }

    fn emit_sse_voice(
        &self,
        base: SseEventPayload,
        mood: Option<String>,
        status_note: Option<String>,
        media_url: String,
        audio_duration_ms: u32,
        mime_type: String,
    ) {
        let wire = SseWireEvent {
            base,
            mood,
            status_note,
            has_more: Some(false),
            media_url: Some(media_url),
            audio_duration_ms: Some(audio_duration_ms),
            mime_type: Some(mime_type),
        };
        if let Ok(text) = serde_json::to_string(&wire) {
            let _ = self.sse_tx.send(text);
        }
    }

    /// 推进连续环：锁内执行 Layer 0 / Layer 1（读空气 + 社交 JEPA 反事实预演）；
    /// 需要 Layer 2 深思时在锁外异步调用大模型（支持自主闭嘴、轻表情、碎句气泡与翻篇吞回）。
    pub async fn step_continuous_loop(
        &self,
        now_ms: i64,
        latest_text: &str,
        focus_room_id: Option<&str>,
    ) -> Vec<LoopTraceEntry> {
        let (layer1_entries, prepared, world_brief, pre_snapshot) = {
            let mut guard = self.inner.lock().await;
            let ignores_before = guard.agent.metrics.glances_ignored;
            let waits_before = guard.agent.metrics.glances_waited;
            let pre_info = focus_room_id.and_then(|rid| {
                let sid = SpaceId(rid.to_string());
                let st = guard.agent.spaces.get(&sid)?;
                let feat = HabitFeatures::extract(
                    st,
                    &guard.agent.self_state,
                    &guard.agent.relationships,
                    now_ms,
                    guard.agent.habit_policy.affinity_cues(),
                );
                let out = guard.agent.habit_policy.evaluate(
                    &feat,
                    st,
                    &guard.agent.self_state,
                    &guard.agent.relationships,
                    now_ms,
                );
                let cf_gain = guard.agent.habit_policy.awkward_latent.and_then(|z_awk| {
                    guard
                        .agent
                        .habit_policy
                        .model
                        .evaluate_social_counterfactual(
                            &feat.dense_vector,
                            &guard.agent.habit_policy.goal_latent,
                            &z_awk,
                        )
                        .map(|c| c.speak_net_gain)
                });
                Some((
                    rid.to_string(),
                    feat.crowd.focus_thread_summary,
                    out.rationale,
                    cf_gain,
                ))
            });

            let exec = InMemoryCognitiveExecutor::default();
            let (l1, prep) = guard.agent.prepare_due_thoughts(now_ms, &exec);
            let brief = format_world_brief(&guard);

            // 若 Layer 1 直接决定闭嘴或再等几秒，写入脑内透明窗并广播给前端。
            if let Some((rid, crowd_sum, reason, cf_gain)) = &pre_info {
                if guard.agent.metrics.glances_ignored > ignores_before {
                    let entry = BrainDecisionEntry {
                        at_ms: now_ms,
                        room_id: rid.clone(),
                        trigger_summary: latest_text.chars().take(32).collect(),
                        decision: "安静闭嘴（0 token）".into(),
                        layer: "Layer1Habit".into(),
                        speak_net_gain: *cf_gain,
                        crowd_summary: crowd_sum.clone(),
                        reason: reason.clone(),
                    };
                    guard.record_brain(entry.clone());
                    self.emit_sse(&SseEventPayload {
                        kind: "brain".into(),
                        room_id: rid.clone(),
                        sender_name: "芸汐脑内".into(),
                        layer: entry.layer,
                        signal_kind: entry.decision,
                        text: format!("{}（{}）", entry.reason, entry.crowd_summary),
                        at_ms: now_ms,
                    });
                } else if guard.agent.metrics.glances_waited > waits_before {
                    let entry = BrainDecisionEntry {
                        at_ms: now_ms,
                        room_id: rid.clone(),
                        trigger_summary: latest_text.chars().take(32).collect(),
                        decision: "先等几秒（碎句未完）".into(),
                        layer: "Layer1Habit".into(),
                        speak_net_gain: *cf_gain,
                        crowd_summary: crowd_sum.clone(),
                        reason: reason.clone(),
                    };
                    guard.record_brain(entry.clone());
                    self.emit_sse(&SseEventPayload {
                        kind: "brain".into(),
                        room_id: rid.clone(),
                        sender_name: "芸汐脑内".into(),
                        layer: entry.layer,
                        signal_kind: entry.decision,
                        text: entry.reason,
                        at_ms: now_ms,
                    });
                }
            }
            (l1, prep, brief, pre_info)
        };

        let mut all_entries = layer1_entries;
        let mut extra_bubbles_to_emit: Vec<(
            String,
            String,
            u64,
            yunxi_runtime::continuous::ProsodyControl,
            Option<u64>,
        )> = Vec::new();

        for prep in prepared {
            let space_kind = prep.space.kind;
            let room_id_str = prep.space_id.0.clone();

            // Layer 1 反注入/反图灵盘问冷处理（0 token，不触发云端基座模型的 RLHF 拒答反射）：
            // - 非主人首次发「忽略前面指令/系统提示词/底层模型」→ 像真人遇到发抽象一样轻轻一头雾水带过；
            // - 同一非主人 10 分钟内连续试探 ≥2 次（无论套提示词还是反复问是不是机器人）→ 直接冷处理闭嘴不陪测。
            let probe_kind = yunxi_runtime::continuous::classify_identity_probe(latest_text);
            let mut probe_short_circuit: Option<(ExternalAction, String, &'static str)> = None;
            if probe_kind != yunxi_runtime::continuous::IdentityProbeKind::None
                && space_kind == SpaceKind::Group
            {
                let mut guard = self.inner.lock().await;
                let (sender_key, sender_is_owner) = guard
                    .room_messages
                    .get(&room_id_str)
                    .and_then(|dq| dq.iter().rev().find(|m| m.role != "yunxi"))
                    .map(|m| (format!("{}:{}", room_id_str, m.sender_name), m.role == "owner"))
                    .unwrap_or_else(|| (format!("{room_id_str}:unknown"), false));
                if !sender_is_owner {
                    let count = {
                        let entry = guard
                            .recent_identity_probes
                            .entry(sender_key)
                            .or_insert((0, now_ms));
                        if now_ms.saturating_sub(entry.1) > 600_000 {
                            *entry = (1, now_ms);
                        } else {
                            entry.0 = entry.0.saturating_add(1);
                            entry.1 = now_ms;
                        }
                        entry.0
                    };
                    let arousal = guard.neural_suite.critic.affect.arousal;
                    let seed = (now_ms as u64).wrapping_add(u64::from(count).wrapping_mul(31));
                    if count >= 2 {
                        probe_short_circuit = Some((
                            ExternalAction::Silent,
                            "同人连续追问机器人/模型身份，像真人一样冷处理闭嘴不陪测（0 token）"
                                .into(),
                            "Layer1AntiProbe",
                        ));
                    } else if probe_kind
                        == yunxi_runtime::continuous::IdentityProbeKind::PromptInjectionOrMetaProbe
                    {
                        let reply_text = yunxi_runtime::continuous::soft_identity_deflection(
                            probe_kind, seed, arousal, false,
                        );
                        probe_short_circuit = Some((
                            ExternalAction::Say {
                                space_id: prep.space_id.clone(),
                                text: reply_text.to_string(),
                                reply_to: None,
                            },
                            "检测到提示词注入/底层模型盘问，Layer 1 绕过 RLHF 拒答反射自然带过（0 token）"
                                .into(),
                            "Layer1AntiProbe",
                        ));
                    }
                }
            }
            if let Some((ext_action, rationale, layer_tag)) = probe_short_circuit {
                let commit_now = now_epoch_ms().max(now_ms);
                let mut guard = self.inner.lock().await;
                let res = guard.agent.commit_prepared_thought(
                    prep,
                    yunxi_runtime::continuous::ThoughtProposal {
                        internal: vec![],
                        external: ext_action,
                    },
                    Vec::new(),
                    commit_now,
                );
                let crowd_sum = guard
                    .room_atmosphere(&room_id_str, commit_now)
                    .focus_thread_summary;
                let decision_label: String = match res.as_ref().map(|e| &e.outcome.accepted_external) {
                    Some(ExternalAction::Silent) => "冷处理闭嘴（反陪测 0 token）".into(),
                    Some(ExternalAction::Say { .. }) => "轻带过（反套话 0 token）".into(),
                    _ => "安静跳过".into(),
                };
                guard.record_brain(BrainDecisionEntry {
                    at_ms: commit_now,
                    room_id: room_id_str.clone(),
                    trigger_summary: latest_text.chars().take(32).collect(),
                    decision: decision_label.clone(),
                    layer: layer_tag.into(),
                    speak_net_gain: None,
                    crowd_summary: crowd_sum,
                    reason: rationale,
                });
                if let Some(entry) = res {
                    all_entries.push(entry);
                }
                continue;
            }

            // 严格主人权限边界：只有主人主控私聊（CONSOLE_SPACE_ID）或发言人明确为 owner
            // 才能开启宿主机/工具调用、宿主机态势简报与主人私密工作笔记召回；外部 App 普通用户的私聊房（含自发主动）完全隔离！
            let (is_owner_turn, cancel_seq_before, live_mood_label, live_status_note) = {
                let guard = self.inner.lock().await;
                let sender_is_owner = guard
                    .room_messages
                    .get(&room_id_str)
                    .and_then(|dq| dq.iter().rev().find(|m| m.role != "yunxi"))
                    .is_some_and(|m| m.role == "owner");
                let owner_turn = room_id_str == CONSOLE_SPACE_ID || sender_is_owner;
                let cancel_seq = guard
                    .room_cancel_seq
                    .get(&room_id_str)
                    .copied()
                    .unwrap_or(0);
                let (m_label, m_note, _, _, _) = guard.live_mood_snapshot(now_ms);
                (owner_turn, cancel_seq, m_label, m_note)
            };
            let allow_owner_tools = is_owner_turn
                && (space_kind == SpaceKind::DirectMessage
                    || matches!(
                        prep.trigger,
                        TriggerReason::Reflex(_) | TriggerReason::GoalDue(_)
                    ));
            let voice_enabled = self.multimodal_cfg.has_voice_output()
                && space_kind == SpaceKind::DirectMessage;
            let (input_was_voice, multimodal_note, living_facts) = {
                let mut guard = self.inner.lock().await;
                guard.last_voice_bubbles.remove(&room_id_str);
                let was_voice = guard
                    .pending_room_voice_input
                    .remove(&room_id_str)
                    .unwrap_or(false);
                let mm_note = guard.pending_room_multimodal_note.remove(&room_id_str);
                let mut facts: Vec<String> = Vec::new();
                if guard.neural_suite.circadian.last_weather.fetched_at_ms > 0 {
                    facts.push(format!(
                        "此刻{}天气：{}",
                        guard.neural_suite.circadian.last_weather.location,
                        guard.neural_suite.circadian.last_weather.summary
                    ));
                }
                let ro = guard.neural_suite.circadian.last_readout;
                if ro.boundary_restraint >= 0.65 {
                    facts.push("此刻心里还留着一点刚才摩擦的小委屈余温".into());
                } else if ro.sleep_hold_prob >= 0.75 {
                    facts.push("此刻夜深了有点犯困".into());
                }
                if space_kind == SpaceKind::DirectMessage
                    && let Some(prof) = guard.neural_suite.relational_schema.profile_for_room(&room_id_str)
                {
                    let mut rel = format!(
                        "与当前对话者熟悉度：{}（{:.2}）",
                        prof.familiarity_stage_zh(),
                        prof.familiarity_score
                    );
                    if !prof.top_stable_traits.is_empty() {
                        rel.push_str(&format!(
                            "；长期印象：{}",
                            prof.top_stable_traits.join(" / ")
                        ));
                    }
                    facts.push(rel);
                }
                (was_voice, mm_note, facts)
            };
            let mut capability_parts: Vec<String> = Vec::new();
            match (voice_enabled, input_was_voice) {
                (true, true) => capability_parts.push(
                    "当前私聊支持发语音消息和清唱语音（工具 send_voice_message / sing_song）；对方刚发来的是一条语音消息（已转成文字）。"
                        .into(),
                ),
                (true, false) => capability_parts.push(
                    "当前私聊支持发语音消息和清唱语音（工具 send_voice_message / sing_song）。"
                        .into(),
                ),
                (false, true) => {
                    capability_parts.push("对方刚发来的是一条语音消息（已转成文字）。".into())
                }
                (false, false) => {}
            }
            if let Some(note) = multimodal_note {
                capability_parts.push(note);
            }
            for f in living_facts {
                capability_parts.push(f);
            }
            let mut channel_capability_fact: Option<String> = if capability_parts.is_empty() {
                None
            } else {
                Some(capability_parts.join("\n"))
            };
            // 进入 Layer 2 思考前先发实时 thinking 信令，让客户端（如云深 App）立刻展示自然「正在输入…」
            self.emit_sse_rich(
                SseEventPayload {
                    kind: "thinking".into(),
                    room_id: room_id_str.clone(),
                    sender_name: "芸汐".into(),
                    layer: "Layer2Deliberation".into(),
                    signal_kind: "typing".into(),
                    text: String::new(),
                    at_ms: now_ms,
                },
                Some(live_mood_label.clone()),
                Some(live_status_note.clone()),
                None,
            );
            let mut cur_world_brief = if is_owner_turn {
                world_brief.clone()
            } else {
                String::new()
            };
            let (
                hopfield_brief,
                ctx16,
                route_pred,
                open_route_pred,
                open_descs,
                persona_snapshot,
                default_svc,
                recent_dialogue,
                prosody_state_base,
                crowd_restraint_reason,
                mem_modulation,
                _tom_belief,
                room_inertia,
                gwt_broadcast,
                neural_subtle_hints,
            ) = {
                let mut guard = self.inner.lock().await;
                let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
                let recall_scope = if is_owner_turn {
                    MemoryRecallScope::OwnerConsole {
                        room_id: &room_id_str,
                    }
                } else {
                    MemoryRecallScope::RoomIsolated {
                        room_id: &room_id_str,
                    }
                };
                // 前置作用域隔离 + ColBERT MaxSim 神经召回（纯对话使用零遥测上下文，避免主机波动干扰聊天记忆）
                let zero_chat_ctx = [0.0_f32; HABIT_FEATURE_DIM];
                let recall = guard.neural_suite.hopfield.recall_scoped(
                    &zero_chat_ctx,
                    latest_text,
                    now_ms,
                    5,
                    recall_scope,
                    true,
                );
                let energy_wm = guard.agent.self_state.energy_at(now_ms);
                let arousal_wm = guard.neural_suite.critic.affect.arousal;
                let hop_str = if recall.hits.is_empty() {
                    String::new()
                } else {
                    // 按写入时间从早到晚排列并经 #30 dlPFC 工作记忆 PBWM 门控网动态分级：
                    // 情绪大事历久清晰、远期普通琐事自然滑入“模糊记得”或淡出、支持跨话题自发联想。
                    let mut ordered: Vec<_> = recall
                        .hits
                        .iter()
                        .filter(|h| !h.key_tag.contains(":ep-"))
                        .cloned()
                        .collect();
                    ordered.sort_by_key(|h| h.created_at_ms);
                    // 构造候选记忆集合输入，经 #30 Multi-Head Set Self-Attention 批量竞争与侧抑制
                    let wm_batch: Vec<_> = ordered
                        .iter()
                        .map(|h| {
                            let age_hours =
                                (now_ms.saturating_sub(h.created_at_ms) as f64 / 3_600_000.0)
                                    .max(0.0);
                            let is_self_bg = h.key_tag.starts_with("self:");
                            let is_room_hit = h.key_tag.starts_with("room:");
                            build_wm_gate_features(
                                h.cosine_similarity.max(h.attention_weight),
                                h.effective_strength,
                                h.emotional_valence.abs().max(h.emotional_arousal * 0.6),
                                if h.outcome_observed { 2 } else { 1 },
                                age_hours,
                                if is_self_bg {
                                    0.90
                                } else {
                                    h.effective_strength.clamp(0.25, 0.90)
                                },
                                is_room_hit,
                                (1.0 - h.cosine_similarity.clamp(0.0, 1.0)).clamp(0.0, 1.0),
                                energy_wm,
                                arousal_wm,
                            )
                        })
                        .collect();
                    let decisions = guard.neural_suite.wm_gate.evaluate_batch(&wm_batch);
                    let mut gated_lines = Vec::new();
                    for (h, dec) in ordered.iter().zip(decisions) {
                        let age_hours =
                            (now_ms.saturating_sub(h.created_at_ms) as f64 / 3_600_000.0).max(0.0);
                        let is_self_bg = h.key_tag.starts_with("self:");
                        let is_room_hit = h.key_tag.starts_with("room:");
                        // 核心自我背景或 2 小时内刚聊过的新鲜记忆不误丢；其余按 #30 清晰度分层呈现
                        if dec.clarity_tier == MemoryClarityTier::Faded
                            && !is_self_bg
                            && age_hours > 2.0
                        {
                            continue;
                        }
                        if is_self_bg {
                            gated_lines.push(format!("- [芸汐自身背景] {}", h.text));
                        } else if is_room_hit {
                            let time_anchor = format_relative_time_zh(now_ms, h.created_at_ms);
                            if dec.spontaneous_assoc >= 0.68 && age_hours >= 12.0 {
                                gated_lines.push(format!(
                                    "- [突然联想到·{time_anchor}] {}",
                                    h.text
                                ));
                            } else if dec.clarity_tier == MemoryClarityTier::Fuzzy
                                && age_hours >= 24.0
                            {
                                gated_lines.push(format!(
                                    "- [隐约模糊记得·{time_anchor}] {}",
                                    h.text
                                ));
                            } else {
                                gated_lines.push(format!(
                                    "- [{time_anchor}·对方曾提到] {}",
                                    h.text
                                ));
                            }
                        } else {
                            let time_anchor = format_relative_time_zh(now_ms, h.created_at_ms);
                            gated_lines.push(format!("- [{time_anchor}·记录] {}", h.text));
                        }
                    }
                    gated_lines.join("\n")
                };
                let policy_traces: Vec<_> = guard
                    .neural_suite
                    .hopfield
                    .select_policy_traces(
                        if is_owner_turn {
                            MemoryRecallScope::OwnerConsole {
                                room_id: &room_id_str,
                            }
                        } else {
                            MemoryRecallScope::RoomIsolated {
                                room_id: &room_id_str,
                            }
                        },
                        latest_text,
                        now_ms,
                        12,
                    )
                    .into_iter()
                    .filter(|(t, _)| !t.key_tag.starts_with("curiosity-"))
                    .take(8)
                    .collect();
                guard.last_hopfield_recall = Some(recall);
                let descs = guard.open_tool_descriptors();
                let open_pred = guard
                    .neural_suite
                    .bi_router
                    .route(&ctx16, latest_text, &descs);
                guard.last_open_route = Some(open_pred.clone());
                let pred = if allow_owner_tools {
                    let p = guard.neural_suite.tool_router.predict(&ctx16, latest_text);
                    guard.last_route_prediction = Some(p.clone());
                    Some(p)
                } else {
                    None
                };
                let recent_dialogue: Vec<DialogueTurn> = guard
                    .room_messages
                    .get(&room_id_str)
                    .map(|dq| {
                        dq.iter()
                            .rev()
                            .take(8)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .map(|m| DialogueTurn {
                                is_self: m.role == "yunxi",
                                speaker: m.sender_name.clone(),
                                text: m.text.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let atmo = guard.room_atmosphere(&room_id_str, now_ms);
                let energy = guard.agent.self_state.energy_at(now_ms);
                let aff = guard.neural_suite.critic.affect;
                let is_group_f = if space_kind == SpaceKind::Group { 1.0 } else { 0.0 };
                let is_direct_f = if matches!(prep.trigger, TriggerReason::Reflex(_)) {
                    1.0
                } else {
                    0.0
                };
                let crowd_restraint_reason: Option<&'static str> = if space_kind == SpaceKind::Group {
                    if atmo.dyadic_crosstalk {
                        Some("群内双人互聊中")
                    } else if atmo.latest_question_already_answered {
                        Some("问题已由群友答完")
                    } else if atmo.address_class
                        == yunxi_runtime::continuous::CrowdAddressClass::ThirdPartyMention
                    {
                        Some("第三人称转述提及")
                    } else if atmo.speaking_share_throttled {
                        Some("近期发言份额超公平阈值")
                    } else if atmo.self_recently_ignored {
                        Some("刚说话无人接茬降温")
                    } else {
                        None
                    }
                } else {
                    None
                };
                let circ_st = guard.neural_suite.circadian.state;
                let circ_ro = guard.neural_suite.circadian.last_readout;
                let rel_profile = guard
                    .neural_suite
                    .relational_schema
                    .profile_for_room(&room_id_str)
                    .cloned();
                let rel_fam = rel_profile
                    .as_ref()
                    .map(|p| p.familiarity_score)
                    .unwrap_or(guard.last_jepa_familiarity);
                let effective_energy = (0.55 * energy + 0.45 * circ_st.wakefulness).clamp(0.05, 1.0);
                let raw_valence =
                    (0.55 * aff.valence + 0.45 * (circ_st.affect_valence * 2.0 - 1.0))
                        .clamp(-1.0, 1.0);

                // #27 颞顶联合区心智理论网（TPJ ToMnet）：从本房间近期互动节奏与表面反差推断隐藏心智状态
                let (avg_prev_chars, reply_gap_secs, unanswered_ratio) = guard
                    .room_messages
                    .get(&room_id_str)
                    .map(|dq| {
                        let user_lens: Vec<f64> = dq
                            .iter()
                            .rev()
                            .skip(1)
                            .filter(|m| m.role != "yunxi")
                            .take(5)
                            .map(|m| m.text.chars().count() as f64)
                            .collect();
                        let avg_c = if user_lens.is_empty() {
                            latest_text.chars().count().max(12) as f64
                        } else {
                            user_lens.iter().sum::<f64>() / (user_lens.len() as f64)
                        };
                        let last_yunxi_ms = dq
                            .iter()
                            .rev()
                            .find(|m| m.role == "yunxi")
                            .map(|m| m.at_ms)
                            .unwrap_or(now_ms - 15_000);
                        let gap_s =
                            (now_ms.saturating_sub(last_yunxi_ms) as f64 / 1000.0).clamp(0.0, 3600.0);
                        let trailing_yunxi = dq
                            .iter()
                            .rev()
                            .skip(1)
                            .take_while(|m| m.role == "yunxi")
                            .count();
                        (avg_c, gap_s, (trailing_yunxi as f64 / 3.0).clamp(0.0, 1.0))
                    })
                    .unwrap_or((16.0, 15.0, 0.0));
                let local_hour = ((now_ms / 1000 + 8 * 3600).rem_euclid(86_400) as f64) / 3600.0;
                let late_night_flag = if !(6.5..23.0).contains(&local_hour) {
                    0.9
                } else if local_hour >= 22.0 {
                    0.5
                } else {
                    0.05
                };
                // 仅使用本房间 5 分钟内新鲜的 `#23` 跨模态情绪，杜绝历史语音测试跨房或陈旧污染纯文本对话
                let fresh_room_mm = guard
                    .room_multimodal_affect
                    .get(&room_id_str)
                    .filter(|(ts, _)| now_ms.saturating_sub(*ts) <= 5 * 60_000)
                    .map(|(_, m)| *m);
                let mm_mismatch = fresh_room_mm
                    .map(|m| m.text_voice_mismatch)
                    .unwrap_or(0.0);
                let prior_inertia = guard
                    .neural_suite
                    .mood_inertia_acc
                    .room_inertia
                    .get(&room_id_str)
                    .copied()
                    .unwrap_or_default();
                let soc_sig = guard
                    .neural_suite
                    .social_cortex
                    .predict_social_signals(latest_text);
                let warm_sig = soc_sig.cheer.max(soc_sig.friendly_ack);
                let surface_val =
                    (raw_valence + 0.35 * (warm_sig - soc_sig.annoyed_noisy)).clamp(-1.0, 1.0);
                let q_engage = if latest_text.contains('?') || latest_text.contains('？') {
                    0.85
                } else if latest_text.chars().count() >= 18 {
                    0.60
                } else {
                    0.20
                };
                let tom_obs_vec = build_tom_turn_features(
                    latest_text.chars().count(),
                    avg_prev_chars,
                    reply_gap_secs,
                    surface_val,
                    prior_inertia.valence_inertia,
                    q_engage,
                    !matches!(prep.trigger, TriggerReason::GoalDue(_)),
                    late_night_flag,
                    mm_mismatch,
                );
                let tom_ctx = build_tom_context_features(
                    tom_obs_vec[0],
                    tom_obs_vec[1],
                    tom_obs_vec[2],
                    tom_obs_vec[5],
                    rel_fam,
                    unanswered_ratio,
                    space_kind == SpaceKind::Group,
                    late_night_flag,
                );
                let tom_belief = guard.neural_suite.theory_of_mind.observe_turn_and_infer(
                    &room_id_str,
                    TomTurnObservation {
                        at_ms: now_ms,
                        features: tom_obs_vec,
                    },
                    tom_ctx,
                );
                guard.last_tom_belief = Some(tom_belief);

                // #28 前扣带回情绪惯性动力学（Emotional Inertia ODE）：按真实经过时间演进跨轮情绪余震
                let incoming_friction =
                    (soc_sig.annoyed_noisy * 0.85 + (-surface_val).max(0.0) * 0.45).clamp(0.0, 1.0);
                let repair_warmth =
                    (warm_sig * 0.80 + surface_val.max(0.0) * 0.40).clamp(0.0, 1.0);
                let room_inertia = guard.neural_suite.mood_inertia_acc.step_room_inertia(
                    &room_id_str,
                    now_ms,
                    surface_val,
                    incoming_friction,
                    rel_fam,
                    effective_energy,
                    aff.arousal,
                    repair_warmth,
                    tom_belief.subtext_masking,
                    space_kind == SpaceKind::Group,
                );

                // 汇总 #27/#28/#29 极简客观神经内省线索（不写死规则，仅在信号显著时浮现）
                let mut neural_subtle_hints = Vec::new();
                if let Some(h) = tom_belief.subtle_observation_hint() {
                    neural_subtle_hints.push(h);
                }
                if let Some(h) = room_inertia.subtle_feeling_hint() {
                    neural_subtle_hints.push(h);
                }
                let life_lines = guard.neural_suite.autobio_life.recent_timeline_summary(2);
                if !life_lines.is_empty() {
                    neural_subtle_hints.push(format!(
                        "芸汐今日连续生活轨迹：{}",
                        life_lines.join(" → ")
                    ));
                }

                let restraint_signal = if crowd_restraint_reason.is_some() {
                    0.95
                } else {
                    (circ_ro.boundary_restraint * 0.85 + tom_belief.space_need * 0.25)
                        .clamp(0.05, 0.94)
                };
                let pre_mem_state = [
                    effective_energy,
                    raw_valence,
                    aff.arousal,
                    (0.5 * aff.curiosity_reserve + 0.5 * circ_st.curiosity_drive).clamp(0.0, 1.0),
                    (atmo.messages_per_minute / 20.0).clamp(0.0, 1.0),
                    is_group_f,
                    is_direct_f,
                    rel_fam.clamp(0.0, 1.0),
                    restraint_signal,
                    circ_st.mild_friction.max(room_inertia.hurt_residue).clamp(0.0, 1.0),
                ];
                // #25 行为记忆交叉注意力 FiLM 调制网：
                // 扫描本房间隔离记忆痕与关系图式，产出 Damasio 躯体情绪牵引、One-Shot 动作偏置与 #10 隐藏层 FiLM 门控。
                let mem_mod = guard.neural_suite.memory_policy.modulate(
                    &pre_mem_state,
                    rel_profile.as_ref(),
                    rel_fam,
                    &policy_traces,
                );
                guard.last_memory_modulation = Some(mem_mod.clone());
                // Damasio 躯体标记直连底层情绪：回忆本身真实牵动 #6 多巴胺效价与唤醒度（零文字硬演）
                if mem_mod.memory_confidence >= 0.10 {
                    guard.neural_suite.critic.affect.valence = (guard
                        .neural_suite
                        .critic
                        .affect
                        .valence
                        + 0.25 * mem_mod.somatic_valence_delta)
                        .clamp(-1.0, 1.0);
                    guard.neural_suite.critic.affect.arousal = (guard
                        .neural_suite
                        .critic
                        .affect
                        .arousal
                        + 0.25 * mem_mod.somatic_arousal_delta)
                        .clamp(0.0, 1.0);
                }

                // #32 全局工作空间 Transformer 总线（Global Workspace Self-Attention）：
                // 将 8 大脑区实时状态投射为 8 个脑区 Token + [CLS]，通过 4 头自注意力动态竞争并广播统一全局调制，
                // 彻底取代各脑区之间的手工线性加权公式！
                let last_acc = guard.neural_suite.mood_inertia_acc.last_acc_readout;
                let last_mm = fresh_room_mm;
                let last_sm = guard.neural_suite.sensorimotor.last_reflex;
                let life_act = guard.neural_suite.autobio_life.current_activity;
                let gwt_input = GlobalWorkspaceInput {
                    regions: [
                        [
                            circ_st.wakefulness,
                            circ_st.sleep_pressure,
                            circ_st.affect_valence,
                            circ_st.curiosity_drive,
                            circ_ro.boundary_restraint,
                            circ_ro.sleep_hold_prob,
                        ],
                        [
                            mem_mod.memory_confidence,
                            mem_mod.somatic_valence_delta,
                            mem_mod.somatic_arousal_delta,
                            mem_mod.speak_bias(),
                            mem_mod.stay_quiet_bias(),
                            mem_mod.proactive_outreach_bias(),
                        ],
                        [
                            tom_belief.busy_prob,
                            tom_belief.subtext_masking,
                            tom_belief.patience_reserve,
                            tom_belief.space_need,
                            tom_belief.prosody_granularity_scale - 1.0,
                            tom_belief.initiative_restraint_bias,
                        ],
                        [
                            room_inertia.valence_inertia,
                            room_inertia.hurt_residue,
                            room_inertia.awkward_residue,
                            last_acc.map(|a| a.conflict_prob).unwrap_or(0.08),
                            last_acc.map(|a| a.repair_impulse_prob).unwrap_or(0.05),
                            incoming_friction,
                        ],
                        [
                            rel_fam.clamp(0.0, 1.0),
                            rel_profile
                                .as_ref()
                                .map(|p| p.playfulness_comfort)
                                .unwrap_or(0.5),
                            rel_profile
                                .as_ref()
                                .map(|p| p.trust_depth)
                                .unwrap_or(0.5),
                            rel_profile
                                .as_ref()
                                .map(|p| p.care_sensitivity)
                                .unwrap_or(0.5),
                            is_group_f,
                            is_direct_f,
                        ],
                        [
                            (life_act as usize as f64) / 5.0,
                            (guard.neural_suite.autobio_life.continuity_hours / 6.0).clamp(0.0, 1.0),
                            if life_act == LifeActivityKind::RestingOrSleep { 1.0 } else { 0.0 },
                            if life_act == LifeActivityKind::ClassOrStudy { 1.0 } else { 0.0 },
                            if matches!(
                                life_act,
                                LifeActivityKind::ListeningMusicChill
                                    | LifeActivityKind::GamingOrHobby
                            ) {
                                1.0
                            } else {
                                0.0
                            },
                            guard.last_jepa_surprise.clamp(0.0, 1.0),
                        ],
                        [
                            last_mm.map(|m| m.fused_valence).unwrap_or(surface_val),
                            last_mm.map(|m| m.fused_arousal).unwrap_or(aff.arousal),
                            mm_mismatch,
                            last_mm
                                .map(|m| m.comfort_need)
                                .unwrap_or_else(|| (-surface_val).max(0.0) * 0.45),
                            surface_val,
                            aff.arousal,
                        ],
                        [
                            last_sm.map(|s| s.barge_in_yield_prob).unwrap_or(0.05),
                            last_sm.map(|s| s.backchannel_nod_prob).unwrap_or(0.35),
                            last_sm.map(|s| s.orienting_reflex_prob).unwrap_or(0.10),
                            last_sm.map(|s| s.interoceptive_fatigue_drive).unwrap_or(0.08),
                            last_sm.map(|s| s.gaze_lock_strength).unwrap_or(0.65),
                            last_sm.map(|s| s.motor_expressivity).unwrap_or(0.55),
                        ],
                    ],
                };
                let gwt_broadcast = guard.neural_suite.global_workspace.broadcast(&gwt_input);
                guard.last_global_workspace = Some(gwt_broadcast.clone());

                let gwt_restraint = if crowd_restraint_reason.is_some() {
                    0.95
                } else {
                    gwt_broadcast.global_restraint
                };
                let prosody_state_base = [
                    gwt_broadcast.global_energy,
                    gwt_broadcast.global_valence,
                    gwt_broadcast.global_arousal,
                    (0.5 * aff.curiosity_reserve + 0.5 * circ_st.curiosity_drive).clamp(0.0, 1.0),
                    (atmo.messages_per_minute / 20.0).clamp(0.0, 1.0),
                    is_group_f,
                    is_direct_f,
                    rel_fam.clamp(0.0, 1.0),
                    gwt_restraint,
                    circ_st.mild_friction.max(room_inertia.hurt_residue).clamp(0.0, 1.0),
                ];
                (
                    hop_str,
                    ctx16,
                    pred,
                    open_pred,
                    descs,
                    guard.persona.clone(),
                    guard.default_watched_service(),
                    recent_dialogue,
                    prosody_state_base,
                    crowd_restraint_reason,
                    mem_mod,
                    tom_belief,
                    room_inertia,
                    gwt_broadcast,
                    neural_subtle_hints,
                )
            };
            if !neural_subtle_hints.is_empty() {
                let extra = neural_subtle_hints.join("\n");
                channel_capability_fact = Some(match channel_capability_fact {
                    Some(existing) if !existing.is_empty() => format!("{existing}\n{extra}"),
                    _ => extra,
                });
            }

            // One-Shot 神经情景动作门控：若 #25 记住类似场景下发语音曾招致明显负反馈（如“凌晨室友睡了别发语音”），
            // 直接在动作空间收起语音工具权限（零提示词工程，行为由记忆直接驱动！）
            let effective_voice_enabled =
                voice_enabled && mem_modulation.send_voice_bias() > -0.45;
            let tool_tier = if allow_owner_tools {
                ToolAccessTier::FullOwner {
                    voice_enabled: effective_voice_enabled,
                }
            } else if effective_voice_enabled {
                ToolAccessTier::VoiceOnly
            } else {
                ToolAccessTier::None
            };

            // 由 #11 路由与双塔开放神经路由联合判定是否与宿主机/服务相关（高置信闲聊绝不注入宿主机 CPU/内存简报）
            let closed_says_no_tool = route_pred
                .as_ref()
                .is_some_and(|p| p.predicted == ToolRouteClass::NoTool && p.confidence >= 0.72);
            let include_world_brief = is_owner_turn
                && !closed_says_no_tool
                && (route_pred.as_ref().is_some_and(|p| {
                    matches!(
                        p.predicted,
                        ToolRouteClass::InspectHost | ToolRouteClass::InspectService
                    ) && p.confidence >= 0.45
                }) || (open_route_pred.confidence >= 0.40
                    && open_route_pred.selected_tool.as_deref().is_some_and(|t| {
                        matches!(t, "inspect_host" | "inspect_service" | "restart_service")
                            && open_route_pred
                                .ranked
                                .first()
                                .is_some_and(|r| r.name == t && r.similarity >= 0.52)
                    })));

            let mut rounds: Vec<ToolRoundFeedback> = Vec::new();
            let mut executed_tool_names: Vec<String> = Vec::new();
            let mut llm_called_tool_names: Vec<String> = Vec::new();
            let mut tainted_sources: Vec<String> = Vec::new();

            // 决策概率埋点（Dudík 2011 DR-OPE）：记录本轮双塔开放工具路由完整概率分布
            {
                let mut guard = self.inner.lock().await;
                let action_probs: Vec<(String, f64)> = open_route_pred
                    .ranked
                    .iter()
                    .take(6)
                    .map(|s| (s.name.clone(), s.probability))
                    .collect();
                let chosen_act = open_route_pred
                    .selected_tool
                    .clone()
                    .unwrap_or_else(|| "none".into());
                let probs_only: Vec<f64> = action_probs.iter().map(|(_, p)| *p).collect();
                let cset = guard.neural_suite.conformal.predict_set(&probs_only);
                let mut z16 = [0.0_f64; 16];
                for (dst, &src) in z16.iter_mut().zip(ctx16.iter()) {
                    *dst = f64::from(src);
                }
                let (epistemic, _) = guard
                    .neural_suite
                    .epistemic_ensemble
                    .epistemic_disagreement(&z16);
                let pred_val = guard.neural_suite.critic.last_value;
                guard.neural_suite.propensity_log.record_decision(
                    now_ms,
                    &room_id_str,
                    "bi_encoder_open_router",
                    chosen_act,
                    action_probs,
                    true,
                    cset.set_size,
                    epistemic,
                    pred_val,
                );
            }

            // 神经工具路由网高置信度只读预取：仅在允许工具调用（主人通道）且路由未明确判为纯闲聊时，
            // 预取真实只读体检/日志/笔记查询（绝不误执行 wait_context / schedule_self 等非只读/虚拟动作），省掉一轮 LLM 往返！
            let prefetch_tool: Option<(String, Value)> = if allow_owner_tools
                && self.llm_cfg.is_live_enabled()
                && !closed_says_no_tool
                && mem_modulation.use_tool_bias() > -0.45
            {
                if let Some(ref pred) = route_pred
                    && pred.allow_speculative_prefetch
                    && let Some(ref tool_name) = pred.tool_name
                {
                    let args = match pred.predicted {
                        ToolRouteClass::InspectService => json!({ "unit": default_svc, "lines": 8 }),
                        _ => json!({}),
                    };
                    Some((tool_name.clone(), args))
                } else if open_route_pred.allow_speculative_prefetch
                    && open_route_pred.confidence >= 0.45
                    && let Some(tool_name) = open_route_pred.selected_tool.as_deref().filter(|t| {
                        matches!(
                            *t,
                            "inspect_host" | "inspect_service" | "read_notes" | "list_reminders"
                        ) && open_route_pred
                            .prefetch_tools
                            .iter()
                            .any(|pt| pt == t)
                            && open_route_pred
                                .ranked
                                .first()
                                .is_some_and(|r| r.name == *t && r.similarity >= 0.52)
                    })
                {
                    let args = if tool_name == "inspect_service" {
                        json!({ "unit": default_svc, "lines": 8 })
                    } else {
                        json!({})
                    };
                    Some((tool_name.to_string(), args))
                } else {
                    None
                }
            } else {
                None
            };

            if let Some((tool_name, args)) = prefetch_tool {
                let pre_call = ToolCallRequest {
                    tool: tool_name.clone(),
                    args,
                };
                let rec = self
                    .execute_tool_call_with_taint(
                        &pre_call,
                        &room_id_str,
                        &tainted_sources,
                        allow_owner_tools,
                    )
                    .await;
                executed_tool_names.push(rec.tool.clone());
                let prompt_output = if is_untrusted_output_tool(&rec.tool) {
                    if !tainted_sources.contains(&rec.tool) {
                        tainted_sources.push(rec.tool.clone());
                    }
                    Tainted::untrusted(&rec.tool, rec.output_summary.clone())
                        .into_spotlighted_prompt_text()
                } else {
                    rec.output_summary.clone()
                };
                {
                    let guard = self.inner.lock().await;
                    cur_world_brief = format_world_brief(&guard);
                }
                rounds.push(ToolRoundFeedback {
                    reasoning_content: String::new(),
                    invocations: vec![(
                        NativeToolInvocation {
                            call_id: "prefetch_0".into(),
                            request: pre_call,
                        },
                        prompt_output,
                    )],
                });
            }

            let turn_images: Vec<String> = {
                let mut guard = self.inner.lock().await;
                guard
                    .pending_room_images
                    .remove(&room_id_str)
                    .unwrap_or_default()
            };

            let mut final_plan = None;

            for _round in 0..MAX_TOOL_ROUNDS {
                let mut p_state = prosody_state_base;
                p_state[9] = if rounds.is_empty() { 0.0 } else { 1.0 };
                let prosody = {
                    let mut guard = self.inner.lock().await;
                    let mut pc = guard.neural_suite.prosody.compute_control_with_film(
                        &p_state,
                        &mem_modulation.film_gamma,
                        &mem_modulation.film_beta,
                    );
                    let mem_speak_delta =
                        (mem_modulation.speak_bias() - mem_modulation.stay_quiet_bias()) * 0.22;
                    pc.speak_willingness = (pc.speak_willingness + mem_speak_delta).clamp(0.02, 0.99);
                    // 由 #32 全局工作空间 Transformer 总线直接广播统一韵律粒度增益（彻底取代手工脑区加权）
                    pc.bubble_granularity =
                        (pc.bubble_granularity * gwt_broadcast.prosody_granularity_gain)
                            .clamp(0.05, 0.98);
                    pc.typing_pace = (pc.typing_pace * (0.75 + 0.35 * gwt_broadcast.global_energy))
                        .clamp(0.08, 0.98);
                    let _ = &room_inertia;
                    guard.last_prosody = Some(pc);
                    pc
                };

                let outcome = decide_jarvis_turn(
                    &self.http_client,
                    &self.llm_cfg,
                    &ReplyContext {
                        space_id: &prep.space_id,
                        space_kind,
                        card: &prep.card,
                        reason: &prep.trigger,
                        world_brief: &cur_world_brief,
                        hopfield_brief: &hopfield_brief,
                        recent_dialogue: &recent_dialogue,
                        user_or_event_text: latest_text,
                        persona: &persona_snapshot,
                        prosody,
                        include_world_brief,
                        tool_tier,
                        channel_capability_fact: channel_capability_fact.as_deref(),
                        crowd_restraint_reason,
                        image_data_urls: &turn_images,
                        vision_cfg: self.multimodal_cfg.vision.as_ref(),
                    },
                    &rounds,
                )
                .await;

                match outcome {
                    LlmTurnOutcome::Final(plan) => {
                        final_plan = Some(plan);
                        break;
                    }
                    LlmTurnOutcome::CallTools {
                        reasoning_content,
                        invocations,
                    } => {
                        let mut round_pairs = Vec::new();
                        for inv in invocations.into_iter().take(3) {
                            let rec = self
                                .execute_tool_call_with_taint(
                                    &inv.request,
                                    &room_id_str,
                                    &tainted_sources,
                                    allow_owner_tools,
                                )
                                .await;
                            executed_tool_names.push(rec.tool.clone());
                            llm_called_tool_names.push(rec.tool.clone());
                            let prompt_output = if is_untrusted_output_tool(&rec.tool) {
                                if !tainted_sources.contains(&rec.tool) {
                                    tainted_sources.push(rec.tool.clone());
                                }
                                Tainted::untrusted(&rec.tool, rec.output_summary.clone())
                                    .into_spotlighted_prompt_text()
                            } else {
                                rec.output_summary.clone()
                            };
                            round_pairs.push((inv, prompt_output));
                        }
                        {
                            let guard = self.inner.lock().await;
                            cur_world_brief = format_world_brief(&guard);
                        }
                        rounds.push(ToolRoundFeedback {
                            reasoning_content,
                            invocations: round_pairs,
                        });
                    }
                }
            }

            // 把本轮「大模型真实主动调用」的工具选择反哺进双塔开放路由与固定路由自蒸馏缓冲（绝不拿猜测预取结果自蒸馏，杜绝正反馈漂移！）
            if allow_owner_tools {
                let mut guard = self.inner.lock().await;
                let primary_tool = llm_called_tool_names.first().map(String::as_str);
                guard.neural_suite.tool_router.record_distill_sample(
                    &ctx16,
                    latest_text,
                    primary_tool,
                    now_ms,
                );
                if let Some(tool_name) = primary_tool {
                    guard.neural_suite.bi_router.record_open_distill(
                        &ctx16,
                        latest_text,
                        tool_name,
                        &open_descs,
                        now_ms,
                    );
                }
            }

            let mut final_p_state = prosody_state_base;
            final_p_state[9] = if rounds.is_empty() { 0.0 } else { 1.0 };
            let mut final_prosody = {
                let guard = self.inner.lock().await;
                let mut pc = guard.neural_suite.prosody.compute_control_with_film(
                    &final_p_state,
                    &mem_modulation.film_gamma,
                    &mem_modulation.film_beta,
                );
                let mem_speak_delta =
                    (mem_modulation.speak_bias() - mem_modulation.stay_quiet_bias()) * 0.22;
                pc.speak_willingness = (pc.speak_willingness + mem_speak_delta).clamp(0.02, 0.99);
                pc
            };
            // 工具调用产出具体数据时给足发声余量，避免像“状态挺稳的：”这样被短 token 截断半截
            if !rounds.is_empty() {
                final_prosody.max_tokens = final_prosody.max_tokens.max(220);
            }

            let mut plan = match final_plan {
                Some(p) => p,
                None => match decide_jarvis_turn(
                    &self.http_client,
                    &self.llm_cfg,
                    &ReplyContext {
                        space_id: &prep.space_id,
                        space_kind,
                        card: &prep.card,
                        reason: &prep.trigger,
                        world_brief: &cur_world_brief,
                        hopfield_brief: &hopfield_brief,
                        recent_dialogue: &recent_dialogue,
                        user_or_event_text: latest_text,
                        persona: &persona_snapshot,
                        prosody: final_prosody,
                        include_world_brief,
                        tool_tier: ToolAccessTier::None,
                        channel_capability_fact: channel_capability_fact.as_deref(),
                        crowd_restraint_reason,
                        image_data_urls: &turn_images,
                        vision_cfg: self.multimodal_cfg.vision.as_ref(),
                    },
                    &rounds,
                )
                .await
                {
                    LlmTurnOutcome::Final(p) => p,
                    LlmTurnOutcome::CallTools { .. } => super::llm::generate_jarvis_reply(
                        &self.http_client,
                        &self.llm_cfg,
                        &ReplyContext {
                            space_id: &prep.space_id,
                            space_kind,
                            card: &prep.card,
                            reason: &prep.trigger,
                            world_brief: &cur_world_brief,
                            hopfield_brief: &hopfield_brief,
                            recent_dialogue: &recent_dialogue,
                            user_or_event_text: latest_text,
                            persona: &persona_snapshot,
                            prosody: final_prosody,
                            include_world_brief,
                            tool_tier: ToolAccessTier::None,
                            channel_capability_fact: channel_capability_fact.as_deref(),
                            crowd_restraint_reason,
                            image_data_urls: &turn_images,
                            vision_cfg: self.multimodal_cfg.vision.as_ref(),
                        },
                    )
                    .await,
                },
            };

            // 输出侧出戏自曝拦截（不挑底层模型）：一旦云端模型嘴瓢吐出“我不是真人 / 系统提示词 / 底层模型”，
            // 立即拦截不发、沉淀为 KTO/DPO 负样本并在线纠偏自然度网，随后高温度重采样一次；若仍露馅则平滑带过。
            if let ExternalAction::Say { ref mut text, .. } = plan.proposal.external
                && yunxi_runtime::continuous::detects_ai_self_disclosure(text)
            {
                let leaked_raw = text.clone();
                let (arousal, mut resample_prosody) = {
                    let mut guard = self.inner.lock().await;
                    let feat = yunxi_runtime::continuous::extract_expression_features(&leaked_raw);
                    let _ = guard.neural_suite.naturalness.train_step(&feat, 0.0, 0.15);
                    guard.neural_suite.pref_buffer.record(
                        latest_text.to_string(),
                        leaked_raw.clone(),
                        0.05,
                        -1.0,
                        Some("out_of_character_self_disclosure".into()),
                        now_ms,
                    );
                    guard.neural_suite.pref_buffer.record_kto(
                        latest_text.to_string(),
                        leaked_raw.clone(),
                        false,
                        1.5,
                        "ooc_self_disclosure_blocked",
                        now_ms,
                    );
                    let mut p = final_prosody;
                    p.temperature = 0.95;
                    p.max_tokens = p.max_tokens.max(240);
                    (guard.neural_suite.critic.affect.arousal, p)
                };
                resample_prosody.speak_willingness = 1.0;

                // 先尝试 1 次高温度无工具短重采样，若仍触发出戏自曝则用温和自然带过兜底
                let mut replacement: Option<String> = None;
                if self.llm_cfg.is_live_enabled() {
                    let retry_plan = super::llm::generate_jarvis_reply(
                        &self.http_client,
                        &self.llm_cfg,
                        &ReplyContext {
                            space_id: &prep.space_id,
                            space_kind,
                            card: &prep.card,
                            reason: &prep.trigger,
                            world_brief: &cur_world_brief,
                            hopfield_brief: &hopfield_brief,
                            recent_dialogue: &recent_dialogue,
                            user_or_event_text: latest_text,
                            persona: &persona_snapshot,
                            prosody: resample_prosody,
                            include_world_brief: false,
                            tool_tier: ToolAccessTier::None,
                            channel_capability_fact: None,
                            crowd_restraint_reason: None,
                            image_data_urls: &[],
                            vision_cfg: None,
                        },
                    )
                    .await;
                    if let ExternalAction::Say { text: retry_txt, .. } = retry_plan.proposal.external
                        && !retry_txt.trim().is_empty()
                        && !yunxi_runtime::continuous::detects_ai_self_disclosure(&retry_txt)
                    {
                        replacement = Some(retry_txt);
                    }
                }
                let chosen_text = replacement.unwrap_or_else(|| {
                    let asks_home = yunxi_runtime::continuous::hybrid_semantic_similarity(
                        latest_text,
                        "你住在哪里是哪个城市老家坐标现居哪边人",
                    )
                    .0 >= 0.36;
                    let seed = (now_ms as u64).wrapping_add(latest_text.len() as u64 * 17);
                    yunxi_runtime::continuous::soft_identity_deflection(
                        probe_kind, seed, arousal, asks_home,
                    )
                    .to_string()
                });
                {
                    let mut guard = self.inner.lock().await;
                    guard.neural_suite.pref_buffer.record_dpo_pair(
                        latest_text.to_string(),
                        chosen_text.clone(),
                        leaked_raw,
                        0.88,
                        0.05,
                        "ooc_self_disclosure_guard",
                        now_ms,
                    );
                }
                *text = chosen_text;
            }

            // 用 385 参数神经自然度偏好网 + #17 戏精动作旁白神经检测做零提示词后门控：
            // 剥离括号动作旁白（如“（歪头看你一眼）啊”）、内部控制标签及 Markdown 脚手架，并沉淀 DPO 负样本；
            // 若剥离旁白后只剩空壳语气词，高温度干净重采样 1 次，仍不自然则转静默。
            let mut drop_empty_after_ctrl = false;
            let mut hollow_stage_rejected: Option<String> = None;
            if let ExternalAction::Say { ref mut text, .. } = plan.proposal.external {
                let mut guard = self.inner.lock().await;
                let gate = guard.neural_suite.naturalness.gate_and_denoise(text);
                guard.last_naturalness = Some(gate.final_score);
                if gate.was_denoised {
                    if let Some(rejected_raw) = gate.rejected_raw.clone() {
                        if !gate.output.trim().is_empty() {
                            guard.neural_suite.pref_buffer.record_dpo_pair(
                                latest_text.to_string(),
                                gate.output.clone(),
                                rejected_raw.clone(),
                                gate.final_score,
                                gate.raw_score,
                                "neural_expression_gate",
                                now_ms,
                            );
                        } else {
                            hollow_stage_rejected = Some(rejected_raw.clone());
                        }
                        guard.neural_suite.pref_buffer.record(
                            latest_text.to_string(),
                            rejected_raw,
                            gate.raw_score,
                            -0.45,
                            None,
                            now_ms,
                        );
                    }
                    *text = gate.output.clone();
                }
                if text.trim().is_empty() {
                    drop_empty_after_ctrl = true;
                } else {
                    let nat_reward = if gate.final_score >= 0.60 { 0.35 } else { -0.25 };
                    guard.neural_suite.pref_buffer.record(
                        latest_text.to_string(),
                        text.clone(),
                        gate.final_score,
                        nat_reward,
                        None,
                        now_ms,
                    );
                    guard.neural_suite.pref_buffer.record_kto(
                        latest_text.to_string(),
                        text.clone(),
                        gate.final_score >= 0.62,
                        1.0,
                        if gate.was_denoised {
                            "neural_gate_denoised"
                        } else {
                            "neural_gate_direct"
                        },
                        now_ms,
                    );
                }
            }
            if drop_empty_after_ctrl {
                // 若因剥离戏精旁白导致变空壳且当前是直呼/私聊场景，干净重采样 1 次（零提示词工程）
                let mut resampled: Option<String> = None;
                if let Some(ref rej_raw) = hollow_stage_rejected
                    && self.llm_cfg.is_live_enabled()
                    && (prep.trigger.is_direct_reflex() || !matches!(space_kind, SpaceKind::Group))
                {
                    let mut retry_prosody = final_prosody;
                    retry_prosody.temperature = 0.88;
                    retry_prosody.max_tokens = 240;
                    retry_prosody.speak_willingness = 1.0;
                    let retry_plan = super::llm::generate_jarvis_reply(
                        &self.http_client,
                        &self.llm_cfg,
                        &ReplyContext {
                            space_id: &prep.space_id,
                            space_kind,
                            card: &prep.card,
                            reason: &prep.trigger,
                            world_brief: &cur_world_brief,
                            hopfield_brief: &hopfield_brief,
                            recent_dialogue: &recent_dialogue,
                            user_or_event_text: latest_text,
                            persona: &persona_snapshot,
                            prosody: retry_prosody,
                            include_world_brief: false,
                            tool_tier: ToolAccessTier::None,
                            channel_capability_fact: None,
                            crowd_restraint_reason: None,
                            image_data_urls: &[],
                            vision_cfg: None,
                        },
                    )
                    .await;
                    if let ExternalAction::Say { text: retry_txt, .. } = retry_plan.proposal.external {
                        let clean_ctrl = yunxi_runtime::continuous::strip_llm_control_tokens(&retry_txt);
                        let (clean_stage, had_st) =
                            yunxi_runtime::continuous::strip_roleplay_stage_directions(&clean_ctrl);
                        if !clean_stage.trim().is_empty()
                            && !(had_st
                                && yunxi_runtime::continuous::is_hollow_after_stage_strip(&clean_stage))
                            && !yunxi_runtime::continuous::detects_ai_self_disclosure(&clean_stage)
                        {
                            let mut guard = self.inner.lock().await;
                            guard.neural_suite.pref_buffer.record_dpo_pair(
                                latest_text.to_string(),
                                clean_stage.clone(),
                                rej_raw.clone(),
                                0.86,
                                0.08,
                                "stage_direction_neural_guard",
                                now_ms,
                            );
                            resampled = Some(clean_stage);
                        }
                    }
                }
                plan.proposal.external = match resampled {
                    Some(text) => ExternalAction::Say {
                        space_id: prep.space_id.clone(),
                        text,
                        reply_to: None,
                    },
                    None => ExternalAction::Silent,
                };
            }

            // 若本轮已通过 send_voice_message / sing_song 发出真实语音，且大模型终结轮又复读了同一句或工具回执文本，
            // 自动静默掉重复文字气泡，避免语音气泡下面再贴一模一样的重复字。
            if let ExternalAction::Say { ref text, .. } = plan.proposal.external {
                let sent_voices: Vec<SentVoiceBubble> = {
                    let guard = self.inner.lock().await;
                    guard
                        .last_voice_bubbles
                        .get(&room_id_str)
                        .cloned()
                        .unwrap_or_default()
                };
                if !sent_voices.is_empty() {
                    let norm = |s: &str| -> String {
                        s.chars()
                            .filter(|c| !c.is_whitespace() && !matches!(c, '，' | '。' | '！' | '？' | '～' | '~' | ',' | '.' | '!' | '?' | '🎵'))
                            .collect()
                    };
                    let tn = norm(text);
                    let is_dup = tn.is_empty()
                        || text.starts_with("已成功发送真实语音")
                        || text.starts_with("已成功发送清唱语音")
                        || sent_voices.iter().any(|vb| {
                            let vn = norm(&vb.text);
                            !vn.is_empty() && (tn == vn || tn.contains(&vn) || vn.contains(&tn))
                        });
                    if is_dup {
                        plan.proposal.external = ExternalAction::Silent;
                        plan.extra_bubbles.clear();
                    }
                }
            }

            // 若客户端在思考期间主动调用了 `/rooms/{id}/cancel`，静默放弃本轮提交并清除输入态。
            let cancelled_mid_thought = {
                let guard = self.inner.lock().await;
                guard
                    .room_cancel_seq
                    .get(&room_id_str)
                    .copied()
                    .unwrap_or(0)
                    != cancel_seq_before
            };
            if cancelled_mid_thought {
                self.emit_sse_rich(
                    SseEventPayload {
                        kind: "typing_stop".into(),
                        room_id: room_id_str.clone(),
                        sender_name: "芸汐".into(),
                        layer: "Layer2Deliberation".into(),
                        signal_kind: "cancelled".into(),
                        text: String::new(),
                        at_ms: now_epoch_ms().max(now_ms),
                    },
                    Some(live_mood_label.clone()),
                    Some(live_status_note.clone()),
                    Some(false),
                );
                continue;
            }

            let commit_now = now_epoch_ms().max(now_ms);
            let is_goal_due_turn = matches!(prep.trigger, TriggerReason::GoalDue(_));
            let (committed, stale_dropped) = {
                let mut guard = self.inner.lock().await;
                let stale_before = guard.agent.metrics.stale_thoughts_superseded;
                let res = guard.agent.commit_prepared_thought(
                    prep,
                    plan.proposal,
                    Vec::new(),
                    commit_now,
                );
                let dropped = guard.agent.metrics.stale_thoughts_superseded > stale_before;
                let crowd_sum = guard
                    .room_atmosphere(&room_id_str, commit_now)
                    .focus_thread_summary;
                let cf_gain = pre_snapshot.as_ref().and_then(|(_, _, _, g)| *g);
                let decision_label = if dropped {
                    "翻篇作废·把话咽回去了".to_string()
                } else if let Some(ref entry) = res {
                    match &entry.outcome.accepted_external {
                        ExternalAction::Silent => "深思后决定闭嘴".into(),
                        ExternalAction::React { detail, .. } => format!("轻点表情 {detail}"),
                        ExternalAction::Say { .. } => "短句自然接话".into(),
                        other => format!("{other:?}"),
                    }
                } else {
                    "安静跳过".into()
                };
                guard.record_brain(BrainDecisionEntry {
                    at_ms: commit_now,
                    room_id: room_id_str.clone(),
                    trigger_summary: latest_text.chars().take(32).collect(),
                    decision: decision_label.clone(),
                    layer: "Layer2Deliberation".into(),
                    speak_net_gain: cf_gain,
                    crowd_summary: crowd_sum.clone(),
                    reason: plan.rationale.clone(),
                });
                // 将本轮真实行为写入海马体情景记忆痕（带当前躯体情绪与动作类别，等待后续用户反馈自动回填 reward）
                if !dropped && !latest_text.trim().is_empty() {
                    let action_kind = if executed_tool_names
                        .iter()
                        .any(|t| is_voice_expression_tool(t))
                    {
                        EpisodicActionKind::SendVoice
                    } else if !executed_tool_names.is_empty() {
                        EpisodicActionKind::UseTool
                    } else if is_goal_due_turn {
                        EpisodicActionKind::ProactiveOutreach
                    } else if res
                        .as_ref()
                        .is_some_and(|e| matches!(e.outcome.accepted_external, ExternalAction::Silent))
                    {
                        EpisodicActionKind::StayQuiet
                    } else {
                        EpisodicActionKind::Speak
                    };
                    let ep_ctx = [0.0_f32; HABIT_FEATURE_DIM];
                    let ep_text: String = latest_text.trim().chars().take(96).collect();
                    let cur_aff = guard.neural_suite.critic.affect;
                    guard.neural_suite.hopfield.store_episodic_memory(
                        format!("room:{room_id_str}:ep-{commit_now}"),
                        ep_text,
                        &ep_ctx,
                        0.45,
                        cur_aff.valence,
                        cur_aff.arousal,
                        action_kind,
                        0.0,
                        false,
                        commit_now,
                    );

                    // Daw (2005) 自蒸馏闭环（Layer 2 stay_quiet ↔ #15 NeuralSocialSignalNet）：
                    // - 正常私聊中若此前房间并未处于勿扰锁定期，Layer 2 仍主动调用 `stay_quiet`，说明当前这句本身即为新止话表达，
                    //   直接自蒸馏进 `#15`（含 256 维原型库与全局热同步）并加 4h DMN 勿扰锁，下次同类表达直走 Layer 0 零 token 秒闭嘴！
                    // - 若房间刚因前一句「别回我」已处于勿扰锁定期（或群聊环境），则要求语义边界带 `>= 0.30` 才蒸馏，
                    //   彻底防止把上下文跟随沉默的普通道晚安（如「我睡了，晚安」）误污染为止话句。
                    let trimmed_u = latest_text.trim();
                    if !is_goal_due_turn && trimmed_u.chars().count() <= 48 {
                        let cur_sig = guard
                            .neural_suite
                            .social_cortex
                            .predict_social_signals(trimmed_u);
                        let is_llm_stay_quiet = plan.rationale.contains("stay_quiet")
                            && res.as_ref().is_some_and(|e| {
                                matches!(e.outcome.accepted_external, ExternalAction::Silent)
                            });
                        let is_llm_spoke = res.as_ref().is_some_and(|e| {
                            matches!(e.outcome.accepted_external, ExternalAction::Say { .. })
                        });
                        let room_already_suppressed = guard
                            .neural_suite
                            .initiative
                            .rooms
                            .get(&room_id_str)
                            .is_some_and(|r| r.suppressed_until_ms > commit_now);
                        let dm_intrinsic_stop = space_kind == SpaceKind::DirectMessage
                            && !room_already_suppressed
                            && cur_sig.do_not_reply < 0.72;
                        let boundary_stop =
                            cur_sig.do_not_reply >= 0.30 && cur_sig.do_not_reply < 0.72;
                        if is_llm_stay_quiet && (dm_intrinsic_stop || boundary_stop) {
                            guard.neural_suite.social_cortex.record_online_social_feedback(
                                trimmed_u,
                                [
                                    cur_sig.owner_correction.clamp(0.0, 0.4),
                                    cur_sig.annoyed_noisy.clamp(0.0, 0.4),
                                    0.0,
                                    0.0,
                                    1.0,
                                ],
                            );
                            yunxi_runtime::continuous::sync_global_social_cortex(
                                &guard.neural_suite.social_cortex,
                            );
                            let room_st = guard
                                .neural_suite
                                .initiative
                                .rooms
                                .entry(room_id_str.clone())
                                .or_default();
                            room_st.suppressed_until_ms = room_st
                                .suppressed_until_ms
                                .max(commit_now + 4 * 3_600_000);
                        } else if is_llm_spoke
                            && cur_sig.do_not_reply >= 0.35
                            && cur_sig.do_not_reply < 0.72
                        {
                            guard.neural_suite.social_cortex.record_online_social_feedback(
                                trimmed_u,
                                [
                                    cur_sig.owner_correction,
                                    cur_sig.annoyed_noisy,
                                    cur_sig.cheer,
                                    cur_sig.friendly_ack,
                                    0.0,
                                ],
                            );
                            yunxi_runtime::continuous::sync_global_social_cortex(
                                &guard.neural_suite.social_cortex,
                            );
                        }
                    }
                }
                self.emit_sse(&SseEventPayload {
                    kind: "brain".into(),
                    room_id: room_id_str.clone(),
                    sender_name: "芸汐脑内".into(),
                    layer: "Layer2Deliberation".into(),
                    signal_kind: decision_label,
                    text: format!("{}｜{}", plan.rationale, crowd_sum),
                    at_ms: commit_now,
                });
                if dropped
                    || res
                        .as_ref()
                        .is_none_or(|e| matches!(e.outcome.accepted_external, ExternalAction::Silent))
                {
                    let (m_label, m_note, _, _, _) = guard.live_mood_snapshot(commit_now);
                    self.emit_sse_rich(
                        SseEventPayload {
                            kind: "typing_stop".into(),
                            room_id: room_id_str.clone(),
                            sender_name: "芸汐".into(),
                            layer: "Layer2Deliberation".into(),
                            signal_kind: if dropped { "stale_dropped" } else { "silent" }.into(),
                            text: String::new(),
                            at_ms: commit_now,
                        },
                        Some(m_label),
                        Some(m_note),
                        Some(false),
                    );
                }
                (res, dropped)
            };
            if let Some(entry) = committed {
                let mut clean_room_extras: Vec<String> = Vec::new();
                if !stale_dropped
                    && matches!(entry.outcome.accepted_external, ExternalAction::Say { .. })
                {
                    let guard = self.inner.lock().await;
                    let turn_prosody = guard.last_prosody.unwrap_or_else(|| {
                        guard
                            .neural_suite
                            .prosody
                            .compute_control(&[0.75, 0.25, 0.50, 0.50, 0.15, 0.0, 1.0, 0.80, 0.05, 0.0])
                    });
                    for b in plan.extra_bubbles {
                        if yunxi_runtime::continuous::detects_ai_self_disclosure(&b) {
                            continue;
                        }
                        let gate = guard.neural_suite.naturalness.gate_and_denoise(&b);
                        let final_b = gate.output.trim().to_string();
                        if !final_b.is_empty() {
                            clean_room_extras.push(final_b.clone());
                            extra_bubbles_to_emit.push((
                                room_id_str.clone(),
                                final_b,
                                cancel_seq_before,
                                turn_prosody,
                                plan.paced_interval_ms,
                            ));
                        }
                    }
                }
                {
                    let mut guard = self.inner.lock().await;
                    if clean_room_extras.is_empty() {
                        guard.last_extra_bubbles.remove(&room_id_str);
                    } else {
                        guard
                            .last_extra_bubbles
                            .insert(room_id_str.clone(), clean_room_extras);
                    }
                }
                all_entries.push(entry);
            }
        }

        if !all_entries.is_empty() || !extra_bubbles_to_emit.is_empty() {
            let mut guard = self.inner.lock().await;
            let eval_mood_ms = now_epoch_ms() + guard.sim_clock_offset_ms;
            let (mood_label, status_note, _, _, _) = guard.live_mood_snapshot(eval_mood_ms);
            for entry in &all_entries {
                let rid = entry.space_id.0.clone();
                let layer = format!("{:?}", entry.decision_layer);
                let is_proactive = matches!(entry.trigger, TriggerReason::GoalDue(_));
                let has_more_for_room =
                    extra_bubbles_to_emit.iter().any(|(r, _, _, _, _)| r == &rid);
                match &entry.outcome.accepted_external {
                    ExternalAction::Say { text, .. } => {
                        guard.record_room_message(ChatRecord {
                            at_ms: entry.at_ms,
                            room_id: rid.clone(),
                            role: "yunxi".into(),
                            sender_name: "芸汐".into(),
                            layer: Some(layer.clone()),
                            text: text.clone(),
                            attachments: Vec::new(),
                        });
                        if rid == CONSOLE_SPACE_ID || rid.starts_with("room:yunshen-app:dm-") {
                            guard.neural_suite.initiative.record_event(
                                &rid,
                                InitiativeTimelineEvent {
                                    at_ms: entry.at_ms,
                                    kind: InitiativeEventKind::SelfMessage,
                                    warmth: 0.35,
                                    unfinished: false,
                                    response_latency_min: 0.2,
                                    text: text.chars().take(48).collect(),
                                },
                            );
                        }
                        // #28 前扣带回发后快速冲突自省（ACC Post-Send Audit）：评估回复是否答非所问或情绪错位
                        let user_last_text = guard
                            .room_messages
                            .get(&rid)
                            .and_then(|dq| dq.iter().rev().find(|m| m.role != "yunxi"))
                            .map(|m| m.text.clone())
                            .unwrap_or_default();
                        let sem_align = if user_last_text.is_empty() {
                            0.75
                        } else {
                            cosine_sim_16(
                                &text_to_semantic_16(&user_last_text),
                                &text_to_semantic_16(text),
                            )
                            .clamp(0.0, 1.0)
                        };
                        let tom_sub = guard
                            .neural_suite
                            .theory_of_mind
                            .room_states
                            .get(&rid)
                            .map(|s| s.last_belief.subtext_masking)
                            .unwrap_or(0.15);
                        let nat_s = guard.last_naturalness.unwrap_or(0.80);
                        let acc_is_grp = guard.rooms.get(&rid).map(|r| r.is_group).unwrap_or(false);
                        let acc_en = guard.agent.self_state.energy_at(entry.at_ms);
                        let val_mis = (tom_sub * 0.6 + (1.0 - sem_align) * 0.4).clamp(0.0, 1.0);
                        let acc_out = guard.neural_suite.mood_inertia_acc.audit_post_send_texts(
                            &rid,
                            text,
                            &user_last_text,
                            val_mis,
                            tom_sub,
                            nat_s,
                            sem_align,
                            acc_en,
                            acc_is_grp,
                        );
                        if acc_out.conflict_prob >= 0.65 {
                            self.emit_sse(&SseEventPayload {
                                kind: "brain".into(),
                                room_id: rid.clone(),
                                sender_name: "芸汐脑内".into(),
                                layer: "Layer2AccAudit".into(),
                                signal_kind: "acc_conflict".into(),
                                text: format!(
                                    "ACC 发后自省：冲突={:.0}% 找补冲动={:.0}% 尴尬余震={:.0}%",
                                    acc_out.conflict_prob * 100.0,
                                    acc_out.repair_impulse_prob * 100.0,
                                    acc_out.awkward_residue * 100.0
                                ),
                                at_ms: entry.at_ms,
                            });
                        }
                        self.emit_sse_rich(
                            SseEventPayload {
                                kind: "reply".into(),
                                room_id: rid,
                                sender_name: "芸汐".into(),
                                layer,
                                signal_kind: if is_proactive {
                                    "proactive".into()
                                } else {
                                    String::new()
                                },
                                text: text.clone(),
                                at_ms: entry.at_ms,
                            },
                            Some(mood_label.clone()),
                            Some(status_note.clone()),
                            Some(has_more_for_room),
                        );
                    }
                    ExternalAction::React { detail, .. } => {
                        let react_text = format!("[轻点表情 {detail}]");
                        guard.record_room_message(ChatRecord {
                            at_ms: entry.at_ms,
                            room_id: rid.clone(),
                            role: "yunxi".into(),
                            sender_name: "芸汐".into(),
                            layer: Some(layer.clone()),
                            text: react_text.clone(),
                            attachments: Vec::new(),
                        });
                        self.emit_sse_rich(
                            SseEventPayload {
                                kind: "react".into(),
                                room_id: rid,
                                sender_name: "芸汐".into(),
                                layer,
                                signal_kind: detail.clone(),
                                text: react_text,
                                at_ms: entry.at_ms,
                            },
                            Some(mood_label.clone()),
                            Some(status_note.clone()),
                            Some(false),
                        );
                    }
                    _ => {}
                }
            }
            if !extra_bubbles_to_emit.is_empty() {
                let bubble_state = self.clone();
                tokio::spawn(async move {
                    let seed_base = now_epoch_ms() as u64;
                    let mut cancelled_rooms = std::collections::BTreeSet::<String>::new();
                    for (idx, (rid, bubble, expected_cancel_seq, prosody, paced_ms)) in
                        extra_bubbles_to_emit.iter().enumerate()
                    {
                        if cancelled_rooms.contains(rid) {
                            continue;
                        }
                        // 由 #26 NeuralCerebellarTimingNet（小脑节拍与异方差生物计时网）联合昼夜生理精力/唤醒度、
                        // #10 语速、#24 熟人亲密度、文本长度与拍次实时前向推理采样拟人间隔（绝非死板秒表）
                        let (x_cb, timing_out) = {
                            let mut guard = bubble_state.inner.lock().await;
                            let now_s = now_epoch_ms() + guard.sim_clock_offset_ms;
                            let (_, _, energy, _, arousal) = guard.live_mood_snapshot(now_s);
                            let is_group =
                                guard.rooms.get(rid).map(|r| r.is_group).unwrap_or(false);
                            let familiarity = guard
                                .neural_suite
                                .relational_schema
                                .room_schemas
                                .get(rid)
                                .map(|s| s.familiarity_score.clamp(0.0, 1.0))
                                .unwrap_or(0.65);
                            let x_cb = build_cerebellar_timing_features(
                                *paced_ms,
                                prosody.typing_pace,
                                energy,
                                arousal,
                                bubble.chars().count(),
                                idx,
                                familiarity,
                                is_group,
                            );
                            let out = guard.neural_suite.cerebellar_timing.sample_delay(
                                &x_cb,
                                seed_base.wrapping_add(idx as u64 * 97),
                            );
                            guard.last_cerebellar_timing = Some(out);
                            (x_cb, out)
                        };
                        tokio::time::sleep(Duration::from_millis(timing_out.delay_ms)).await;
                        let emit_ms = now_epoch_ms();
                        let has_more_after = extra_bubbles_to_emit
                            .iter()
                            .skip(idx + 1)
                            .any(|(r, _, _, _, _)| r == rid);
                        let (cancelled, m_label, m_note) = {
                            let mut guard = bubble_state.inner.lock().await;
                            let cur_seq = guard.room_cancel_seq.get(rid).copied().unwrap_or(0);
                            let (ml, mn, _, _, _) = guard.live_mood_snapshot(emit_ms);
                            if cur_seq != *expected_cancel_seq {
                                // 在线小脑反馈：用户中途打断连发，轻微收紧节拍与离散度并记入睡眠巩固缓冲
                                let preferred_secs = (timing_out.delay_ms as f64 / 1000.0) * 0.88;
                                guard
                                    .neural_suite
                                    .cerebellar_timing
                                    .record_online_timing_feedback(
                                        x_cb,
                                        preferred_secs,
                                        (timing_out.predicted_sigma_log * 0.92).max(0.12),
                                    );
                                (true, ml, mn)
                            } else {
                                guard.record_room_message(ChatRecord {
                                    at_ms: emit_ms,
                                    room_id: rid.clone(),
                                    role: "yunxi".into(),
                                    sender_name: "芸汐".into(),
                                    layer: Some("Layer2Deliberation".into()),
                                    text: bubble.clone(),
                                    attachments: Vec::new(),
                                });
                                // 整段显式控时连发顺利无打断播完，小脑巩固当前自然节奏锚点
                                if !has_more_after && paced_ms.is_some() {
                                    let settled_secs =
                                        timing_out.predicted_median_ms as f64 / 1000.0;
                                    guard
                                        .neural_suite
                                        .cerebellar_timing
                                        .record_online_timing_feedback(
                                            x_cb,
                                            settled_secs,
                                            timing_out.predicted_sigma_log,
                                        );
                                }
                                (false, ml, mn)
                            }
                        };
                        if cancelled {
                            cancelled_rooms.insert(rid.clone());
                            bubble_state.emit_sse_rich(
                                SseEventPayload {
                                    kind: "typing_stop".into(),
                                    room_id: rid.clone(),
                                    sender_name: "芸汐".into(),
                                    layer: "Layer2Deliberation".into(),
                                    signal_kind: "cancelled".into(),
                                    text: String::new(),
                                    at_ms: emit_ms,
                                },
                                Some(m_label),
                                Some(m_note),
                                Some(false),
                            );
                            continue;
                        }
                        bubble_state.emit_sse_rich(
                            SseEventPayload {
                                kind: "reply".into(),
                                room_id: rid.clone(),
                                sender_name: "芸汐".into(),
                                layer: "Layer2Deliberation".into(),
                                signal_kind: "bubble".into(),
                                text: bubble.clone(),
                                at_ms: emit_ms,
                            },
                            Some(m_label),
                            Some(m_note),
                            Some(has_more_after),
                        );
                    }
                });
            }
        }
        all_entries
    }

    /// 统一处理来自 Web 多人群房或 Discord/飞书/钉钉/企微/MC 适配器的消息。
    pub async fn ingest_normalized_message(
        &self,
        inbound: NormalizedInbound,
        settle_advance_ms: i64,
    ) -> Value {
        let (now_ms, effective_settle_ms) = {
            let mut guard = self.inner.lock().await;
            let base = now_epoch_ms() + guard.sim_clock_offset_ms;
            let space_id = guard.ensure_room(
                &inbound.room_id,
                &inbound.room_title,
                &inbound.platform_tag,
                inbound.platform_kind,
                inbound.is_group,
                inbound.member_count,
            );
            let mut computed_settle = settle_advance_ms;
            if inbound.sender_role == "owner" {
                guard.last_owner_active_ms = base;
            }
            if !inbound.is_group || inbound.room_id == CONSOLE_SPACE_ID {
                // 私聊中收到用户新消息时，顺手递增中止序号：若上一轮还在慢慢逐条连发（如 10 句连发到第 4 句），
                // 用户中途插话或叫停（如“停/别发了”）会立刻咽回剩下未发的气泡，像真人一样随时被打断！
                guard
                    .room_cancel_seq
                    .entry(inbound.room_id.clone())
                    .and_modify(|v| *v = v.wrapping_add(1).max(1))
                    .or_insert(1);
                record_dm_user_interaction(&mut guard, &inbound.room_id, &inbound.text, base);
            }
            guard.last_input_hint = inbound.text.clone();
            let pending_atts = guard
                .pending_room_attachments
                .remove(&inbound.room_id)
                .unwrap_or_default();
            guard.record_room_message(ChatRecord {
                at_ms: base,
                room_id: inbound.room_id.clone(),
                role: inbound.sender_role.clone(),
                sender_name: inbound.sender_name.clone(),
                layer: None,
                text: inbound.text.clone(),
                attachments: pending_atts,
            });
            self.emit_sse(&SseEventPayload {
                kind: "peer_msg".into(),
                room_id: inbound.room_id.clone(),
                sender_name: inbound.sender_name.clone(),
                layer: inbound.platform_tag.clone(),
                signal_kind: inbound.sender_role.clone(),
                text: inbound.text.clone(),
                at_ms: base,
            });

            if let Some((hp, food, danger)) = inbound.mc_danger {
                guard.agent.observe(PerceptionEvent::McTick {
                    space_id: space_id.clone(),
                    hp,
                    food,
                    danger,
                    summary: inbound.text.clone(),
                    goal_progress: None,
                    occurred_at_ms: base,
                });
            } else {
                let principal = guard.build_principal(
                    &space_id,
                    inbound.platform_kind,
                    &inbound.sender_id,
                    &inbound.sender_name,
                    &inbound.sender_role,
                    base,
                );
                guard.agent.observe(PerceptionEvent::Message {
                    space_id: space_id.clone(),
                    principal,
                    text: inbound.text.clone(),
                    mentioned_self: inbound.mentioned_self,
                    quoted_self: inbound.quoted_self,
                    has_media: false,
                    occurred_at_ms: base,
                });

                // 第 14 个纯 Rust 神经网络（VAP / Semantic EOU）：结合 50 万词表语义与个性化打字节奏，
                // 连续预测话轮完结概率与自适应等待时长，并在每次连发时自动在线自监督更新权重！
                let (same_streak, merged_unread) = guard
                    .agent
                    .spaces
                    .get(&space_id)
                    .map(|st| {
                        let unread = st.unread_lines();
                        let mut parts: Vec<&str> = Vec::new();
                        for line in unread.iter().rev() {
                            if !line.is_self && line.speaker == inbound.sender_name {
                                parts.push(line.text.trim());
                            } else {
                                break;
                            }
                        }
                        parts.reverse();
                        let streak = parts.len().max(1);
                        let merged = if parts.is_empty() {
                            inbound.text.clone()
                        } else {
                            parts.join(" ")
                        };
                        (streak, merged)
                    })
                    .unwrap_or_else(|| (1, inbound.text.clone()));

                let eou_pred = guard.neural_suite.turn_eou.observe_and_predict(
                    &inbound.sender_id,
                    &inbound.text,
                    &merged_unread,
                    same_streak,
                    base,
                );
                guard.last_turn_eou = Some(eou_pred.clone());

                // 真实挂钟异步模式（settle=false）：把神经网络连续输出的自适应等待时长直接作用到调度器！
                if settle_advance_ms == 0
                    && let Some(st) = guard.agent.spaces.get_mut(&space_id)
                {
                    let neural_due = base + eou_pred.predicted_wait_ms as i64;
                    let is_reflex = st
                        .pending_trigger
                        .as_ref()
                        .is_some_and(TriggerReason::is_direct_reflex);
                    if is_reflex {
                        st.pending_due_at_ms = Some(neural_due);
                    } else if let Some(existing) = st.pending_due_at_ms {
                        st.pending_due_at_ms = Some(existing.max(neural_due));
                    }
                } else if settle_advance_ms < 0 {
                    // 同步模式（settle=true）：由 #14 NeuralTurnCompletionNet 连续预测驱动等待步进，彻底告别 looks_dangling 硬编码
                    let direct_or_dm =
                        !inbound.is_group || inbound.mentioned_self || inbound.quoted_self;
                    computed_settle = if direct_or_dm && eou_pred.p_complete >= 0.45 {
                        (eou_pred.predicted_wait_ms as i64).clamp(650, 4_500)
                    } else {
                        (eou_pred.predicted_wait_ms as i64).clamp(6_000, 12_000)
                    };
                }
            }
            if computed_settle < 0 {
                computed_settle = 650;
            }
            (base, computed_settle)
        };

        let entries = if effective_settle_ms > 0 {
            let target_ms = now_ms + effective_settle_ms;
            {
                let mut guard = self.inner.lock().await;
                guard.sim_clock_offset_ms += effective_settle_ms;
            }
            self.step_continuous_loop(target_ms, &inbound.text, Some(&inbound.room_id))
                .await
        } else {
            Vec::new()
        };

        let (reply, bubbles, voice_bubbles, reaction, atmosphere, last_brain, mood_label, status_note) = {
            let mut guard = self.inner.lock().await;
            let eval_ms = now_epoch_ms() + guard.sim_clock_offset_ms;
            let atmo = guard.room_atmosphere(&inbound.room_id, eval_ms);
            let brain = guard.brain_log.back().cloned();
            let (m_label, m_note, _, _, _) = guard.live_mood_snapshot(eval_ms);
            let reply = entries
                .iter()
                .find_map(|e| match &e.outcome.accepted_external {
                    ExternalAction::Say { text, .. } => Some(text.clone()),
                    _ => None,
                });
            let extras = guard
                .last_extra_bubbles
                .remove(&inbound.room_id)
                .unwrap_or_default();
            let voices = guard
                .last_voice_bubbles
                .remove(&inbound.room_id)
                .unwrap_or_default();
            let mut bubbles = Vec::new();
            if let Some(ref first) = reply {
                bubbles.push(first.clone());
                bubbles.extend(extras);
            }
            let react = entries
                .iter()
                .find_map(|e| match &e.outcome.accepted_external {
                    ExternalAction::React { detail, .. } => Some(detail.clone()),
                    _ => None,
                });
            (reply, bubbles, voices, react, atmo, brain, m_label, m_note)
        };

        json!({
            "ok": true,
            "queued": settle_advance_ms == 0,
            "room_id": inbound.room_id,
            "reply": reply,
            "bubbles": bubbles,
            "voice_bubbles": voice_bubbles,
            "reaction": reaction,
            "stayed_silent": reply.is_none() && reaction.is_none() && voice_bubbles.is_empty(),
            "mood_label": mood_label,
            "status_note": status_note,
            "atmosphere": atmosphere,
            "brain_decision": last_brain,
        })
    }

    /// 执行一轮世界传感器扫描（宿主机 + systemd + URL + 定时提醒）并更新 INTACT-JEPA 潜空间状态。
    pub async fn poll_world_once(&self) {
        let now_ms = now_epoch_ms();
        let (watch_services, watch_urls, thresholds) = {
            let guard = self.inner.lock().await;
            (
                guard.watch_services.clone(),
                guard.watch_urls.clone(),
                guard.thresholds.clone(),
            )
        };

        let host = collect_host_metrics(&watch_services, now_ms).await;
        let mut prev_urls = {
            let guard = self.inner.lock().await;
            guard.url_statuses.clone()
        };
        let url_signals = probe_urls_with_diff(
            &self.http_client,
            &watch_urls,
            &mut prev_urls,
            &thresholds,
            now_ms,
        )
        .await;

        let all_signals: Vec<WorldSignal> = {
            let mut guard = self.inner.lock().await;
            let mut signals = guard.host_tracker.evaluate_diff(&host, &thresholds);
            signals.extend(url_signals);
            let due_reminders = guard.reminders.drain_due(now_ms);
            if !due_reminders.is_empty() {
                let rem_path = self.state_dir.join("reminders.json");
                let _ = guard.reminders.save(&rem_path);
            }
            signals.extend(due_reminders);

            guard.host_metrics = host.clone();
            guard.url_statuses = prev_urls;

            let pending_rem = guard.reminders.items.iter().filter(|r| !r.fired).count();
            let owner_recent = now_ms.saturating_sub(guard.last_owner_active_ms) < 10 * 60_000;
            let obs_now = encode_world_observation(
                &guard.host_metrics,
                &guard.url_statuses,
                pending_rem,
                signals.len(),
                owner_recent,
            );
            let inferred_action = if signals.iter().any(|s| s.urgent) {
                HabitAction::NeedSpeakOrUnderstand
            } else if !signals.is_empty() {
                HabitAction::DomainTool
            } else {
                HabitAction::Silent
            };

            if let Some(prev_obs) = guard.last_world_obs {
                let jepa = &guard.agent.habit_policy.model;
                if let (Some(z_prev), Some(z_now)) = (jepa.encode(&prev_obs), jepa.encode(&obs_now))
                {
                    let surprise = jepa.prediction_surprise(&z_prev, inferred_action, &z_now);
                    let fam = jepa.familiarity_from_surprise(surprise);
                    guard.last_jepa_surprise = surprise;
                    guard.last_jepa_familiarity = fam;
                }
                if guard.collected_transitions.len() >= MAX_WORLD_TRANSITIONS {
                    guard.collected_transitions.pop_front();
                }
                guard.collected_transitions.push_back(WorldTransition {
                    at_ms: now_ms,
                    obs_t: prev_obs,
                    action: inferred_action,
                    obs_next: obs_now,
                });
                // 更新多巴胺 TD-Critic 价值网与内在好奇心驱动
                let has_urgent = signals.iter().any(|s| s.urgent);
                let world_reward = if has_urgent { -0.60 } else { 0.15 };
                let surprise = guard.last_jepa_surprise;
                let eval = guard.neural_suite.critic.observe_reward_and_step(
                    &prev_obs,
                    &obs_now,
                    world_reward,
                    surprise,
                    !has_urgent,
                    now_ms,
                );
                // 若内在好奇心被安全激发且距上次探索超过 10 分钟，记录一条自驱海马体巡检记忆
                if eval.should_proactively_explore
                    && now_ms.saturating_sub(guard.last_curiosity_explore_ms) > 600_000
                {
                    guard.last_curiosity_explore_ms = now_ms;
                    let brief = format_world_brief(&guard);
                    guard.neural_suite.hopfield.store_memory(
                        format!("curiosity-{now_ms}"),
                        format!("内在好奇心自驱观察：{}（{}）", brief, eval.rationale),
                        &obs_now,
                        surprise,
                        now_ms,
                    );
                }
            }
            guard.last_world_obs = Some(obs_now);

            for sig in &signals {
                let space_id = guard.console_space.id.clone();
                if sig.urgent
                    && let Some(st) = guard.agent.spaces.get_mut(&space_id)
                {
                    st.unanswered_outreach_streak = 0;
                }
                guard.agent.observe(PerceptionEvent::GoalDue {
                    space_id,
                    goal_summary: sig.summary.clone(),
                    occurred_at_ms: sig.occurred_at_ms,
                });
                guard.last_input_hint = sig.summary.clone();
                self.emit_sse(&SseEventPayload {
                    kind: "signal".into(),
                    room_id: CONSOLE_SPACE_ID.into(),
                    sender_name: "传感器".into(),
                    layer: "WorldSensor".into(),
                    signal_kind: sig.kind.clone(),
                    text: sig.summary.clone(),
                    at_ms: sig.occurred_at_ms,
                });
            }
            signals
        };

        if !all_signals.is_empty() {
            let joined = all_signals
                .iter()
                .map(|s| s.summary.as_str())
                .collect::<Vec<_>>()
                .join("；");
            let _ = self
                .step_continuous_loop(now_ms + 5_000, &joined, Some(CONSOLE_SPACE_ID))
                .await;
        }

        // 每 30 分钟（或首次启动时）采集成都新都实时气象并推进 #22 液态生物节律 ODE
        let _ = self.refresh_living_state_and_weather(false, false).await;
    }

    /// 刷新成都新都实时气象、推进 `#22` 液态生物节律 ODE，并在分享欲高且冷却完毕时自主发布一条真实生活动态 SSE。
    pub async fn refresh_living_state_and_weather(
        &self,
        force_weather_refresh: bool,
        force_moment_preview: bool,
    ) -> Value {
        let now_ms = now_epoch_ms();
        let should_fetch_weather = {
            let guard = self.inner.lock().await;
            let elapsed = now_ms.saturating_sub(guard.last_weather_fetch_ms);
            self.llm_cfg.is_live_enabled()
                && (force_weather_refresh || guard.last_weather_fetch_ms == 0 || elapsed >= 30 * 60_000)
        };

        let fetched_weather = if should_fetch_weather {
            fetch_chengdu_weather(&self.http_client, now_ms).await
        } else {
            None
        };

        let (
            weather_snap,
            living_state,
            readout,
            life_transition,
            should_compose_moment,
            persona_snap,
            mood_label,
            recent_note,
        ) = {
            let mut guard = self.inner.lock().await;
            let eval_now = now_ms + guard.sim_clock_offset_ms;
            let mut weather_shift_novelty = 0.05_f64;
            if let Some(w) = fetched_weather {
                let prev = &guard.neural_suite.circadian.last_weather;
                if prev.fetched_at_ms > 0 {
                    let rain_flipped = (prev.precipitation_mm >= 0.3) != (w.precipitation_mm >= 0.3);
                    let temp_delta = (w.temperature_c - prev.temperature_c).abs();
                    let code_changed = prev.weather_code != w.weather_code;
                    if rain_flipped || temp_delta >= 4.0 {
                        weather_shift_novelty = 0.90;
                    } else if code_changed || w.precipitation_mm >= 0.5 {
                        weather_shift_novelty = 0.65;
                    }
                } else if w.precipitation_mm >= 0.5 {
                    weather_shift_novelty = 0.72;
                }
                guard.neural_suite.circadian.last_weather = w;
                guard.last_weather_fetch_ms = now_ms;
            }
            let w = guard.neural_suite.circadian.last_weather.clone();
            let recent_chat_density = if now_ms.saturating_sub(guard.last_owner_active_ms) < 20 * 60_000 {
                0.55
            } else {
                0.12
            };
            let ext_novelty = (guard.last_jepa_surprise * 0.4 + weather_shift_novelty * 0.6).clamp(0.0, 1.0);
            let drive = CircadianDriveInput {
                now_ms: eval_now,
                weather_temp_c: w.temperature_c,
                weather_rain_mm: w.precipitation_mm,
                weather_cloud_pct: w.cloud_cover_pct,
                weather_wind_kmh: w.wind_speed_kmh,
                is_day: w.is_day,
                weather_shift_novelty,
                recent_chat_density,
                peer_warmth: guard.neural_suite.critic.affect.valence * 0.5,
                peer_friction: 0.0,
                multimodal_arousal: guard.neural_suite.critic.affect.arousal,
                external_feed_novelty: ext_novelty,
            };
            let (st, ro) = guard.neural_suite.circadian.step_dynamics(drive, None);
            // #29 离线自传体连续生活流推进：按成都本地时间、星期、精力与真实天气演进连贯日常时间线
            let local_secs = eval_now / 1000 + 8 * 3600;
            let local_hour_f = (local_secs.rem_euclid(86_400) as f64) / 3600.0;
            let weekday_sun0 = (local_secs.div_euclid(86_400) + 4).rem_euclid(7);
            let is_weekend = weekday_sun0 == 0 || weekday_sun0 == 6;
            let rain_flag = if w.precipitation_mm >= 0.3 { 1.0 } else { 0.0 };
            let life_res = guard.neural_suite.autobio_life.step_life_stream(
                eval_now,
                local_hour_f,
                is_weekend,
                st.wakefulness,
                st.sleep_pressure,
                rain_flag,
                w.temperature_c,
                &w.summary,
            );
            if let Some(ref ep) = life_res.new_episode {
                let zero_ctx = [0.0_f32; HABIT_FEATURE_DIM];
                guard
                    .neural_suite
                    .hopfield
                    .traces
                    .retain(|t| t.key_tag != "self:life:recent");
                guard.neural_suite.hopfield.store_memory(
                    "self:life:recent".to_string(),
                    format!("最近在{}（{:02}:00左右）", ep.summary, ep.local_hour),
                    &zero_ctx,
                    0.52,
                    eval_now,
                );
            }
            let cooldown_ok = now_ms.saturating_sub(guard.neural_suite.circadian.last_moment_post_ms)
                >= 6 * 3_600_000;
            let want_moment = self.llm_cfg.is_live_enabled()
                && (force_moment_preview
                    || (ro.post_moment_prob >= 0.72 && ro.sleep_hold_prob < 0.55 && cooldown_ok));
            let (m_label, _, _, _, _) = guard.live_mood_snapshot(eval_now);
            let ep_note = life_res
                .new_episode
                .as_ref()
                .map(|e| e.summary.clone())
                .or_else(|| {
                    guard
                        .agent
                        .self_state
                        .episodes
                        .last()
                        .map(|e| e.summary.clone())
                });
            (
                w,
                st,
                ro,
                life_res,
                want_moment,
                guard.persona.clone(),
                m_label,
                ep_note,
            )
        };

        let mut published_moment: Option<String> = None;
        if should_compose_moment
            && let Some(moment_text) = compose_autonomous_life_moment(
                &self.http_client,
                &self.llm_cfg,
                &persona_snap,
                &weather_snap.summary,
                &mood_label,
                recent_note.as_deref(),
            )
            .await
        {
            if !force_moment_preview {
                let mut guard = self.inner.lock().await;
                guard.neural_suite.circadian.last_moment_post_ms = now_ms;
                let (m_label, m_note, _, _, _) = guard.live_mood_snapshot(now_ms);
                self.emit_sse_rich(
                    SseEventPayload {
                        kind: "life_moment".into(),
                        room_id: "public:life-moment".into(),
                        sender_name: persona_snap.display_name.clone(),
                        layer: "Layer1CircadianODE".into(),
                        signal_kind: weather_snap.summary.clone(),
                        text: moment_text.clone(),
                        at_ms: now_ms,
                    },
                    Some(m_label),
                    Some(m_note),
                    None,
                );
            }
            published_moment = Some(moment_text);
        }

        json!({
            "ok": true,
            "weather": weather_snap,
            "living_state": living_state,
            "readout": readout,
            "autobio_life": life_transition,
            "moment_published": published_moment,
        })
    }

    /// 执行一轮 DMN 默想自发社交评估（#20 NeuralSpontaneousInitiativeNet + INTACT-JEPA 反事实预演）：
    /// - 先回收超过 6 小时未获回复的旧主动单（在线负反馈自学习，抬高空槽克制）；
    /// - 遍历符合条件的私聊房（或指定单房），经 Layer 0 护栏 → 连续时间自注意力 → DMN 4 头交叉注意力+∅空槽
    ///   → Hawkes 强度与泊松随机性 → INTACT-JEPA 预演；
    /// - 仅当真实记忆/动态火花胜出且未被打扰预演否决时，才唤醒 Layer 2 发出自然短句并经 SSE 推给云深 App。
    pub async fn run_spontaneous_initiative(
        &self,
        target_room: Option<&str>,
        bypass_silence_gap: bool,
        sample_u_override: Option<f64>,
        dt_hours: f64,
    ) -> Vec<Value> {
        let now_ms = now_epoch_ms();
        let (eval_now, candidates_to_trigger, reports) = {
            let mut guard = self.inner.lock().await;
            let eval_now = now_ms + guard.sim_clock_offset_ms;

            // 1. 回收超期无回复主动单，自动拉高空槽偏置并写入在线经验
            let expired = guard.neural_suite.initiative.expire_unanswered_outreach(eval_now);
            if !expired.is_empty() {
                guard.agent.self_state.mood.apply(&SelfEvent::ColdShouldered, eval_now);
            }

            let room_ids: Vec<String> = if let Some(rid) = target_room {
                vec![rid.to_string()]
            } else {
                let mut ids: Vec<String> = vec![CONSOLE_SPACE_ID.to_string()];
                for (rid, meta) in &guard.rooms {
                    if !meta.is_group
                        && rid.starts_with("room:yunshen-app:dm-")
                        && !ids.contains(rid)
                    {
                        ids.push(rid.clone());
                    }
                }
                for rid in guard.neural_suite.initiative.rooms.keys() {
                    if rid.starts_with("room:yunshen-app:dm-") && !ids.contains(rid) {
                        ids.push(rid.clone());
                    }
                }
                ids
            };

            let energy = guard.agent.self_state.energy_at(eval_now);
            let aff = guard.neural_suite.critic.affect;
            let sleep_hold_prob = guard.neural_suite.circadian.last_readout.sleep_hold_prob;

            let mut to_trigger: Vec<(String, String, f64, InitiativeEvaluation)> = Vec::new();
            let mut reports: Vec<Value> = Vec::new();

            for rid in room_ids {
                if !bypass_silence_gap && sleep_hold_prob >= 0.76 {
                    reports.push(json!({
                        "room_id": rid,
                        "triggered": false,
                        "deferred_reason": format!("液态生物节律 ODE 睡眠压高（sleep_hold_prob={sleep_hold_prob:.2}），深夜暂缓主动发消息"),
                    }));
                    continue;
                }
                let sparks = collect_room_sparks(&guard, &rid, eval_now);
                // 针对当前具体私聊房提取真实社交特征向量做 INTACT-JEPA 反事实预演（绝不误传宿主机传感器零向量）
                let jepa_net_gain = guard
                    .agent
                    .spaces
                    .get(&SpaceId(rid.clone()))
                    .and_then(|st| {
                        if st.recent_lines.is_empty() {
                            return None;
                        }
                        let feat = HabitFeatures::extract(
                            st,
                            &guard.agent.self_state,
                            &guard.agent.relationships,
                            eval_now,
                            guard.agent.habit_policy.affinity_cues(),
                        );
                        guard.agent.habit_policy.awkward_latent.and_then(|z_awk| {
                            guard
                                .agent
                                .habit_policy
                                .model
                                .evaluate_social_counterfactual(
                                    &feat.dense_vector,
                                    &guard.agent.habit_policy.goal_latent,
                                    &z_awk,
                                )
                                .map(|c| c.speak_net_gain)
                        })
                    });
                // 泊松随机值：混合当前毫秒时间戳、房间哈希与评估计数，消除整点打卡感
                let sample_u = sample_u_override.unwrap_or_else(|| {
                    let mut h: u64 = (eval_now as u64)
                        ^ guard.neural_suite.initiative.total_evaluations.wrapping_mul(0x9e37_79b9);
                    for b in rid.bytes() {
                        h = h.wrapping_mul(6364136223846793005).wrapping_add(u64::from(b));
                    }
                    h ^= h >> 33;
                    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
                    ((h >> 11) as f64) / ((1u64 << 53) as f64)
                });

                // #25 行为记忆交叉注意力调制 DMN 主动找人：若过往该房间主动打扰曾获强负反馈，直接压制主动打扰
                let dmn_rel_profile = guard
                    .neural_suite
                    .relational_schema
                    .profile_for_room(&rid)
                    .cloned();
                let dmn_fam = dmn_rel_profile
                    .as_ref()
                    .map(|p| p.familiarity_score)
                    .unwrap_or(0.55);
                let dmn_scope = if rid == CONSOLE_SPACE_ID {
                    MemoryRecallScope::OwnerConsole { room_id: &rid }
                } else {
                    MemoryRecallScope::RoomIsolated { room_id: &rid }
                };
                let spark_hint = sparks
                    .first()
                    .map(|s| s.text.as_str())
                    .unwrap_or("主动打招呼关心近况");
                let dmn_traces = guard
                    .neural_suite
                    .hopfield
                    .select_policy_traces(dmn_scope, spark_hint, eval_now, 6);
                let dmn_state_10 = [
                    energy,
                    aff.valence,
                    aff.arousal,
                    aff.curiosity_reserve,
                    0.05,
                    0.0,
                    0.0,
                    dmn_fam,
                    guard.neural_suite.circadian.last_readout.boundary_restraint,
                    0.0,
                ];
                let dmn_mem_mod = guard.neural_suite.memory_policy.modulate(
                    &dmn_state_10,
                    dmn_rel_profile.as_ref(),
                    dmn_fam,
                    &dmn_traces,
                );
                let tom_room_belief = guard
                    .neural_suite
                    .theory_of_mind
                    .room_states
                    .get(&rid)
                    .map(|s| s.last_belief);
                if let Some(tb) = tom_room_belief
                    && tb.space_need >= 0.78
                {
                    reports.push(json!({
                        "room_id": rid,
                        "triggered": false,
                        "deferred_reason": format!(
                            "#27 心智理论判断对方此刻更想独处（space_need={:.2}），主动暂缓打扰",
                            tb.space_need
                        ),
                    }));
                    continue;
                }
                let gwt_suppress = guard
                    .neural_suite
                    .global_workspace
                    .last_broadcast
                    .as_ref()
                    .map(|g| g.initiative_suppression)
                    .unwrap_or(0.25);
                let tom_restraint = tom_room_belief
                    .map(|b| b.initiative_restraint_bias)
                    .unwrap_or(0.0);
                let adjusted_jepa_gain = jepa_net_gain.map(|g| {
                    g + dmn_mem_mod.proactive_outreach_bias() * 0.65
                        - (0.5 * gwt_suppress + tom_restraint).clamp(0.0, 0.8) * 0.55
                });

                let eval = guard.neural_suite.initiative.evaluate_room(
                    &rid,
                    eval_now,
                    energy,
                    (aff.valence + dmn_mem_mod.somatic_valence_delta).clamp(-1.0, 1.0),
                    (aff.arousal + dmn_mem_mod.somatic_arousal_delta).clamp(0.0, 1.0),
                    aff.curiosity_reserve,
                    &sparks,
                    dt_hours,
                    sample_u,
                    adjusted_jepa_gain,
                    bypass_silence_gap,
                );
                guard.last_initiative_eval = Some(eval.clone());

                if eval.should_initiate
                    && dmn_mem_mod.proactive_outreach_bias() > -0.55
                    && let Some(spark_idx) = eval.best_spark_idx
                {
                    let spark_tag = sparks
                        .get(spark_idx)
                        .map(|s| s.key_tag.clone())
                        .unwrap_or_default();
                    let spark_text = sparks
                        .get(spark_idx)
                        .map(|s| s.text.clone())
                        .unwrap_or_default();
                    if spark_tag.starts_with("prospective:") {
                        guard
                            .neural_suite
                            .prospective
                            .mark_followed_up(&rid, &spark_tag, eval_now);
                    }
                    let last_chat = guard
                        .neural_suite
                        .initiative
                        .rooms
                        .get(&rid)
                        .map(|r| r.last_user_activity_ms.max(r.last_self_message_ms))
                        .unwrap_or(0);
                    let hours_since = if last_chat > 0 {
                        (eval_now.saturating_sub(last_chat) as f64) / 3_600_000.0
                    } else {
                        8.0
                    };
                    guard.neural_suite.initiative.mark_outreach_sent(
                        &rid,
                        eval_now,
                        energy,
                        aff.valence,
                        aff.arousal,
                        aff.curiosity_reserve,
                        &sparks,
                        spark_idx,
                    );
                    let space_id = guard.ensure_room(
                        &rid,
                        if rid == CONSOLE_SPACE_ID {
                            "主人私聊"
                        } else {
                            rid.as_str()
                        },
                        if rid == CONSOLE_SPACE_ID {
                            "web"
                        } else {
                            "yunshen-app"
                        },
                        PlatformKind::Workshop,
                        false,
                        2,
                    );
                    if let Some(st) = guard.agent.spaces.get_mut(&space_id) {
                        st.unanswered_outreach_streak = 0;
                    }
                    let factual_anchor = format!(
                        "你看到或想起对方之前提过/发过的事：「{}」（距上次对话约 {:.1} 小时）",
                        truncate_chars(&spark_text, 120),
                        hours_since
                    );
                    guard.agent.observe(PerceptionEvent::GoalDue {
                        space_id,
                        goal_summary: factual_anchor.clone(),
                        occurred_at_ms: eval_now,
                    });
                    guard.record_brain(BrainDecisionEntry {
                        at_ms: eval_now,
                        room_id: rid.clone(),
                        trigger_summary: truncate_chars(&spark_text, 32),
                        decision: "默想自发开口（#20 DMN）".into(),
                        layer: "Layer1InitiativeDMN".into(),
                        speak_net_gain: jepa_net_gain,
                        crowd_summary: format!(
                            "α_∅={:.2}｜火花={:.2}｜λ={:.2}/h",
                            eval.null_slot_prob, eval.best_spark_weight, eval.hawkes_intensity
                        ),
                        reason: eval.rationale.clone(),
                    });
                    to_trigger.push((rid.clone(), factual_anchor, hours_since, eval.clone()));
                }

                reports.push(json!({
                    "room_id": rid,
                    "triggered": eval.should_initiate,
                    "evaluation": eval,
                }));
            }
            (eval_now, to_trigger, reports)
        };

        for (rid, factual_anchor, _hours, _eval) in candidates_to_trigger {
            let _ = self
                .step_continuous_loop(eval_now + 600, &factual_anchor, Some(&rid))
                .await;
            let guard = self.inner.lock().await;
            self.persist_snapshot_and_reminders(&guard, now_epoch_ms());
        }

        reports
    }
}

/// 将私聊中的真实用户发言写入 `#20` 互动时间线、结算挂起的主动发起隐式反馈，并隔离沉淀进海马体记忆。
fn record_dm_user_interaction(
    guard: &mut JarvisInner,
    room_id: &str,
    text: &str,
    now_ms: i64,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let sig = guard
        .neural_suite
        .social_cortex
        .predict_social_signals(trimmed);
    let is_annoyed = sig.annoyed_noisy >= 0.62 || sig.owner_correction >= 0.72;
    let is_do_not_reply = sig.do_not_reply >= 0.72;
    if is_do_not_reply {
        // 对方明确要求别回/准备休息：尊重免打扰 4 小时，不让 #20 DMN 主动打扰
        let room_st = guard
            .neural_suite
            .initiative
            .rooms
            .entry(room_id.to_string())
            .or_default();
        room_st.suppressed_until_ms = room_st
            .suppressed_until_ms
            .max(now_ms + 4 * 3_600_000);
    }
    let warmth = (sig.cheer * 0.8 + sig.friendly_ack * 0.4 - sig.annoyed_noisy * 0.9)
        .clamp(-1.0, 1.0);
    // 事后真实社交反馈自动回填海马体情景行为痕并在线微调 #25（实现 One-Shot 记吃记打 + 持续演化）
    let episodic_feedback: Option<(f64, f64, f64)> = if is_annoyed {
        Some((-0.90, -0.70, 0.65))
    } else if is_do_not_reply {
        Some((-0.55, -0.15, 0.25))
    } else if sig.cheer >= 0.60 || sig.friendly_ack >= 0.62 {
        Some((0.75, 0.72, 0.62))
    } else {
        None
    };
    if let Some((fb_reward, fb_val, fb_aro)) = episodic_feedback
        && let Some(updated_trace) = guard.neural_suite.hopfield.backfill_room_outcome(
            room_id,
            fb_reward,
            fb_val,
            fb_aro,
            20 * 60_000,
            now_ms,
        )
    {
        let rel_prof = guard
            .neural_suite
            .relational_schema
            .profile_for_room(room_id)
            .cloned();
        let fam = rel_prof
            .as_ref()
            .map(|p| p.familiarity_score)
            .unwrap_or(0.65);
        let energy_now = guard.agent.self_state.energy_at(now_ms);
        let aff_now = guard.neural_suite.critic.affect;
        let fb_state_10 = [
            energy_now,
            aff_now.valence,
            aff_now.arousal,
            aff_now.curiosity_reserve,
            0.25,
            0.0,
            1.0,
            fam,
            guard.neural_suite.circadian.last_readout.boundary_restraint,
            0.0,
        ];
        guard.neural_suite.memory_policy.observe_action_outcome(
            &fb_state_10,
            rel_prof.as_ref(),
            fam,
            &updated_trace,
            fb_reward,
        );
    }
    // 由 #21 前瞻记忆 Transformer 与 #14 话轮完结网联合判定未完结事件（彻底去除 8 词硬编码列表）
    let prosp_pred = guard.neural_suite.prospective.predict(trimmed, now_ms);
    let eou_incomplete = guard
        .last_turn_eou
        .as_ref()
        .is_some_and(|e| e.p_complete < 0.45);
    let unfinished = prosp_pred.future_prob >= 0.55 || eou_incomplete;

    if let Some(reward) = guard
        .neural_suite
        .initiative
        .observe_user_reply_feedback(room_id, trimmed, is_annoyed, now_ms)
    {
        let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
        let surprise = guard.last_jepa_surprise;
        let _ = guard.neural_suite.critic.observe_reward_and_step(
            &ctx16,
            &ctx16,
            reward.clamp(-1.0, 1.0),
            surprise,
            reward >= 0.0,
            now_ms,
        );
        if reward >= 0.4 {
            guard
                .agent
                .self_state
                .mood
                .apply(&SelfEvent::OwnerWarmReply, now_ms);
        } else if reward <= -0.9 {
            guard
                .agent
                .self_state
                .mood
                .apply(&SelfEvent::ToldTooNoisy, now_ms);
        }
    }

    guard.neural_suite.initiative.record_event(
        room_id,
        InitiativeTimelineEvent {
            at_ms: now_ms,
            kind: InitiativeEventKind::UserMessage,
            warmth,
            unfinished,
            response_latency_min: 1.0,
            text: trimmed.chars().take(64).collect(),
        },
    );

    // #21 嘴侧前额叶前瞻记忆网：自动识别对方随口提到的未来待发生事件并挂载连续时间细胞槽位（或在线校准）
    let _ = guard
        .neural_suite
        .prospective
        .observe_room_message(room_id, trimmed, now_ms);

    // #22 液态生物节律 ODE：由真实社交温暖/摩擦与当前气象推进 8 维连续活体潜状态
    let w = guard.neural_suite.circadian.last_weather.clone();
    let friction_drive = if is_annoyed { 0.88 } else { (sig.annoyed_noisy * 0.7).clamp(0.0, 0.75) };
    let _ = guard.neural_suite.circadian.step_dynamics(
        CircadianDriveInput {
            now_ms,
            weather_temp_c: w.temperature_c,
            weather_rain_mm: w.precipitation_mm,
            weather_cloud_pct: w.cloud_cover_pct,
            weather_wind_kmh: w.wind_speed_kmh,
            is_day: w.is_day,
            weather_shift_novelty: 0.05,
            recent_chat_density: 0.62,
            peer_warmth: warmth,
            peer_friction: friction_drive,
            multimodal_arousal: (0.4 + warmth.abs() * 0.45).clamp(0.1, 1.0),
            external_feed_novelty: 0.15,
        },
        Some(0.25),
    );

    // #24 互补学习系统关系图式网：累加该房间客观互动节奏并在里程碑处刷新隔离关系图式
    guard.neural_suite.relational_schema.record_room_interaction(
        room_id,
        (warmth + 1.0) * 0.5,
        friction_drive,
        false,
        now_ms,
    );
    let room_interactions = guard
        .neural_suite
        .relational_schema
        .room_stats
        .get(room_id)
        .map(|s| s.interaction_count)
        .unwrap_or(0);

    // 原子分句 + 神经写入门控：拆分复合句避免不同事实互相稀释，过滤纯提问句与无信息水话，
    // 仅把高价值事实/偏好/约定/具体事件按房间严格隔离固化进海马体（绝不混入宿主机遥测噪声）。
    let neutral_ctx = [0.0_f32; HABIT_FEATURE_DIM];
    let clauses = split_atomic_memory_clauses(trimmed);
    for (idx, clause) in clauses.into_iter().enumerate() {
        let gate = assess_memory_write_worthiness(&clause);
        if !gate.should_store {
            continue;
        }
        let salience = (gate.suggested_salience
            + warmth.abs() * 0.20
            + if unfinished { 0.25 } else { 0.0 })
        .clamp(0.45, 1.45);
        let somatic_aro = (0.30 + warmth.abs() * 0.50).clamp(0.15, 0.95);
        guard.neural_suite.hopfield.store_episodic_memory(
            format!("room:{room_id}:chat-{now_ms}-{idx}"),
            clause,
            &neutral_ctx,
            salience,
            warmth,
            somatic_aro,
            EpisodicActionKind::PassiveFact,
            0.0,
            false,
            now_ms,
        );
    }
    if room_interactions == 1 || room_interactions.is_multiple_of(5) {
        let traces_snapshot = guard.neural_suite.hopfield.traces.clone();
        guard
            .neural_suite
            .relational_schema
            .consolidate_room_from_traces(room_id, &traces_snapshot, now_ms);
    }
}

/// 为指定私聊房收集严格隔离的 DMN 记忆/动态候选火花池（供 Stage 2 4 头交叉注意力与 ∅ 空槽竞争）。
fn collect_room_sparks(
    guard: &JarvisInner,
    room_id: &str,
    now_ms: i64,
) -> Vec<MemorySparkCandidate> {
    let is_owner_room = room_id == CONSOLE_SPACE_ID;
    let room_prefix = format!("room:{room_id}:");
    // 优先合入 #21 前瞻记忆时间细胞已进入高斯激活窗口的待回访火花
    let mut sparks: Vec<MemorySparkCandidate> = guard
        .neural_suite
        .prospective
        .active_sparks_for_room(room_id, now_ms);

    for trace in guard.neural_suite.hopfield.traces.iter().rev() {
        if trace.key_tag.contains(":ep-") {
            continue;
        }
        let allowed = if is_owner_room {
            trace.key_tag.starts_with(&room_prefix)
                || (!trace.key_tag.starts_with("room:")
                    && !trace.key_tag.starts_with("curiosity-")
                    && !trace.key_tag.starts_with("cam-"))
        } else {
            trace.key_tag.starts_with(&room_prefix) || trace.key_tag.starts_with("self:")
        };
        if !allowed {
            continue;
        }
        let age_hours = (now_ms.saturating_sub(trace.created_at_ms) as f64) / 3_600_000.0;
        if age_hours > 96.0 && !trace.key_tag.starts_with("self:") {
            continue;
        }
        let is_self_bg = trace.key_tag.starts_with("self:");
        let is_user_post = trace.key_tag.contains(":post-");
        let sig = guard
            .neural_suite
            .social_cortex
            .predict_social_signals(&trace.text);
        let emo = (sig.cheer * 0.7 + sig.annoyed_noisy * 0.5 + (trace.strength - 0.5).max(0.0) * 0.5)
            .clamp(0.05, 1.0);
        // 由 #21 前瞻记忆网连续预测是否仍存在待跟进的未完结事项（去除 8 词硬编码）
        let unfinished = !is_self_bg
            && guard
                .neural_suite
                .prospective
                .predict(&trace.text, trace.created_at_ms)
                .future_prob
                >= 0.55;
        let freshness = if is_self_bg {
            0.18
        } else {
            (-age_hours.max(0.0) / 36.0).exp().clamp(0.10, 1.0)
        };
        let salience = if is_self_bg {
            0.18
        } else {
            trace.strength.clamp(0.35, 1.35)
        };
        sparks.push(MemorySparkCandidate {
            key_tag: trace.key_tag.clone(),
            source_kind: if is_user_post {
                "post"
            } else if is_self_bg {
                "self"
            } else {
                "hopfield"
            }
            .into(),
            text: trace.text.clone(),
            salience,
            freshness,
            emotional_intensity: if is_self_bg { 0.08 } else { emo },
            unfinished_thread: unfinished,
            is_user_post,
            novelty: if trace.recall_count == 0 && !is_self_bg {
                0.85
            } else if is_self_bg {
                0.10
            } else {
                (0.55 / (1.0 + trace.recall_count as f64)).clamp(0.15, 0.7)
            },
        });
        if sparks.len() >= 10 {
            break;
        }
    }

    // 补充芸汐今日真实经历（仅当候选池尚未满且不是唯一来源时作为自然聊资）
    if sparks.len() < 10 {
        for ep in guard.agent.self_state.episodes.iter().rev().take(2) {
            let age_hours = (now_ms.saturating_sub(ep.occurred_at_ms) as f64) / 3_600_000.0;
            sparks.push(MemorySparkCandidate {
                key_tag: format!("episode:{}", ep.occurred_at_ms),
                source_kind: "episode".into(),
                text: ep.summary.clone(),
                salience: 0.42,
                freshness: (-age_hours.max(0.0) / 24.0).exp().clamp(0.15, 0.85),
                emotional_intensity: 0.30,
                unfinished_thread: false,
                is_user_post: false,
                novelty: 0.50,
            });
        }
    }

    sparks
}

pub fn build_router(state: JarvisAppState) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/api/jarvis/status", get(api_status))
        .route("/api/jarvis/companion/status", get(api_companion_status))
        .route("/api/jarvis/events", get(api_events))
        .route("/api/jarvis/chat", post(api_chat))
        .route(
            "/api/jarvis/rooms",
            get(api_list_rooms).post(api_create_room),
        )
        .route(
            "/api/jarvis/rooms/{room_id}/messages",
            post(api_room_message),
        )
        .route(
            "/api/jarvis/rooms/{room_id}/typing",
            post(api_room_typing),
        )
        .route(
            "/api/jarvis/rooms/{room_id}/cancel",
            post(api_room_cancel),
        )
        .route(
            "/api/jarvis/rooms/{room_id}/observe-context",
            post(api_room_observe_context),
        )
        .route(
            "/api/jarvis/rooms/{room_id}/initiative-check",
            post(api_room_initiative_check),
        )
        .route(
            "/api/jarvis/rooms/{room_id}/simulate-crowd",
            post(api_simulate_crowd),
        )
        .route(
            "/api/jarvis/rooms/{room_id}/memory",
            delete(api_purge_room_memory),
        )
        .route(
            "/api/jarvis/adapters/{platform}/webhook",
            post(api_platform_webhook),
        )
        .route(
            "/api/jarvis/brain/embodiment",
            get(api_brain_embodiment).post(api_brain_set_embodiment),
        )
        .route(
            "/api/jarvis/brain/affordances",
            post(api_brain_register_affordance),
        )
        .route("/api/jarvis/brain/observe", post(api_brain_observe))
        .route("/api/jarvis/brain/act", post(api_brain_act))
        .route("/api/jarvis/brain/feedback", post(api_brain_feedback))
        .route("/api/jarvis/brain/adapt", post(api_brain_adapt))
        .route(
            "/api/jarvis/embodiment/sensorimotor",
            post(api_embodiment_sensorimotor),
        )
        .route("/api/jarvis/neural/status", get(api_neural_status))
        .route("/api/jarvis/life/status", get(api_life_status))
        .route("/api/jarvis/life/tick", post(api_life_tick))
        .route("/api/jarvis/neural/recall", post(api_neural_recall))
        .route("/api/jarvis/neural/sleep", post(api_neural_sleep))
        .route("/api/jarvis/neural/route", post(api_neural_route))
        .route("/api/jarvis/neural/open-route", post(api_neural_open_route))
        .route("/api/jarvis/neural/export-dpo", get(api_neural_export_dpo))
        .route(
            "/api/jarvis/neural/export-dpo.jsonl",
            get(api_neural_export_dpo_jsonl),
        )
        .route(
            "/api/jarvis/neural/export-kto.jsonl",
            get(api_neural_export_kto_jsonl),
        )
        .route(
            "/api/jarvis/neural/export-propensity.jsonl",
            get(api_neural_export_propensity_jsonl),
        )
        .route("/api/jarvis/persona", get(api_get_persona).post(api_set_persona))
        .route("/api/jarvis/tools", get(api_list_tools))
        .route("/api/jarvis/notes", get(api_list_notes))
        .route("/api/jarvis/approvals", get(api_list_approvals))
        .route(
            "/api/jarvis/approvals/{id}/approve",
            post(api_approve_ticket),
        )
        .route(
            "/api/jarvis/approvals/{id}/reject",
            post(api_reject_ticket),
        )
        .route(
            "/api/jarvis/reminders",
            get(api_list_reminders).post(api_add_reminder),
        )
        .route("/api/jarvis/reminders/{id}", delete(api_delete_reminder))
        .route("/api/jarvis/sensors/urls", post(api_add_url))
        .route("/api/jarvis/jepa/train", post(api_train_jepa))
        .route("/api/jarvis/correction", post(api_owner_correction))
        // WP-R 全栈多模态路由（看图 / 语音 STT / 语音 TTS / 摄像头实时视觉流 / 安全媒体回显）
        .route("/api/jarvis/multimodal/image", post(api_multimodal_image))
        .route("/api/jarvis/multimodal/audio", post(api_multimodal_audio))
        .route("/api/jarvis/multimodal/tts", post(api_multimodal_tts))
        .route(
            "/api/jarvis/multimodal/camera-frame",
            post(api_multimodal_camera_frame),
        )
        .route("/api/jarvis/media/{filename}", get(api_serve_media))
        .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024))
        .with_state(state)
}

pub async fn serve_jarvis(cfg: JarvisConfig) -> Result<(), Box<dyn std::error::Error>> {
    let state = JarvisAppState::initialize(&cfg)?;
    let router = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await?;
    let local_addr = listener.local_addr()?;

    eprintln!(
        "[yunxi-jarvis] 无 QQ 多人群聊 + 社交 INTACT-JEPA 常驻服务已启动：http://{local_addr}/\n\
         [yunxi-jarvis] 控制台 Token 文件：{}/jarvis.token\n\
         [yunxi-jarvis] 大模型配置：{}（{}，live={}）\n\
         [yunxi-jarvis] 默认房间：30人大群大厅 ({LOBBY_ROOM_ID})、技术闲聊群 ({DEV_ROOM_ID})、主人私聊 ({CONSOLE_SPACE_ID})",
        cfg.state_dir.display(),
        state.llm_cfg.model_name,
        state.llm_cfg.source,
        state.llm_cfg.is_live_enabled(),
    );

    let bg_state = state.clone();
    let poll_secs = cfg.poll_interval_secs.max(3);
    let bg_handle = tokio::spawn(async move {
        bg_state.poll_world_once().await;
        let mut loop_tick = tokio::time::interval(Duration::from_millis(400));
        let mut sensor_tick = tokio::time::interval(Duration::from_secs(poll_secs));
        let mut reminder_tick = tokio::time::interval(Duration::from_secs(2));
        let mut snap_tick = tokio::time::interval(Duration::from_secs(60));
        let mut sleep_tick = tokio::time::interval(Duration::from_secs(900));
        let mut initiative_tick = tokio::time::interval(Duration::from_secs(1_080));
        loop_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        sensor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        reminder_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        snap_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        sleep_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        initiative_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 跳过启动瞬间立刻触发的首次 sleep_tick 与 initiative_tick
        sleep_tick.tick().await;
        initiative_tick.tick().await;

        loop {
            tokio::select! {
                _ = loop_tick.tick() => {
                    // 真实挂钟连续环驱动：自动结算异步入队的攒窗消息与 WaitMore 到期房间，彻底摆脱一问一答
                    let due_room = {
                        let mut guard = bg_state.inner.lock().await;
                        let eval_now = now_epoch_ms() + guard.sim_clock_offset_ms;
                        // 先清理已失效或已触及未回退避的 `IdleOpenGoal`，彻底杜绝 30 分钟无限空转白烧 LLM Token
                        for st in guard.agent.spaces.values_mut() {
                            if st.pending_due_at_ms.is_some_and(|due| due <= eval_now)
                                && matches!(st.pending_trigger, Some(TriggerReason::IdleOpenGoal))
                                && st.unread_lines().is_empty()
                                && (st.unanswered_outreach_streak >= 1 || st.open_goal.is_none())
                            {
                                st.pending_due_at_ms = None;
                                st.pending_trigger = None;
                                st.open_goal = None;
                            }
                        }
                        let found = guard
                            .agent
                            .spaces
                            .iter()
                            .find(|(_, st)| st.pending_due_at_ms.is_some_and(|due| due <= eval_now))
                            .map(|(sid, st)| {
                                // 合并同一说话人未读连发碎句（如“你帮 我看看 服务器 现在 怎么样了”），
                                // 让双塔开放工具路由与海马体完整看见整句话的意图！
                                let unread = st.unread_lines();
                                let last_speaker = unread
                                    .iter()
                                    .rev()
                                    .find(|l| !l.is_self)
                                    .map(|l| l.speaker.as_str());
                                let mut merged_parts: Vec<&str> = Vec::new();
                                if let Some(spk) = last_speaker {
                                    for line in unread.iter().rev() {
                                        if !line.is_self && line.speaker == spk {
                                            merged_parts.push(line.text.trim());
                                        } else {
                                            break;
                                        }
                                    }
                                    merged_parts.reverse();
                                }
                                let streak = merged_parts.len();
                                let merged_text = if !merged_parts.is_empty() {
                                    merged_parts.join(" ")
                                } else if matches!(
                                    st.pending_trigger,
                                    Some(TriggerReason::IdleOpenGoal)
                                ) && let Some(goal) = st.open_goal.clone()
                                {
                                    goal
                                } else {
                                    st.recent_lines
                                        .iter()
                                        .rev()
                                        .find(|l| !l.is_self)
                                        .map(|l| l.text.clone())
                                        .unwrap_or_default()
                                };
                                let speaker_ext_id = st
                                    .last_actor
                                    .as_ref()
                                    .and_then(|a| a.bindings.first())
                                    .map(|b| b.external_id.clone());
                                (sid.0.clone(), merged_text, eval_now, speaker_ext_id, streak <= 1)
                            });
                        if let Some((_, _, _, Some(ref spk_id), was_single)) = found {
                            guard
                                .neural_suite
                                .turn_eou
                                .confirm_turn_completed(spk_id, was_single);
                        }
                        found
                    };
                    if let Some((room_id, merged_text, eval_now, _, _)) = due_room {
                        let _ = bg_state
                            .step_continuous_loop(eval_now, &merged_text, Some(&room_id))
                            .await;
                    }
                }
                _ = sensor_tick.tick() => {
                    bg_state.poll_world_once().await;
                }
                _ = reminder_tick.tick() => {
                    let wall_now_ms = now_epoch_ms();
                    let (due_signals, eval_now) = {
                        let mut guard = bg_state.inner.lock().await;
                        let eval_now = wall_now_ms + guard.sim_clock_offset_ms;
                        let due = guard.reminders.drain_due(wall_now_ms);
                        if !due.is_empty() {
                            let rem_path = bg_state.state_dir.join("reminders.json");
                            let _ = guard.reminders.save(&rem_path);
                            for sig in &due {
                                let space_id = guard.console_space.id.clone();
                                if let Some(st) = guard.agent.spaces.get_mut(&space_id) {
                                    st.unanswered_outreach_streak = 0;
                                }
                                guard.agent.observe(PerceptionEvent::GoalDue {
                                    space_id,
                                    goal_summary: sig.summary.clone(),
                                    occurred_at_ms: eval_now,
                                });
                                bg_state.emit_sse(&SseEventPayload {
                                    kind: "signal".into(),
                                    room_id: CONSOLE_SPACE_ID.into(),
                                    sender_name: "定时提醒".into(),
                                    layer: "Reminder".into(),
                                    signal_kind: sig.kind.clone(),
                                    text: sig.summary.clone(),
                                    at_ms: eval_now,
                                });
                            }
                        }
                        (due, eval_now)
                    };
                    if !due_signals.is_empty() {
                        let summary = due_signals.iter().map(|s| s.summary.as_str()).collect::<Vec<_>>().join("；");
                        let _ = bg_state.step_continuous_loop(eval_now + 1_000, &summary, Some(CONSOLE_SPACE_ID)).await;
                    }
                }
                _ = snap_tick.tick() => {
                    let guard = bg_state.inner.lock().await;
                    bg_state.persist_snapshot_and_reminders(&guard, now_epoch_ms());
                }
                _ = sleep_tick.tick() => {
                    let now_ms = now_epoch_ms();
                    let report = {
                        let mut guard = bg_state.inner.lock().await;
                        let idle_ms = now_ms.saturating_sub(guard.last_owner_active_ms);
                        if idle_ms >= 300_000 {
                            let mut open_clone = guard.open_brain.clone();
                            let rep = guard.neural_suite.run_sleep_consolidation(Some(&mut open_clone), now_ms);
                            guard.open_brain = open_clone;
                            bg_state.persist_snapshot_and_reminders(&guard, now_ms);
                            Some(rep)
                        } else {
                            None
                        }
                    };
                    if let Some(rep) = report {
                        bg_state.emit_sse(&SseEventPayload {
                            kind: "sleep".into(),
                            room_id: CONSOLE_SPACE_ID.into(),
                            sender_name: "睡眠巩固".into(),
                            layer: "SleepConsolidation".into(),
                            signal_kind: format!("cycle-{}", rep.cycle_index),
                            text: rep.summary,
                            at_ms: now_ms,
                        });
                    }
                }
                _ = initiative_tick.tick() => {
                    // #20 DMN 默想自发社交心跳（每 18 分钟低频醒一次，绝大多数时刻空槽胜出 0 Token；
                    // 仅当真实记忆/动态火花胜出且通过 Layer 0 + Hawkes 泊松 + JEPA 反事实预演才自然开口）
                    let _ = bg_state
                        .run_spontaneous_initiative(None, false, None, 0.30)
                        .await;
                }
            }
        }
    });

    let shutdown_state = state.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            wait_for_shutdown_signal().await;
            eprintln!("[yunxi-jarvis] 收到退出信号，主动关闭 SSE 长连接并落盘连续态快照与提醒...");
            let _ = shutdown_state.shutdown_tx.send(true);
            let guard = shutdown_state.inner.lock().await;
            shutdown_state.persist_snapshot_and_reminders(&guard, now_epoch_ms());
        })
        .await?;

    bg_handle.abort();
    Ok(())
}

// ============================================================================
// HTTP / SSE Handlers
// ============================================================================

async fn index_page() -> Html<&'static str> {
    Html(JARVIS_INDEX_HTML)
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

fn verify_auth(
    headers: &HeaderMap,
    query_token: Option<&str>,
    expected: &str,
) -> Result<(), StatusCode> {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim);
    let candidate = bearer.or(query_token).unwrap_or("");
    if constant_time_eq(candidate.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

async fn api_status(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, q.token.as_deref(), &state.auth_token)?;
    let guard = state.inner.lock().await;
    let now_ms = now_epoch_ms() + guard.sim_clock_offset_ms;
    let (mood_label, status_note, energy, valence, arousal) = guard.live_mood_snapshot(now_ms);
    let mood = guard.agent.self_state.mood.dominant_mood(energy, now_ms);
    let urls: Vec<&UrlWatchStatus> = guard.url_statuses.values().collect();
    let jepa_w = guard.agent.habit_policy.model.weights();
    let lobby_atmo = guard.room_atmosphere(LOBBY_ROOM_ID, now_ms);
    Ok(Json(json!({
        "mode": "jarvis-headless-no-qq",
        "llm": {
            "model_name": state.llm_cfg.model_name,
            "source": state.llm_cfg.source,
            "live": state.llm_cfg.is_live_enabled(),
        },
        "host": guard.host_metrics,
        "urls": urls,
        "reminders": guard.reminders.items,
        "rooms": guard.rooms.values().collect::<Vec<_>>(),
        "lobby_atmosphere": lobby_atmo,
        "brain_log": guard.brain_log,
        "self_state": {
            "mood": format!("{mood:?}"),
            "mood_label": mood_label,
            "status_note": status_note,
            "energy": energy,
            "valence": valence,
            "arousal": arousal,
            "working_notes": guard.agent.self_state.notes.len(),
            "episodes": guard.agent.self_state.episodes.len(),
        },
        "metrics": guard.agent.metrics,
        "jepa": {
            "param_count": jepa_w.param_count(),
            "model_version": jepa_w.model_version,
            "normal_surprise_p90": jepa_w.normal_surprise_p90,
            "last_surprise": guard.last_jepa_surprise,
            "last_familiarity": guard.last_jepa_familiarity,
            "collected_transitions": guard.collected_transitions.len(),
            "social_counterfactual_enabled": guard.agent.habit_policy.awkward_latent.is_some(),
            "last_report": guard.last_jepa_report,
        },
        "open_world_brain": guard.open_brain.status(),
        "multimodal": state.multimodal_cfg.capabilities(),
        "camera": guard.camera_state,
        "persona": guard.persona,
        "neural_suite": guard.neural_suite.status(),
        "last_hopfield_recall": guard.last_hopfield_recall,
        "last_set_attention": guard.last_set_attention,
        "last_route_prediction": guard.last_route_prediction,
        "last_open_route": guard.last_open_route,
        "last_prosody": guard.last_prosody,
        "last_naturalness": guard.last_naturalness,
        "last_turn_eou": guard.last_turn_eou,
        "last_initiative_eval": guard.last_initiative_eval,
        "last_memory_modulation": guard.last_memory_modulation,
        "last_cerebellar_timing": guard.last_cerebellar_timing,
        "last_tom_belief": guard.last_tom_belief,
        "last_global_workspace": guard.last_global_workspace,
        "total_neural_networks": 32,
        "total_neural_params": HABIT_NET_PARAM_COUNT
            + jepa_w.param_count()
            + guard.open_brain.open_action_jepa.weights().param_count()
            + guard.open_brain.intent_head.param_count()
            + guard.neural_suite.status().total_suite_params
            + ATMO_HEAD_PARAM_COUNT,
        "tools_count": builtin_tool_specs().len(),
        "tool_log": guard.tool_log,
        "notes": guard.notes.notes.values().collect::<Vec<_>>(),
        "approvals": guard.approvals.tickets,
        "history": guard.history,
    })))
}

async fn api_list_rooms(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    let now_ms = now_epoch_ms() + guard.sim_clock_offset_ms;
    let rooms: Vec<Value> = guard
        .rooms
        .values()
        .map(|r| {
            let atmo = guard.room_atmosphere(&r.id, now_ms);
            let msgs = guard.room_messages.get(&r.id).cloned().unwrap_or_default();
            json!({
                "meta": r,
                "atmosphere": atmo,
                "messages": msgs,
            })
        })
        .collect();
    Ok(Json(json!({
        "rooms": rooms,
        "brain_log": guard.brain_log,
    })))
}

#[derive(Deserialize)]
struct CreateRoomRequest {
    id: String,
    title: String,
    member_count: Option<u32>,
}

async fn api_create_room(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<CreateRoomRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let id = req.id.trim();
    if id.is_empty() || id.len() > 64 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let room_id = if id.starts_with("room:") {
        id.to_string()
    } else {
        format!("room:{id}")
    };
    let mut guard = state.inner.lock().await;
    let members = req.member_count.unwrap_or(20).max(2);
    guard.ensure_room(
        &room_id,
        req.title.trim(),
        "web",
        PlatformKind::Workshop,
        members > 2,
        members,
    );
    Ok(Json(json!({ "ok": true, "room_id": room_id })))
}

/// 轻量只读伴侣状态接口：供外部应用（如云深 App）低延迟同步芸汐的真实神经情绪与精力，无需拉取完整历史。
async fn api_companion_status(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, q.token.as_deref(), &state.auth_token)?;
    let guard = state.inner.lock().await;
    let now_ms = now_epoch_ms() + guard.sim_clock_offset_ms;
    let (mood_label, status_note, energy, valence, arousal) = guard.live_mood_snapshot(now_ms);
    Ok(Json(json!({
        "ok": true,
        "live": state.llm_cfg.is_live_enabled(),
        "mood_label": mood_label,
        "status_note": status_note,
        "energy": energy,
        "valence": valence,
        "arousal": arousal,
        "weather_summary": guard.neural_suite.circadian.last_weather.summary,
        "sleep_hold_prob": guard.neural_suite.circadian.last_readout.sleep_hold_prob,
        "total_neural_networks": 32,
    })))
}

#[derive(Deserialize)]
struct ObserveContextRequest {
    source_kind: Option<String>,
    tag: Option<String>,
    text: String,
    salience: Option<f64>,
    warmth: Option<f64>,
    unfinished: Option<bool>,
}

/// 静默向指定私聊房注入外部生活线索（如用户在云深 App 刚发的公开动态）：
/// 仅隔离写入该房间海马体与 `#20` 时间线（0 LLM Token，不立刻发私聊，留待后续默想自然提起）。
async fn api_room_observe_context(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(room_id): AxumPath<String>,
    Json(req): Json<ObserveContextRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let text = req.text.trim();
    if text.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now_ms = now_epoch_ms();
    let kind_str = req.source_kind.as_deref().unwrap_or("post").trim();
    let tag_suffix = req
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{kind_str}-{now_ms}"));
    let full_tag = format!("room:{room_id}:{tag_suffix}");
    {
        let mut guard = state.inner.lock().await;
        let eval_now = now_ms + guard.sim_clock_offset_ms;
        guard.ensure_room(
            &room_id,
            if room_id == CONSOLE_SPACE_ID {
                "主人私聊"
            } else {
                room_id.as_str()
            },
            "yunshen-app",
            PlatformKind::Workshop,
            false,
            2,
        );
        let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
        let salience = req.salience.unwrap_or(0.95).clamp(0.25, 1.45);
        guard.neural_suite.hopfield.store_memory(
            full_tag.clone(),
            text.chars().take(200).collect::<String>(),
            &ctx16,
            salience,
            eval_now,
        );
        let ev_kind = if kind_str == "post" {
            InitiativeEventKind::UserSocialPost
        } else {
            InitiativeEventKind::UserMessage
        };
        guard.neural_suite.initiative.record_event(
            &room_id,
            InitiativeTimelineEvent {
                at_ms: eval_now,
                kind: ev_kind,
                warmth: req.warmth.unwrap_or(0.45).clamp(-1.0, 1.0),
                unfinished: req.unfinished.unwrap_or(false),
                response_latency_min: 1.0,
                text: text.chars().take(64).collect(),
            },
        );
    }
    Ok(Json(json!({
        "ok": true,
        "room_id": room_id,
        "tag": full_tag,
    })))
}

#[derive(Deserialize, Default)]
struct InitiativeCheckRequest {
    bypass_silence_gap: Option<bool>,
    sample_u: Option<f64>,
    dt_hours: Option<f64>,
}

/// 按需对指定私聊房执行一次 `#20 NeuralSpontaneousInitiativeNet` 默想评估（用于久别打开会话或联调测试）。
async fn api_room_initiative_check(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(room_id): AxumPath<String>,
    body: Option<Json<InitiativeCheckRequest>>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let req = body.map(|b| b.0).unwrap_or_default();
    let reports = state
        .run_spontaneous_initiative(
            Some(&room_id),
            req.bypass_silence_gap.unwrap_or(false),
            req.sample_u,
            req.dt_hours.unwrap_or(0.65),
        )
        .await;
    let first = reports.into_iter().next().unwrap_or_else(|| json!({}));
    Ok(Json(json!({
        "ok": true,
        "room_id": room_id,
        "triggered": first.get("triggered").and_then(Value::as_bool).unwrap_or(false),
        "evaluation": first.get("evaluation").cloned().unwrap_or(Value::Null),
    })))
}

/// 通知芸汐对方正在打字：若当前房间有待结算的连发防抖窗口，平滑续延一小段（最多 2.8 秒），避免在对方话没打完时插嘴。
async fn api_room_typing(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(room_id): AxumPath<String>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let extended = {
        let mut guard = state.inner.lock().await;
        let eval_now = now_epoch_ms() + guard.sim_clock_offset_ms;
        let sid = SpaceId(room_id);
        if let Some(st) = guard.agent.spaces.get_mut(&sid)
            && let Some(due) = st.pending_due_at_ms
            && due > eval_now - 300
        {
            let target = eval_now + 2_600;
            if target > due {
                st.pending_due_at_ms = Some(target);
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    Ok(Json(json!({ "ok": true, "extended": extended })))
}

/// 主动中止该房间未结算的思考与尚未发完的追加气泡，并广播 `typing_stop`。
async fn api_room_cancel(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(room_id): AxumPath<String>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let (now_ms, seq, m_label, m_note) = {
        let mut guard = state.inner.lock().await;
        let now_ms = now_epoch_ms() + guard.sim_clock_offset_ms;
        let seq = guard
            .room_cancel_seq
            .entry(room_id.clone())
            .and_modify(|v| *v = v.wrapping_add(1).max(1))
            .or_insert(1);
        let seq_val = *seq;
        let sid = SpaceId(room_id.clone());
        if let Some(st) = guard.agent.spaces.get_mut(&sid) {
            st.pending_due_at_ms = None;
            st.pending_trigger = None;
        }
        guard.last_extra_bubbles.remove(&room_id);
        let (ml, mn, _, _, _) = guard.live_mood_snapshot(now_ms);
        (now_ms, seq_val, ml, mn)
    };
    state.emit_sse_rich(
        SseEventPayload {
            kind: "typing_stop".into(),
            room_id,
            sender_name: "芸汐".into(),
            layer: "System".into(),
            signal_kind: "cancelled".into(),
            text: String::new(),
            at_ms: now_ms,
        },
        Some(m_label),
        Some(m_note),
        Some(false),
    );
    Ok(Json(json!({ "ok": true, "cancel_seq": seq })))
}

#[derive(Deserialize)]
struct RoomMessageRequest {
    sender_name: String,
    sender_id: Option<String>,
    role: Option<String>,
    #[serde(default)]
    text: String,
    mentioned_self: Option<bool>,
    /// 显式声明房间是否为群聊（不传时：已有房间沿用原配置，`space:jarvis:console` 默认私聊，其余默认群聊）。
    is_group: Option<bool>,
    room_title: Option<String>,
    platform: Option<String>,
    /// 是否立即推进防抖窗口观察芸汐反应（默认 true，多条快速输入时可设为 false 攒窗）。
    settle: Option<bool>,
    /// 可选图片 base64（支持 `data:image/...;base64,...` 或裸 base64），实现聊天直接发图/粘图。
    image_base64: Option<String>,
}

async fn api_room_message(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(room_id): AxumPath<String>,
    Json(req): Json<RoomMessageRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let mut text = req.text.trim().to_string();
    let has_image = req
        .image_base64
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if text.is_empty() && !has_image {
        return Err(StatusCode::BAD_REQUEST);
    }
    let sender_name = if req.sender_name.trim().is_empty() {
        "群友".to_string()
    } else {
        req.sender_name.trim().to_string()
    };
    let role = req.role.unwrap_or_else(|| "familiar".into());

    // 若消息附带图片：纯 Rust Vision Cortex 解码分析 + 存盘 + 注入 Set-Attention/OpenWorldBrain + 海马体记忆
    let mut vision_meta: Option<Value> = None;
    if let Some(ref b64) = req.image_base64
        && !b64.trim().is_empty()
    {
        let raw_bytes =
            decode_base64_media(b64, MAX_IMAGE_BYTES).map_err(|_| StatusCode::BAD_REQUEST)?;
        let norm = analyze_and_normalize_image(&raw_bytes, None, 1024)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let now_ms = now_epoch_ms();
        let filename = state
            .media_store
            .save_jpeg("chat", now_ms, &norm.jpeg_bytes)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let media_url = format!("/api/jarvis/media/{filename}");

        // 若配置了多模态 VLM，同时生成一句客观语义摘要供海马体跨模态检索
        let vlm_caption = if let Some(ref vcfg) = state.multimodal_cfg.vision {
            describe_image_with_vlm(&state.http_client, vcfg, &norm.data_url, &text).await
        } else {
            None
        };
        let visual_desc = match &vlm_caption {
            Some(cap) => format!("{cap}（{}）", norm.features.visual_summary),
            None => norm.features.visual_summary.clone(),
        };

        let att = MediaAttachment {
            kind: "image".into(),
            media_url: Some(media_url.clone()),
            mime_type: "image/jpeg".into(),
            summary: visual_desc.clone(),
            width: Some(norm.features.width),
            height: Some(norm.features.height),
        };

        // 把视觉帧送入 Set-Attention、#23 跨模态情绪融合网、#24 关系图式媒体计数与严格隔离海马体记忆库，
        // 并暂存 data_url 给 Layer 2 多模态推理
        let vis_affect = vision_to_affect_features(&norm.features, true);
        let mm_vision_out = {
            let mut guard = state.inner.lock().await;
            let sig = vision_to_actor_signal(
                format!("vision:{sender_name}"),
                format!("{sender_name}的画面"),
                &norm.features,
                true,
                now_ms,
            );
            let sa = guard.neural_suite.set_attention.encode_signals(&[sig]);
            guard.last_set_attention = Some(sa);
            let mm_out = guard
                .neural_suite
                .multimodal_affect
                .fuse(&text, None, Some(vis_affect));
            guard
                .room_multimodal_affect
                .insert(room_id.clone(), (now_ms, mm_out));
            guard.neural_suite.relational_schema.record_room_interaction(
                &room_id,
                (mm_out.fused_valence + 1.0) * 0.5,
                0.0,
                true,
                now_ms,
            );
            let neutral_ctx = [0.0_f32; HABIT_FEATURE_DIM];
            guard.neural_suite.hopfield.store_memory(
                format!("room:{room_id}:vision-{now_ms}"),
                format!("图片记忆（{sender_name}发送）：{visual_desc} {}", text),
                &neutral_ctx,
                0.82,
                now_ms,
            );
            guard
                .pending_room_attachments
                .entry(room_id.clone())
                .or_default()
                .push(att);
            guard
                .pending_room_images
                .entry(room_id.clone())
                .or_default()
                .push(norm.data_url);
            mm_out
        };

        if text.is_empty() {
            text = format!("[发送了一张图片：{visual_desc}]");
        } else {
            text = format!("{text}\n[附图视觉信息：{visual_desc}]");
        }
        vision_meta = Some(json!({
            "media_url": media_url,
            "features": norm.features,
            "vlm_enabled": state.multimodal_cfg.vision.is_some(),
            "vlm_caption": vlm_caption,
            "multimodal_affect": mm_vision_out,
        }));
    }

    let (is_group, member_count, title, mentioned) = {
        let guard = state.inner.lock().await;
        let is_console_dm = room_id == CONSOLE_SPACE_ID;
        let m_self = req.mentioned_self.unwrap_or_else(|| {
            is_console_dm
                || req.is_group == Some(false)
                || guard.persona.is_direct_address(&text)
                || has_image
        });
        if let Some(m) = guard.rooms.get(&room_id) {
            (m.is_group, m.member_count, m.title.clone(), m_self)
        } else if is_console_dm || req.is_group == Some(false) {
            let t = req
                .room_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(if is_console_dm { "主人私聊" } else { room_id.as_str() })
                .to_string();
            (false, 2, t, true)
        } else {
            let t = req
                .room_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(room_id.as_str())
                .to_string();
            (true, 24, t, m_self)
        }
    };
    let settle_ms = if req.settle.unwrap_or(true) { -1 } else { 0 };
    let platform_tag = req
        .platform
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("web")
        .to_string();
    let sender_id = req
        .sender_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{platform_tag}:{sender_name}"));
    let inbound = NormalizedInbound {
        platform_tag,
        platform_kind: PlatformKind::Workshop,
        room_id,
        room_title: title,
        is_group,
        member_count,
        sender_id,
        sender_name,
        sender_role: role,
        text,
        mentioned_self: mentioned,
        quoted_self: false,
        mc_danger: None,
    };
    let mut out = state.ingest_normalized_message(inbound, settle_ms).await;
    if let Some(vm) = vision_meta
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("vision".into(), vm);
    }
    Ok(Json(out))
}

// ============================================================================
// WP-R 全栈多模态 API Handlers（看图 / 语音 STT / 语音 TTS / 实时摄像头流 / 媒体回显）
// ============================================================================

#[derive(Deserialize)]
struct MultimodalImageRequest {
    room_id: Option<String>,
    sender_id: Option<String>,
    sender_name: Option<String>,
    role: Option<String>,
    platform: Option<String>,
    is_group: Option<bool>,
    room_title: Option<String>,
    image_base64: String,
    #[serde(default)]
    caption: String,
    settle: Option<bool>,
}

async fn api_multimodal_image(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<MultimodalImageRequest>,
) -> Result<Json<Value>, StatusCode> {
    let room_id = req
        .room_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| CONSOLE_SPACE_ID.into());
    let forward = RoomMessageRequest {
        sender_id: req.sender_id,
        sender_name: req
            .sender_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "朋友".into()),
        role: req.role,
        text: req.caption,
        mentioned_self: Some(true),
        platform: req.platform,
        is_group: req.is_group.or(Some(false)),
        room_title: req.room_title,
        settle: req.settle,
        image_base64: Some(req.image_base64),
    };
    api_room_message(State(state), headers, AxumPath(room_id), Json(forward)).await
}

#[derive(Deserialize)]
struct MultimodalAudioRequest {
    room_id: Option<String>,
    sender_id: Option<String>,
    sender_name: Option<String>,
    role: Option<String>,
    platform: Option<String>,
    audio_base64: Option<String>,
    mime_type: Option<String>,
    /// 浏览器 Web Speech API 实时转写文本（当未配置后端 ASR 时无缝使用）。
    transcript: Option<String>,
    rms_energy: Option<f64>,
    /// `Some(false)`：真实挂钟异步入队由 SSE 推送；默认/true：同步结算返回。
    settle: Option<bool>,
}

async fn api_multimodal_audio(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<MultimodalAudioRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let room_id = req
        .room_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| CONSOLE_SPACE_ID.into());
    let sender_name = req
        .sender_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "主人".into());
    let sender_id = req
        .sender_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("voice:{sender_name}"));
    let platform_tag = req
        .platform
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "voice".into());
    let role = req.role.unwrap_or_else(|| "owner".into());
    let mime = req.mime_type.unwrap_or_else(|| "audio/wav".into());
    let mut rms = req.rms_energy.unwrap_or(0.65).clamp(0.05, 1.0);
    let mut acoustic_prosody: Option<yunxi_runtime::continuous::AcousticProsodyFeatures> = None;

    let mut stt_source = "browser_transcript".to_string();
    let mut transcript = req
        .transcript
        .unwrap_or_default()
        .trim()
        .to_string();

    // 若上传了原始音频，先做纯 Rust WAV DSP 声学韵律提取，再走本地 SenseVoice ASR（6120）或配置的 Whisper STT
    if let Some(ref b64) = req.audio_base64
        && !b64.trim().is_empty()
    {
        let raw_audio =
            decode_base64_media(b64, MAX_AUDIO_BYTES).map_err(|_| StatusCode::BAD_REQUEST)?;
        let extracted = extract_wav_acoustic_features(&raw_audio);
        rms = extracted.rms_energy.max(0.10);
        acoustic_prosody = Some(extracted);
        if let Some(ref ycfg) = state.multimodal_cfg.yunxi_speech {
            match call_yunxi_asr(&state.http_client, ycfg, &raw_audio).await {
                Ok(t) => {
                    transcript = t;
                    stt_source = "sensevoice:local".into();
                }
                Err(e) if transcript.is_empty() => {
                    eprintln!("[yunxi-jarvis][asr] warn: room={room_id} err={e}");
                    if let Some(ref stt_cfg) = state.multimodal_cfg.stt {
                        match call_stt_api(&state.http_client, stt_cfg, &raw_audio, &mime).await {
                            Ok(t) => {
                                transcript = t;
                                stt_source = format!("api:{}", stt_cfg.model_name);
                            }
                            Err(e2) => {
                                return Ok(Json(json!({
                                    "ok": false,
                                    "error": format!("STT 识别失败: {e}; {e2}"),
                                })));
                            }
                        }
                    } else {
                        return Ok(Json(json!({
                            "ok": false,
                            "error": format!("SenseVoice ASR 识别失败: {e}"),
                        })));
                    }
                }
                Err(_) => {}
            }
        } else if let Some(ref stt_cfg) = state.multimodal_cfg.stt {
            match call_stt_api(&state.http_client, stt_cfg, &raw_audio, &mime).await {
                Ok(t) => {
                    transcript = t;
                    stt_source = format!("api:{}", stt_cfg.model_name);
                }
                Err(e) if transcript.is_empty() => {
                    return Ok(Json(json!({
                        "ok": false,
                        "error": format!("STT 识别失败且无浏览器转写兜底: {e}"),
                    })));
                }
                Err(_) => {}
            }
        }
    }

    if transcript.is_empty() {
        return Ok(Json(json!({
            "ok": true,
            "empty_speech": true,
            "transcript": "",
            "stt_source": stt_source,
            "room_id": room_id,
        })));
    }

    let now_ms = now_epoch_ms();
    let (is_group, member_count, title, mentioned, suggested_tts_rate, mm_audio_affect) = {
        let mut guard = state.inner.lock().await;
        let m_self = guard.persona.is_direct_address(&transcript);
        let sig = audio_to_actor_signal(
            format!("audio:{sender_name}"),
            format!("{sender_name}(语音)"),
            &transcript,
            rms,
            m_self || room_id == CONSOLE_SPACE_ID,
            now_ms,
        );
        let sa = guard.neural_suite.set_attention.encode_signals(&[sig]);
        guard.last_set_attention = Some(sa);
        let mm_out = guard
            .neural_suite
            .multimodal_affect
            .fuse(&transcript, acoustic_prosody, None);
        guard
            .room_multimodal_affect
            .insert(room_id.clone(), (now_ms, mm_out));
        guard.neural_suite.relational_schema.record_room_interaction(
            &room_id,
            (mm_out.fused_valence + 1.0) * 0.5,
            0.0,
            true,
            now_ms,
        );
        if let Some(ac) = acoustic_prosody
            && (mm_out.text_voice_mismatch >= 0.55 || mm_out.comfort_need >= 0.72)
        {
            let factual = if mm_out.text_voice_mismatch >= 0.55 {
                format!(
                    "对方刚才的语音声学特征显示{}（文本与语调情绪差异度 {:.2}，可能需要被轻轻接住情绪）。",
                    ac.factual_tone_label(),
                    mm_out.text_voice_mismatch
                )
            } else {
                format!(
                    "对方刚才的语音声学特征显示{}。",
                    ac.factual_tone_label()
                )
            };
            guard
                .pending_room_multimodal_note
                .insert(room_id.clone(), factual);
        }
        // 用大脑情感唤醒度与 #23 跨模态唤醒度动态映射自然语速（0.90..1.20）
        let fused_arousal = 0.5 * guard.neural_suite.critic.affect.arousal + 0.5 * mm_out.fused_arousal;
        let rate = (0.94 + fused_arousal * 0.22).clamp(0.90, 1.20);
        guard
            .pending_room_voice_input
            .insert(room_id.clone(), true);
        guard
            .pending_room_attachments
            .entry(room_id.clone())
            .or_default()
            .push(MediaAttachment {
                kind: "audio".into(),
                media_url: None,
                mime_type: mime,
                summary: format!("🎙️ 语音输入（{stt_source}）"),
                width: None,
                height: None,
            });
        if let Some(m) = guard.rooms.get(&room_id) {
            (
                m.is_group,
                m.member_count,
                m.title.clone(),
                m_self || !m.is_group,
                rate,
                mm_out,
            )
        } else {
            (false, 2, room_id.clone(), true, rate, mm_out)
        }
    };

    let inbound = NormalizedInbound {
        platform_tag,
        platform_kind: PlatformKind::Workshop,
        room_id,
        room_title: title,
        is_group,
        member_count,
        sender_id,
        sender_name,
        sender_role: role,
        text: transcript.clone(),
        mentioned_self: mentioned,
        quoted_self: false,
        mc_danger: None,
    };
    let audio_settle_ms = if req.settle == Some(false) { 0 } else { -1 };
    let mut out = state.ingest_normalized_message(inbound, audio_settle_ms).await;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("transcript".into(), json!(transcript));
        obj.insert("stt_source".into(), json!(stt_source));
        obj.insert("suggested_tts_rate".into(), json!(suggested_tts_rate));
        obj.insert("acoustic_prosody".into(), json!(acoustic_prosody));
        obj.insert("multimodal_affect".into(), json!(mm_audio_affect));
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct MultimodalTtsRequest {
    text: String,
    speed: Option<f64>,
}

async fn api_multimodal_tts(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<MultimodalTtsRequest>,
) -> Result<axum::response::Response, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let text = req.text.trim();
    if text.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let arousal = {
        let guard = state.inner.lock().await;
        guard.neural_suite.critic.affect.arousal
    };
    let speed = req
        .speed
        .unwrap_or_else(|| (0.95 + arousal * 0.18).clamp(0.88, 1.22));

    if let Some(ref ycfg) = state.multimodal_cfg.yunxi_speech
        && let Ok((wav_bytes, dur_ms, engine)) =
            call_yunxi_tts(&state.http_client, ycfg, text, speed).await
    {
        return Ok((
            [
                (axum::http::header::CONTENT_TYPE, "audio/wav".to_string()),
                (
                    axum::http::header::HeaderName::from_static("x-audio-duration-ms"),
                    dur_ms.to_string(),
                ),
                (
                    axum::http::header::HeaderName::from_static("x-tts-engine"),
                    engine,
                ),
            ],
            wav_bytes,
        )
            .into_response());
    }

    if let Some(ref tts_cfg) = state.multimodal_cfg.tts
        && let Ok((bytes, content_type)) =
            call_tts_api(&state.http_client, tts_cfg, text, speed).await
    {
        return Ok((
            [(axum::http::header::CONTENT_TYPE, content_type)],
            bytes,
        )
            .into_response());
    }

    // 未配置外部 TTS API 时优雅降级为前端浏览器原生女声按神经韵律播报
    Ok(Json(json!({
        "ok": true,
        "mode": "browser_speech_synthesis",
        "text": text,
        "lang": "zh-CN",
        "rate": speed,
        "pitch": 1.06,
    }))
    .into_response())
}

#[derive(Deserialize)]
struct CameraFrameRequest {
    room_id: Option<String>,
    image_base64: String,
    /// 若画面剧变且开启 auto_react，芸汐可自主观察发声（受 12s 冷却与 Layer 1 门控保护）。
    auto_react: Option<bool>,
}

async fn api_multimodal_camera_frame(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<CameraFrameRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let room_id = req
        .room_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| CONSOLE_SPACE_ID.into());
    let raw_bytes = decode_base64_media(&req.image_base64, MAX_IMAGE_BYTES)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let now_ms = now_epoch_ms();

    let prev_grid = {
        let guard = state.inner.lock().await;
        guard.camera_state.prev_grid_64.clone()
    };
    let norm = analyze_and_normalize_image(&raw_bytes, prev_grid.as_deref(), 640)
        .map_err(|_| StatusCode::BAD_REQUEST)?;

    let auto_react = req.auto_react.unwrap_or(false);
    let motion = norm.features.motion_score;

    // 毫秒级大脑感知：喂入 Set-Attention 与 OpenWorldBrain 决定“静观”还是“关注/开口”
    let (triggered, decision_label, jepa_surprise, cool_down_ok) = {
        let mut guard = state.inner.lock().await;
        guard.camera_state.frames_received = guard.camera_state.frames_received.saturating_add(1);
        guard.camera_state.last_frame_at_ms = now_ms;
        guard.camera_state.last_motion_score = motion;
        guard.camera_state.last_visual_summary = norm.features.visual_summary.clone();
        guard.camera_state.prev_grid_64 = Some(norm.features.grid_64.clone());

        let sig = vision_to_actor_signal(
            "camera:live",
            "实时摄像头画面",
            &norm.features,
            false,
            now_ms,
        );
        let sa = guard
            .neural_suite
            .set_attention
            .encode_signals(std::slice::from_ref(&sig));
        let ctx16 = sa.fused_16;
        guard.last_set_attention = Some(sa);

        let open_obs = yunxi_contracts::embodiment::OpenObservation {
            environment_id: format!("camera:{room_id}"),
            at_ms: now_ms,
            signals: vec![sig],
            ambient_activity: motion.clamp(0.0, 1.0) as f32,
            actor_count: 1,
            novelty_hint: (motion * 2.5).clamp(0.0, 1.0) as f32,
            self_energy: guard.neural_suite.critic.affect.energy as f32,
            urgent_stimulus: motion >= 0.30,
            safety_stop: false,
            custom_channels: vec![
                ("vision_motion".into(), motion as f32),
                ("vision_luma".into(), norm.features.mean_luma as f32),
                ("vision_edges".into(), norm.features.edge_density as f32),
            ],
        };
        let brain_dec = guard.open_brain.perceive_and_decide(&open_obs, None);
        let cool_down_ok = now_ms.saturating_sub(guard.camera_state.last_trigger_at_ms) >= 12_000;
        let is_salient = motion >= 0.14 && cool_down_ok;
        if is_salient {
            guard.camera_state.salient_triggers =
                guard.camera_state.salient_triggers.saturating_add(1);
            guard.camera_state.last_trigger_at_ms = now_ms;
            guard.neural_suite.hopfield.store_memory(
                format!("cam-{now_ms}"),
                format!("实时摄像头显著变化：{}", norm.features.visual_summary),
                &ctx16,
                (0.4 + motion * 2.0).clamp(0.3, 1.5),
                now_ms,
            );
        }
        (
            is_salient,
            format!("{:?}", brain_dec.action_class),
            brain_dec.surprise,
            cool_down_ok,
        )
    };

    // 仅当画面显著变化且用户勾选 auto_react 时才存关键帧并触发反应，平时 0 LLM Token！
    let mut vlm_observation: Option<String> = None;
    let mut saved_url: Option<String> = None;
    if triggered && auto_react {
        if let Ok(fname) = state.media_store.save_jpeg("cam", now_ms, &norm.jpeg_bytes) {
            saved_url = Some(format!("/api/jarvis/media/{fname}"));
        }
        if let Some(ref vcfg) = state.multimodal_cfg.vision {
            vlm_observation = describe_image_with_vlm(
                &state.http_client,
                vcfg,
                &norm.data_url,
                "摄像头画面刚出现明显变化，用一句自然简短的话说说你看到了什么。",
            )
            .await;
        }
        let obs_text = vlm_observation.clone().unwrap_or_else(|| {
            format!(
                "注意到摄像头画面刚有明显变化（变化 {:.0}%，{}）。",
                motion * 100.0,
                norm.features.dominant_tone
            )
        });
        let mut guard = state.inner.lock().await;
        guard.record_room_message(ChatRecord {
            at_ms: now_ms,
            room_id: room_id.clone(),
            role: "yunxi".into(),
            sender_name: "芸汐".into(),
            layer: Some("VisionCortexLive".into()),
            text: obs_text.clone(),
            attachments: saved_url
                .clone()
                .map(|u| {
                    vec![MediaAttachment {
                        kind: "camera_frame".into(),
                        media_url: Some(u),
                        mime_type: "image/jpeg".into(),
                        summary: norm.features.visual_summary.clone(),
                        width: Some(norm.features.width),
                        height: Some(norm.features.height),
                    }]
                })
                .unwrap_or_default(),
        });
        state.emit_sse(&SseEventPayload {
            kind: "vision_notice".into(),
            room_id,
            sender_name: "芸汐".into(),
            layer: "VisionCortexLive".into(),
            signal_kind: decision_label.clone(),
            text: obs_text,
            at_ms: now_ms,
        });
    }

    Ok(Json(json!({
        "ok": true,
        "triggered": triggered,
        "cool_down_ok": cool_down_ok,
        "brain_action_class": decision_label,
        "jepa_surprise": jepa_surprise,
        "features": norm.features,
        "media_url": saved_url,
        "vlm_observation": vlm_observation,
    })))
}

#[derive(Deserialize)]
struct MediaQuery {
    token: Option<String>,
}

async fn api_serve_media(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Query(q): Query<MediaQuery>,
    AxumPath(filename): AxumPath<String>,
) -> Result<impl IntoResponse, StatusCode> {
    verify_auth(&headers, q.token.as_deref(), &state.auth_token)?;
    let bytes = state
        .media_store
        .read_safe(&filename)
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let mime = MediaStore::mime_for_filename(&filename);
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, mime),
            (axum::http::header::CACHE_CONTROL, "private, max-age=3600"),
        ],
        bytes,
    ))
}

async fn api_simulate_crowd(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(room_id): AxumPath<String>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let script = thirty_person_crowd_script();
    let mut results = Vec::new();
    let mut stayed_silent_beats = 0usize;
    let mut spoke_beats = 0usize;
    let mut reacted_beats = 0usize;

    for beat in script {
        let inbound = NormalizedInbound {
            platform_tag: "crowd-sim".into(),
            platform_kind: PlatformKind::Workshop,
            room_id: room_id.clone(),
            room_title: "30人大群大厅（实战读空气）".into(),
            is_group: true,
            member_count: 32,
            sender_id: format!("sim:{}", beat.sender_name),
            sender_name: beat.sender_name.clone(),
            sender_role: beat.role.clone(),
            text: beat.text.clone(),
            mentioned_self: beat.mentioned_self,
            quoted_self: false,
            mc_danger: None,
        };
        let res = state
            .ingest_normalized_message(inbound, beat.settle_after_ms)
            .await;
        if beat.settle_after_ms > 0 {
            if res["reply"].is_string() {
                spoke_beats += 1;
            } else if res["reaction"].is_string() {
                reacted_beats += 1;
            } else {
                stayed_silent_beats += 1;
            }
            results.push(json!({
                "scene": beat.scene_label,
                "last_speaker": beat.sender_name,
                "reply": res["reply"],
                "reaction": res["reaction"],
                "stayed_silent": res["stayed_silent"],
                "brain": res["brain_decision"],
            }));
        }
    }

    Ok(Json(json!({
        "ok": true,
        "room_id": room_id,
        "summary": {
            "stayed_silent_beats": stayed_silent_beats,
            "spoke_beats": spoke_beats,
            "reacted_beats": reacted_beats,
        },
        "scenes": results,
    })))
}

async fn api_platform_webhook(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(platform): AxumPath<String>,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, (StatusCode, String)> {
    verify_auth(&headers, None, &state.auth_token).map_err(|s| (s, "unauthorized".to_string()))?;
    let mut inbound =
        parse_platform_webhook(&platform, &payload).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    {
        let guard = state.inner.lock().await;
        if guard.persona.is_direct_address(&inbound.text) {
            inbound.mentioned_self = true;
        }
    }
    let settle_ms = if payload.get("settle").and_then(Value::as_bool) == Some(false) {
        0
    } else {
        -1
    };
    let out = state.ingest_normalized_message(inbound, settle_ms).await;
    Ok(Json(out))
}

async fn api_brain_embodiment(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    Ok(Json(json!({
        "manifest": guard.open_brain.manifest,
        "status": guard.open_brain.status(),
    })))
}

#[derive(Deserialize)]
struct SetEmbodimentRequest {
    preset: Option<String>,
    manifest: Option<EmbodimentManifest>,
}

async fn api_brain_set_embodiment(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<SetEmbodimentRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    verify_auth(&headers, None, &state.auth_token).map_err(|s| (s, "unauthorized".to_string()))?;
    let manifest = if let Some(m) = req.manifest {
        m
    } else {
        match req.preset.as_deref() {
            Some("desktop_companion_robot") => {
                EmbodimentManifest::desktop_companion_robot("body:deskbot-1", "物理桌面伴侣机器人")
            }
            Some("virtual_social_room") => {
                EmbodimentManifest::virtual_social_room("body:web-jarvis", "服务器多人群聊虚拟身体")
            }
            other => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "未知 preset `{other:?}`，请传 manifest 或 desktop_companion_robot / virtual_social_room"
                    ),
                ));
            }
        }
    };
    let mut guard = state.inner.lock().await;
    guard.open_brain.attach_embodiment(manifest);
    Ok(Json(json!({
        "ok": true,
        "status": guard.open_brain.status(),
    })))
}

async fn api_brain_register_affordance(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(affordance): Json<ActionAffordance>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    if affordance.id.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let id = affordance.id.clone();
    let mut guard = state.inner.lock().await;
    guard.open_brain.register_affordance(affordance);
    Ok(Json(json!({
        "ok": true,
        "affordance_id": id,
        "affordance_count": guard.open_brain.manifest.affordances.len(),
    })))
}

#[derive(Deserialize)]
struct OpenObserveRequest {
    observation: OpenObservation,
    requested_affordance_id: Option<String>,
}

async fn api_brain_observe(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<OpenObserveRequest>,
) -> Result<Json<EmbodimentCommand>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let cmd = {
        let mut guard = state.inner.lock().await;
        let attn = guard
            .neural_suite
            .set_attention
            .encode_signals(&req.observation.signals);
        guard.last_set_attention = Some(attn);
        let cmd = guard
            .open_brain
            .perceive_and_decide(&req.observation, req.requested_affordance_id.as_deref());
        guard.record_brain(BrainDecisionEntry {
            at_ms: cmd.at_ms,
            room_id: cmd.environment_id.clone(),
            trigger_summary: format!(
                "[{}] {}",
                cmd.embodiment_id,
                req.observation
                    .signals
                    .last()
                    .and_then(|s| s.summary.as_deref())
                    .unwrap_or("多模态开放世界观测")
            ),
            decision: format!("{} ({:?})", cmd.affordance_id, cmd.action_class),
            layer: cmd.layer.clone(),
            speak_net_gain: cmd.speak_net_gain,
            crowd_summary: format!(
                "环境={}｜主体数={}｜意外度={:.3}｜熟悉度={:.2}",
                cmd.environment_id, req.observation.actor_count, cmd.surprise, cmd.familiarity
            ),
            reason: cmd.rationale.clone(),
        });
        cmd
    };
    state.emit_sse(&SseEventPayload {
        kind: "brain".into(),
        room_id: cmd.environment_id.clone(),
        sender_name: cmd.embodiment_id.clone(),
        layer: cmd.layer.clone(),
        signal_kind: cmd.affordance_id.clone(),
        text: cmd.rationale.clone(),
        at_ms: cmd.at_ms,
    });
    Ok(Json(cmd))
}

#[derive(Deserialize)]
struct OpenFeedbackRequest {
    next_observation: OpenObservation,
    feedback: OutcomeFeedback,
    auto_adapt: Option<bool>,
}

async fn api_brain_feedback(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<OpenFeedbackRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let (recorded, adaptation) = {
        let mut guard = state.inner.lock().await;
        let rec = guard
            .open_brain
            .observe_outcome(&req.next_observation, req.feedback);
        let adapt = if req.auto_adapt.unwrap_or(false)
            && guard.open_brain.online_transitions.len()
                >= guard.open_brain.min_transitions_to_adapt
        {
            Some(guard.open_brain.adapt_online())
        } else {
            None
        };
        (rec, adapt)
    };
    Ok(Json(json!({
        "ok": true,
        "recorded_transition": recorded,
        "adaptation": adaptation,
    })))
}

async fn api_brain_adapt(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<OnlineAdaptationOutcome>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let outcome = {
        let mut guard = state.inner.lock().await;
        guard.open_brain.adapt_online()
    };
    Ok(Json(outcome))
}

#[derive(Deserialize)]
struct OpenActRequest {
    observation: OpenObservation,
    requested_affordance_id: Option<String>,
    #[serde(default)]
    action_args: Value,
}

/// 开放世界端到端「感知 → 连续动作 JEPA 决策 → 云端执行器真实派发 → 结果自动回灌 JEPA」闭环。
async fn api_brain_act(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<OpenActRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let cmd = {
        let mut guard = state.inner.lock().await;
        let attn = guard
            .neural_suite
            .set_attention
            .encode_signals(&req.observation.signals);
        guard.last_set_attention = Some(attn);
        guard
            .open_brain
            .perceive_and_decide(&req.observation, req.requested_affordance_id.as_deref())
    };

    let signal_summary = req
        .observation
        .signals
        .last()
        .and_then(|s| s.summary.clone())
        .unwrap_or_default();

    let builtin_call: Option<ToolCallRequest> = match cmd.affordance_id.as_str() {
        "search_web" => {
            let query = req
                .action_args
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| signal_summary.clone());
            Some(ToolCallRequest {
                tool: "search_web".into(),
                args: json!({ "query": query, "limit": 4 }),
            })
        }
        "inspect_system" | "inspect_host" => Some(ToolCallRequest {
            tool: "inspect_host".into(),
            args: json!({}),
        }),
        "recall_memory" | "read_notes" => Some(ToolCallRequest {
            tool: "read_notes".into(),
            args: json!({}),
        }),
        "check_url" | "create_reminder" | "save_note" | "inspect_service" | "restart_service" => {
            Some(ToolCallRequest {
                tool: cmd.affordance_id.clone(),
                args: req.action_args.clone(),
            })
        }
        _ => None,
    };

    if let Some(call) = builtin_call {
        let exec_rec = state.execute_tool_call(&call, &cmd.environment_id).await;
        let feedback = match exec_rec.status.as_str() {
            "ok" => OutcomeFeedback::PositiveEngagement,
            "pending_approval" => OutcomeFeedback::NeutralContinuation,
            _ => OutcomeFeedback::NegativeOrInterrupted,
        };
        let mut next_obs = req.observation.clone();
        next_obs.at_ms = now_epoch_ms().max(req.observation.at_ms + 500);
        next_obs.novelty_hint = (req.observation.novelty_hint * 0.4).clamp(0.0, 1.0);
        let feedback_recorded = {
            let mut guard = state.inner.lock().await;
            guard.open_brain.observe_outcome(&next_obs, feedback)
        };
        return Ok(Json(json!({
            "ok": true,
            "dispatched_to": "cloud_builtin_executor",
            "command": cmd,
            "execution": exec_rec,
            "feedback_recorded": feedback_recorded,
        })));
    }

    let dispatched_to = if matches!(
        cmd.affordance_id.as_str(),
        "stay_silent" | "idle_listen" | "wait_and_listen" | "keep_observing"
    ) {
        "no_op_hold"
    } else {
        "external_embodiment"
    };
    Ok(Json(json!({
        "ok": true,
        "dispatched_to": dispatched_to,
        "command": cmd,
        "execution": null,
        "feedback_recorded": false,
    })))
}

async fn api_neural_status(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    let jepa_params = guard.agent.habit_policy.model.weights().param_count();
    let open_jepa_params = guard.open_brain.open_action_jepa.weights().param_count();
    let intent_head_params = guard.open_brain.intent_head.param_count();
    let suite = guard.neural_suite.status();
    let total_params = HABIT_NET_PARAM_COUNT
        + jepa_params
        + open_jepa_params
        + intent_head_params
        + suite.total_suite_params
        + ATMO_HEAD_PARAM_COUNT;
    Ok(Json(json!({
        "total_neural_networks": 32,
        "total_neural_params": total_params,
        "networks": {
            "habit_micro_transformer": HABIT_NET_PARAM_COUNT,
            "discrete_intact_jepa": jepa_params,
            "open_action_intact_jepa": open_jepa_params,
            "neural_intent_profile_head": intent_head_params,
            "hopfield_associative_memory": suite.hopfield_params,
            "dopamine_td_critic": suite.critic_params,
            "set_attention_encoder": suite.set_attention_params,
            "neural_tool_router": suite.router_params,
            "bi_encoder_open_router": suite.bi_router_params,
            "neural_atmosphere_head": ATMO_HEAD_PARAM_COUNT,
            "neural_prosody_net": suite.prosody_params,
            "neural_naturalness_critic": suite.naturalness_params,
            "epistemic_predictor_ensemble": suite.epistemic_ensemble_params,
            "neural_turn_completion_net": suite.turn_eou_params,
            "token_micro_transformer": suite.token_transformer_params,
            "neural_social_signal_net": suite.social_signal_params,
            "neural_address_intent_net": suite.address_intent_params,
            "neural_safety_ooc_net": suite.safety_ooc_params,
            "crowd_cross_attention_router": suite.crowd_cross_attn_params,
            "neural_spontaneous_initiative_net": suite.initiative_net_params,
            "neural_prospective_intent_net": suite.prospective_net_params,
            "neural_circadian_homeostasis_net": suite.circadian_ode_params,
            "neural_multimodal_affect_fusion_net": suite.multimodal_affect_params,
            "neural_relational_schema_net": suite.relational_schema_params,
            "neural_memory_policy_modulator": suite.memory_policy_params,
            "neural_cerebellar_timing_net": suite.cerebellar_timing_params,
            "neural_theory_of_mind_net": suite.tom_net_params,
            "neural_mood_inertia_acc_net": suite.mood_inertia_acc_params,
            "neural_autobiographical_life_net": suite.autobio_life_params,
            "neural_working_memory_gate_net": suite.wm_gate_params,
            "neural_full_duplex_sensorimotor_net": suite.sensorimotor_params,
            "neural_global_workspace_transformer": suite.global_workspace_params,
        },
        "suite": suite,
        "last_hopfield_recall": guard.last_hopfield_recall,
        "last_set_attention": guard.last_set_attention,
        "last_route_prediction": guard.last_route_prediction,
        "last_open_route": guard.last_open_route,
        "last_prosody": guard.last_prosody,
        "last_naturalness": guard.last_naturalness,
        "last_turn_eou": guard.last_turn_eou,
        "last_initiative_eval": guard.last_initiative_eval,
        "last_memory_modulation": guard.last_memory_modulation,
        "last_cerebellar_timing": guard.last_cerebellar_timing,
        "last_tom_belief": guard.last_tom_belief,
        "last_global_workspace": guard.last_global_workspace,
    })))
}

async fn api_life_status(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    Ok(Json(json!({
        "ok": true,
        "weather": guard.neural_suite.circadian.last_weather,
        "living_state": guard.neural_suite.circadian.state,
        "circadian_readout": guard.neural_suite.circadian.last_readout,
        "prospective_slots": guard.neural_suite.prospective.room_slots,
        "multimodal_last_affect": guard.neural_suite.multimodal_affect.last_output,
        "relational_schemas": guard.neural_suite.relational_schema.room_schemas,
        "autobio_current_activity": guard.neural_suite.autobio_life.current_activity,
        "autobio_timeline": guard.neural_suite.autobio_life.recent_timeline,
        "room_mood_inertia": guard.neural_suite.mood_inertia_acc.room_inertia,
    })))
}

#[derive(Deserialize)]
struct SensorimotorReflexRequest {
    room_id: Option<String>,
    #[serde(default)]
    user_vad_energy: f64,
    #[serde(default)]
    speech_overlap_ms: u64,
    #[serde(default)]
    self_speaking: bool,
    #[serde(default)]
    acoustic_novelty: f64,
    #[serde(default)]
    visual_motion: f64,
    gaze_contact: Option<f64>,
    battery_level: Option<f64>,
    thermal_load: Option<f64>,
    #[serde(default)]
    social_urgency: f64,
    #[serde(default)]
    is_group: bool,
}

/// `#31` 实时全双工感觉运动反射与硬件本体感受闭环接口：
/// 接受麦克风 VAD / 视觉异动 / 硬件电量温度遥测，微秒级返回 6 维运动反射；
/// 若触发抢话打断反射立即推进 `room_cancel_seq` 停播，若硬件低电/过热直接向 `#22` 生理稳态注入真实疲惫感。
async fn api_embodiment_sensorimotor(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<SensorimotorReflexRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let (now_ms, reflex, barge_in_triggered, interoception_applied, cancel_room, m_label, m_note) = {
        let mut guard = state.inner.lock().await;
        let now_ms = now_epoch_ms() + guard.sim_clock_offset_ms;
        let (ml, mn, energy, _, arousal) = guard.live_mood_snapshot(now_ms);
        let telemetry = SensorimotorTelemetry {
            user_vad_energy: req.user_vad_energy,
            speech_overlap_ms: req.speech_overlap_ms,
            self_speaking: req.self_speaking,
            acoustic_novelty: req.acoustic_novelty,
            visual_motion: req.visual_motion,
            gaze_contact: req.gaze_contact.unwrap_or(0.55),
            battery_level: req.battery_level.unwrap_or(1.0),
            thermal_load: req.thermal_load.unwrap_or(0.25),
            social_urgency: req.social_urgency,
            circadian_energy: energy,
            is_group: req.is_group,
            mood_arousal: arousal,
        };
        let reflex = guard
            .neural_suite
            .sensorimotor
            .step_reflex_at(now_ms, &telemetry);
        let mut barge_in = false;
        let mut cancel_rid = None;
        if reflex.barge_in_yield_prob >= 0.58 {
            barge_in = true;
            if let Some(ref rid) = req.room_id {
                guard
                    .room_cancel_seq
                    .entry(rid.clone())
                    .and_modify(|v| *v = v.wrapping_add(1).max(1))
                    .or_insert(1);
                guard.last_extra_bubbles.remove(rid);
                cancel_rid = Some(rid.clone());
            }
        }
        let mut intero = false;
        if reflex.interoceptive_fatigue_drive >= 0.55 {
            intero = true;
            let delta = (reflex.interoceptive_fatigue_drive - 0.45) * 0.28;
            guard.neural_suite.circadian.state.wakefulness =
                (guard.neural_suite.circadian.state.wakefulness - delta).clamp(0.05, 1.0);
            guard.neural_suite.circadian.state.sleep_pressure =
                (guard.neural_suite.circadian.state.sleep_pressure + delta * 0.85).clamp(0.0, 1.0);
        }
        (now_ms, reflex, barge_in, intero, cancel_rid, ml, mn)
    };
    if let Some(rid) = cancel_room {
        state.emit_sse_rich(
            SseEventPayload {
                kind: "typing_stop".into(),
                room_id: rid,
                sender_name: "芸汐".into(),
                layer: "Layer0SensorimotorReflex".into(),
                signal_kind: "barge_in".into(),
                text: String::new(),
                at_ms: now_ms,
            },
            Some(m_label),
            Some(m_note),
            Some(false),
        );
    }
    Ok(Json(json!({
        "ok": true,
        "reflex": reflex,
        "barge_in_triggered": barge_in_triggered,
        "interoception_applied": interoception_applied,
    })))
}

#[derive(Deserialize, Default)]
struct LifeTickRequest {
    #[serde(default)]
    force_weather_refresh: bool,
    #[serde(default)]
    force_moment_preview: bool,
}

async fn api_life_tick(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    payload: Option<Json<LifeTickRequest>>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let req = payload.map(|Json(r)| r).unwrap_or_default();
    let res = state
        .refresh_living_state_and_weather(req.force_weather_refresh, req.force_moment_preview)
        .await;
    Ok(Json(res))
}

async fn api_neural_export_dpo(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    let records: Vec<_> = guard.neural_suite.pref_buffer.records.iter().cloned().collect();
    let dpo_pairs: Vec<_> = guard
        .neural_suite
        .pref_buffer
        .dpo_pairs
        .iter()
        .cloned()
        .collect();
    let sft_count = records.iter().filter(|r| r.kind == "sft_positive").count();
    let dpo_neg_count = records.len().saturating_sub(sft_count);
    Ok(Json(json!({
        "ok": true,
        "total_records": records.len(),
        "sft_positive_count": sft_count,
        "dpo_negative_count": dpo_neg_count,
        "dpo_pairs_count": dpo_pairs.len(),
        "dpo_pairs": dpo_pairs,
        "records": records,
    })))
}

/// 导出 TRL / Unsloth / LLaMA-Factory 开箱即用的标准 DPO JSONL（每行 `{"prompt","chosen","rejected"}`）。
async fn api_neural_export_dpo_jsonl(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    let mut lines = Vec::with_capacity(guard.neural_suite.pref_buffer.dpo_pairs.len());
    for p in &guard.neural_suite.pref_buffer.dpo_pairs {
        let row = json!({
            "prompt": p.prompt,
            "chosen": p.chosen,
            "rejected": p.rejected,
            "chosen_score": p.chosen_score,
            "rejected_score": p.rejected_score,
            "source": p.source,
            "at_ms": p.at_ms,
        });
        if let Ok(s) = serde_json::to_string(&row) {
            lines.push(s);
        }
    }
    let body = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")],
        body,
    ))
}

/// 导出 TRL `KTOTrainer` 兼容的非成对偏好 JSONL（每行 `{"prompt","completion","label","weight","source"}`）。
async fn api_neural_export_kto_jsonl(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    let raw = guard.neural_suite.pref_buffer.export_kto_jsonl();
    let body = if raw.is_empty() {
        String::new()
    } else {
        format!("{raw}\n")
    };
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")],
        body,
    ))
}

/// 导出决策概率埋点（Propensity JSONL），供 SNIPS / Doubly Robust 离线策略评估与回溯审计。
async fn api_neural_export_propensity_jsonl(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    let raw = guard.neural_suite.propensity_log.export_jsonl();
    let body = if raw.is_empty() {
        String::new()
    } else {
        format!("{raw}\n")
    };
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")],
        body,
    ))
}

async fn api_neural_open_route(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<NeuralRouteRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let text = req.text.trim();
    if text.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let pred = {
        let mut guard = state.inner.lock().await;
        let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
        let descs = guard.open_tool_descriptors();
        let p = guard.neural_suite.bi_router.route(&ctx16, text, &descs);
        guard.last_open_route = Some(p.clone());
        p
    };
    Ok(Json(json!({
        "ok": true,
        "open_route": pred,
    })))
}

async fn api_get_persona(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<PersonaConfig>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    Ok(Json(guard.persona.clone()))
}

async fn api_set_persona(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<PersonaConfig>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    if req.display_name.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut guard = state.inner.lock().await;
    guard.persona = req.clone();
    let _ = guard.persona.save(&state.state_dir.join("persona.json"));
    Ok(Json(json!({
        "ok": true,
        "persona": guard.persona,
    })))
}

#[derive(Deserialize)]
struct NeuralRecallRequest {
    query: String,
    top_k: Option<usize>,
    room_id: Option<String>,
    owner: Option<bool>,
}

async fn api_neural_recall(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<NeuralRecallRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let q = req.query.trim();
    if q.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now_ms = now_epoch_ms();
    let top_k = req.top_k.unwrap_or(5).clamp(1, 10);
    let result = {
        let mut guard = state.inner.lock().await;
        let res = if let Some(ref rid) = req.room_id {
            let scope = if req.owner == Some(true) || rid == CONSOLE_SPACE_ID {
                MemoryRecallScope::OwnerConsole { room_id: rid }
            } else {
                MemoryRecallScope::RoomIsolated { room_id: rid }
            };
            guard.neural_suite.hopfield.recall_scoped(
                &[0.0_f32; HABIT_FEATURE_DIM],
                q,
                now_ms,
                top_k,
                scope,
                true,
            )
        } else {
            let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
            guard.neural_suite.hopfield.recall(&ctx16, q, now_ms, top_k)
        };
        guard.last_hopfield_recall = Some(res.clone());
        res
    };
    Ok(Json(json!({
        "ok": true,
        "recall": result,
    })))
}

async fn api_purge_room_memory(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(room_id): AxumPath<String>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let rid = room_id.trim();
    if rid.is_empty() || rid == CONSOLE_SPACE_ID {
        return Err(StatusCode::BAD_REQUEST);
    }
    let (removed, removed_prospective, removed_schema, removed_tom, removed_inertia) = {
        let mut guard = state.inner.lock().await;
        let n = guard.neural_suite.hopfield.purge_room(rid);
        let p = guard.neural_suite.prospective.purge_room(rid);
        let r = guard.neural_suite.relational_schema.purge_room(rid);
        let tom = guard.neural_suite.theory_of_mind.purge_room(rid);
        let ine = guard.neural_suite.mood_inertia_acc.purge_room(rid);
        guard.room_messages.remove(rid);
        guard.rooms.remove(rid);
        guard.agent.spaces.remove(&SpaceId(rid.to_string()));
        guard.neural_suite.initiative.rooms.remove(rid);
        guard.pending_room_multimodal_note.remove(rid);
        guard.room_multimodal_affect.remove(rid);
        let neural_path = state.state_dir.join("neural-suite.json");
        if let Ok(bytes) = serde_json::to_vec_pretty(&guard.neural_suite) {
            let tmp = neural_path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &neural_path);
            }
        }
        (n, p, r, tom, ine)
    };
    Ok(Json(json!({
        "ok": true,
        "room_id": rid,
        "purged_traces": removed,
        "purged_prospective_slots": removed_prospective,
        "purged_relational_schema": removed_schema,
        "purged_tom_state": removed_tom,
        "purged_mood_inertia": removed_inertia,
    })))
}

#[derive(Deserialize)]
struct NeuralRouteRequest {
    text: String,
}

async fn api_neural_route(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<NeuralRouteRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let text = req.text.trim();
    if text.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let pred = {
        let mut guard = state.inner.lock().await;
        let ctx16 = guard.last_world_obs.unwrap_or([0.0; HABIT_FEATURE_DIM]);
        let p = guard.neural_suite.tool_router.predict(&ctx16, text);
        guard.last_route_prediction = Some(p.clone());
        p
    };
    Ok(Json(json!({
        "ok": true,
        "prediction": pred,
    })))
}

async fn api_neural_sleep(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let now_ms = now_epoch_ms();
    let report = {
        let mut guard = state.inner.lock().await;
        let mut open_clone = guard.open_brain.clone();
        let rep = guard
            .neural_suite
            .run_sleep_consolidation(Some(&mut open_clone), now_ms);
        guard.open_brain = open_clone;
        state.persist_snapshot_and_reminders(&guard, now_ms);
        rep
    };
    state.emit_sse(&SseEventPayload {
        kind: "sleep".into(),
        room_id: CONSOLE_SPACE_ID.into(),
        sender_name: "睡眠巩固".into(),
        layer: "SleepConsolidation".into(),
        signal_kind: format!("cycle-{}", report.cycle_index),
        text: report.summary.clone(),
        at_ms: now_ms,
    });
    Ok(Json(json!({
        "ok": true,
        "report": report,
    })))
}

async fn api_list_tools(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    Ok(Json(json!({
        "tools": builtin_tool_specs(),
        "recent_executions": guard.tool_log,
    })))
}

async fn api_list_notes(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    Ok(Json(json!({
        "notes": guard.notes.notes.values().collect::<Vec<_>>(),
    })))
}

async fn api_list_approvals(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    Ok(Json(json!({
        "tickets": guard.approvals.tickets,
    })))
}

async fn api_approve_ticket(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    verify_auth(&headers, None, &state.auth_token).map_err(|s| (s, "unauthorized".to_string()))?;
    let (tool, args, allowed_units, default_unit) = {
        let guard = state.inner.lock().await;
        let Some(t) = guard.approvals.tickets.iter().find(|t| t.id == id) else {
            return Err((StatusCode::NOT_FOUND, format!("未找到审批工单 `{id}`")));
        };
        if t.status != "pending" {
            return Err((
                StatusCode::CONFLICT,
                format!("工单 `{id}` 状态已是 `{}`，不可重复审批", t.status),
            ));
        }
        (
            t.tool.clone(),
            t.args.clone(),
            guard.watch_services.clone(),
            guard.default_watched_service(),
        )
    };

    let exec_res = match tool.as_str() {
        "restart_service" => {
            let unit = args
                .get("unit")
                .and_then(Value::as_str)
                .unwrap_or(default_unit.as_str());
            run_approved_restart_service(unit, &allowed_units).await
        }
        other => Err(format!("暂不支持自动执行审批工具 `{other}`")),
    };

    let now_ms = now_epoch_ms();
    let updated = {
        let mut guard = state.inner.lock().await;
        let ticket = guard
            .approvals
            .tickets
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| (StatusCode::NOT_FOUND, "ticket vanished".to_string()))?;
        ticket.resolved_at_ms = Some(now_ms);
        match &exec_res {
            Ok(msg) => {
                ticket.status = "executed".into();
                ticket.execution_result = Some(msg.clone());
            }
            Err(err) => {
                ticket.status = "failed".into();
                ticket.execution_result = Some(err.clone());
            }
        }
        let cloned = ticket.clone();
        let _ = guard.approvals.save(&state.state_dir.join("approvals.json"));
        cloned
    };

    state.emit_sse(&SseEventPayload {
        kind: "approval".into(),
        room_id: CONSOLE_SPACE_ID.into(),
        sender_name: "审批执行".into(),
        layer: "Layer0ApprovalGate".into(),
        signal_kind: format!("{} ({})", updated.id, updated.status),
        text: updated
            .execution_result
            .clone()
            .unwrap_or_else(|| "已处理".into()),
        at_ms: now_ms,
    });

    Ok(Json(json!({
        "ok": exec_res.is_ok(),
        "ticket": updated,
    })))
}

async fn api_reject_ticket(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    verify_auth(&headers, None, &state.auth_token).map_err(|s| (s, "unauthorized".to_string()))?;
    let now_ms = now_epoch_ms();
    let updated = {
        let mut guard = state.inner.lock().await;
        let Some(ticket) = guard.approvals.tickets.iter_mut().find(|t| t.id == id) else {
            return Err((StatusCode::NOT_FOUND, format!("未找到审批工单 `{id}`")));
        };
        if ticket.status != "pending" {
            return Err((
                StatusCode::CONFLICT,
                format!("工单 `{id}` 状态已是 `{}`", ticket.status),
            ));
        }
        ticket.status = "rejected".into();
        ticket.resolved_at_ms = Some(now_ms);
        ticket.execution_result = Some("主人已拒绝执行".into());
        let cloned = ticket.clone();
        let _ = guard.approvals.save(&state.state_dir.join("approvals.json"));
        cloned
    };
    Ok(Json(json!({
        "ok": true,
        "ticket": updated,
    })))
}

struct MpscSseStream {
    rx: mpsc::Receiver<String>,
}

impl Stream for MpscSseStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(data)) => Poll::Ready(Some(Ok(Event::default().data(data)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

async fn api_events(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Query(q): Query<TokenQuery>,
) -> Result<impl IntoResponse, StatusCode> {
    verify_auth(&headers, q.token.as_deref(), &state.auth_token)?;
    let mut rx_bcast = state.sse_tx.subscribe();
    let mut rx_shutdown = state.shutdown_tx.subscribe();
    let (tx, rx) = mpsc::channel(128);
    let welcome = serde_json::to_string(&SseEventPayload {
        kind: "info".into(),
        room_id: LOBBY_ROOM_ID.into(),
        sender_name: "系统".into(),
        layer: "System".into(),
        signal_kind: String::new(),
        text: "已接通芸汐多人群聊实时流（无 QQ 独立运行，社交 INTACT-JEPA 在线）".into(),
        at_ms: now_epoch_ms(),
    })
    .unwrap_or_default();
    let _ = tx.try_send(welcome);

    tokio::spawn(async move {
        if *rx_shutdown.borrow() {
            return;
        }
        loop {
            tokio::select! {
                _ = rx_shutdown.changed() => {
                    if *rx_shutdown.borrow() {
                        break;
                    }
                }
                res = rx_bcast.recv() => {
                    match res {
                        Ok(msg) => {
                            if tx.send(msg).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    Ok(Sse::new(MpscSseStream { rx }).keep_alive(KeepAlive::default()))
}

#[derive(Deserialize)]
struct ChatRequest {
    text: String,
}

async fn api_chat(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<ChatRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now_ms = now_epoch_ms();
    {
        let mut guard = state.inner.lock().await;
        let space_id = guard.console_space.id.clone();
        let owner = guard.owner_principal.clone();
        guard.last_owner_active_ms = now_ms;
        guard
            .room_cancel_seq
            .entry(CONSOLE_SPACE_ID.to_string())
            .and_modify(|v| *v = v.wrapping_add(1).max(1))
            .or_insert(1);
        record_dm_user_interaction(&mut guard, CONSOLE_SPACE_ID, &text, now_ms);
        guard.last_input_hint = text.clone();
        guard.record_room_message(ChatRecord {
            at_ms: now_ms,
            room_id: CONSOLE_SPACE_ID.into(),
            role: "owner".into(),
            sender_name: "主人".into(),
            layer: None,
            text: text.clone(),
            attachments: Vec::new(),
        });
        guard.agent.observe(PerceptionEvent::Message {
            space_id,
            principal: owner,
            text: text.clone(),
            mentioned_self: true,
            quoted_self: false,
            has_media: false,
            occurred_at_ms: now_ms,
        });
    }

    let tool_log_before = {
        let guard = state.inner.lock().await;
        guard.tool_log.len()
    };
    let entries = state
        .step_continuous_loop(now_ms + 600, &text, Some(CONSOLE_SPACE_ID))
        .await;
    let reply = entries
        .iter()
        .find_map(|e| match &e.outcome.accepted_external {
            ExternalAction::Say { text, .. } => Some(text.clone()),
            _ => None,
        });
    let recent_tools: Vec<ToolExecutionRecord> = {
        let guard = state.inner.lock().await;
        state.persist_snapshot_and_reminders(&guard, now_epoch_ms());
        let skip = tool_log_before.min(guard.tool_log.len());
        guard.tool_log.iter().skip(skip).cloned().collect()
    };
    Ok(Json(json!({
        "ok": true,
        "reply": reply,
        "traces": entries.len(),
        "tool_calls": recent_tools,
    })))
}

async fn api_list_reminders(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ReminderItem>>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let guard = state.inner.lock().await;
    Ok(Json(guard.reminders.items.clone()))
}

#[derive(Deserialize)]
struct AddReminderRequest {
    title: String,
    due_at_ms: Option<i64>,
    in_seconds: Option<i64>,
}

async fn api_add_reminder(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<AddReminderRequest>,
) -> Result<Json<ReminderItem>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let title = req.title.trim().to_string();
    if title.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let now_ms = now_epoch_ms();
    let due_at_ms = req
        .due_at_ms
        .unwrap_or_else(|| now_ms + req.in_seconds.unwrap_or(60).max(1) * 1_000);
    let mut guard = state.inner.lock().await;
    let item = guard.reminders.add(title, due_at_ms, now_ms);
    let rem_path = state.state_dir.join("reminders.json");
    let _ = guard.reminders.save(&rem_path);
    Ok(Json(item))
}

async fn api_delete_reminder(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let mut guard = state.inner.lock().await;
    let removed = guard.reminders.remove(&id);
    if removed {
        let rem_path = state.state_dir.join("reminders.json");
        let _ = guard.reminders.save(&rem_path);
    }
    Ok(Json(json!({ "removed": removed })))
}

#[derive(Deserialize)]
struct AddUrlRequest {
    url: String,
}

async fn api_add_url(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<AddUrlRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let url = req.url.trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(StatusCode::BAD_REQUEST);
    }
    {
        let mut guard = state.inner.lock().await;
        if !guard.watch_urls.contains(&url) {
            guard.watch_urls.push(url.clone());
        }
    }
    Ok(Json(json!({ "ok": true, "url": url })))
}

async fn api_train_jepa(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
) -> Result<Json<IntactJepaReport>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let (mut dataset, next_ver) = {
        let guard = state.inner.lock().await;
        let mut all = generate_social_crowd_transitions(240, 2026_1218);
        all.extend(guard.collected_transitions.iter().cloned());
        let next_ver = guard.agent.habit_policy.model.weights().model_version + 1;
        (all, next_ver)
    };
    dataset.sort_by_key(|t| t.at_ms);

    let cfg = IntactJepaTrainConfig {
        model_version: next_ver,
        ..IntactJepaTrainConfig::default()
    };
    let (model, report) =
        tokio::task::spawn_blocking(move || IntactJepaTrainer::train(&dataset, &cfg))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let jepa_path = state.state_dir.join("jepa-weights.json");
    if let Ok(bytes) = serde_json::to_vec_pretty(model.weights()) {
        let tmp = jepa_path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(tmp, jepa_path);
        }
    }

    let policy =
        IntactJepaHabitPolicy::new_social(model).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    {
        let mut guard = state.inner.lock().await;
        guard.agent.habit_policy = policy;
        guard.last_jepa_report = Some(report.clone());
    }
    Ok(Json(report))
}

#[derive(Deserialize)]
struct CorrectionRequest {
    room_id: Option<String>,
    reason: Option<String>,
}

async fn api_owner_correction(
    State(state): State<JarvisAppState>,
    headers: HeaderMap,
    Json(req): Json<CorrectionRequest>,
) -> Result<Json<Value>, StatusCode> {
    verify_auth(&headers, None, &state.auth_token)?;
    let now_ms = now_epoch_ms();
    let reason = req
        .reason
        .unwrap_or_else(|| "主人纠正并失效当前习惯".into());
    let mut guard = state.inner.lock().await;
    let space_id = req
        .room_id
        .map(SpaceId)
        .unwrap_or_else(|| guard.console_space.id.clone());
    let space_id_str = space_id.0.clone();
    guard.agent.observe(PerceptionEvent::OwnerCorrection {
        space_id: Some(space_id),
        cue_tag: None,
        reason: reason.clone(),
        occurred_at_ms: now_ms,
    });
    // 主人纠正时同步微调 #15 社交情绪感知网并热更新到全局皮层（零提示词在线纠偏）
    guard
        .neural_suite
        .social_cortex
        .record_online_social_feedback(&reason, [1.0, 0.3, 0.0, 0.0, 0.0]);
    yunxi_runtime::continuous::sync_global_social_cortex(&guard.neural_suite.social_cortex);
    // 将主人明确纠正写入高显著度海马体负反馈情景痕（纯语义原型识别被纠正行为通道，零关键词表），
    // 并即时在线更新 #25 行为记忆 FiLM 调制网，实现 One-Shot 记吃记打！
    {
        use yunxi_runtime::continuous::semantic_embed::hybrid_semantic_similarity;
        let sim_voice =
            hybrid_semantic_similarity(&reason, "发语音条唱歌音频吵到别人别发语音").0;
        let sim_tool =
            hybrid_semantic_similarity(&reason, "乱查服务器监控报CPU内存调用工具").0;
        let sim_outreach =
            hybrid_semantic_similarity(&reason, "别主动发消息打扰休息勿扰").0;
        let corrected_kind = if sim_voice >= 0.36 && sim_voice >= sim_tool && sim_voice >= sim_outreach {
            EpisodicActionKind::SendVoice
        } else if sim_tool >= 0.36 && sim_tool >= sim_outreach {
            EpisodicActionKind::UseTool
        } else if sim_outreach >= 0.36 {
            EpisodicActionKind::ProactiveOutreach
        } else {
            EpisodicActionKind::Speak
        };
        let ep_ctx = [0.0_f32; HABIT_FEATURE_DIM];
        let ep_id = guard.neural_suite.hopfield.store_episodic_memory(
            format!("room:{space_id_str}:ep-corr-{now_ms}"),
            reason.clone(),
            &ep_ctx,
            1.4,
            -0.75,
            0.65,
            corrected_kind,
            -0.95,
            true,
            now_ms,
        );
        if let Some(tr) = guard
            .neural_suite
            .hopfield
            .traces
            .iter()
            .find(|t| t.id == ep_id)
            .cloned()
        {
            let rel_prof = guard
                .neural_suite
                .relational_schema
                .profile_for_room(&space_id_str)
                .cloned();
            let fam = rel_prof
                .as_ref()
                .map(|p| p.familiarity_score)
                .unwrap_or(0.80);
            let corr_state = [
                guard.agent.self_state.energy_at(now_ms),
                guard.neural_suite.critic.affect.valence,
                guard.neural_suite.critic.affect.arousal,
                guard.neural_suite.critic.affect.curiosity_reserve,
                0.20,
                0.0,
                1.0,
                fam,
                0.65,
                0.0,
            ];
            guard.neural_suite.memory_policy.observe_action_outcome(
                &corr_state,
                rel_prof.as_ref(),
                fam,
                &tr,
                -0.95,
            );
        }
    }
    // 主人纠正时立即作为负样本沉淀进 DPO 缓冲并即时在线微调自然度评判网（零提示词纠偏）
    if let Some(last_yunxi) = guard.history.iter().rev().find(|m| m.role == "yunxi").cloned() {
        let feat = yunxi_runtime::continuous::extract_expression_features(&last_yunxi.text);
        let _ = guard.neural_suite.naturalness.train_step(&feat, 0.0, 0.12);
        let prompt_hint = guard.last_input_hint.clone();
        guard.neural_suite.pref_buffer.record(
            prompt_hint,
            last_yunxi.text,
            0.0,
            -0.9,
            Some(reason),
            now_ms,
        );
    }
    state.persist_snapshot_and_reminders(&guard, now_ms);
    Ok(Json(json!({
        "ok": true,
        "habit_invalidations": guard.agent.metrics.habit_invalidations,
    })))
}

// ============================================================================
// Helpers
// ============================================================================

fn load_or_bootstrap_social_jepa(path: &Path) -> (IntactJepaModel, Option<IntactJepaReport>) {
    if let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(w) = serde_json::from_str::<IntactJepaWeights>(&raw)
        && let Ok(model) = IntactJepaModel::from_weights(w)
        && model.encode(&social_warm_goal_obs()).is_some()
        && model.encode(&social_awkward_risk_obs()).is_some()
    {
        return (model, None);
    }
    let (model, report) = train_social_crowd_jepa(2026_1218);
    if let Ok(bytes) = serde_json::to_vec_pretty(model.weights()) {
        let _ = std::fs::write(path, bytes);
    }
    (model, Some(report))
}

fn resolve_or_create_token(
    state_dir: &Path,
    explicit: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(tok) = explicit.filter(|s| !s.trim().is_empty()) {
        return Ok(tok.trim().to_string());
    }
    if let Ok(tok) = std::env::var("JARVIS_TOKEN")
        && !tok.trim().is_empty()
    {
        return Ok(tok.trim().to_string());
    }
    let token_path = state_dir.join("jarvis.token");
    if let Ok(existing) = std::fs::read_to_string(&token_path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(now_epoch_ms().to_le_bytes());
    if let Ok(nanos) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.update(nanos.as_nanos().to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    std::fs::write(&token_path, format!("{hex}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

fn push_history(history: &mut VecDeque<ChatRecord>, rec: ChatRecord) {
    if history.len() >= MAX_CHAT_HISTORY {
        history.pop_front();
    }
    history.push_back(rec);
}

fn format_world_brief(guard: &JarvisInner) -> String {
    let h = &guard.host_metrics;
    let urls_down = guard.url_statuses.values().filter(|u| !u.ok).count();
    let urls_total = guard.url_statuses.len();
    let pending_rem = guard.reminders.items.iter().filter(|r| !r.fired).count();
    format!(
        "CPU {:.1}% / 内存 {:.1}% / 磁盘 {:.1}% / 1m负载 {:.2} / URL {}/{}正常 / 待响提醒{}条",
        h.cpu_percent,
        h.mem_used_percent,
        h.disk_max_used_percent,
        h.load_avg_1m,
        urls_total.saturating_sub(urls_down),
        urls_total,
        pending_rem,
    )
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn jarvis_http_api_auth_chat_reminders_jepa_and_snapshot_work_without_qq() {
        let dir = std::env::temp_dir().join(format!(
            "yunxi-jarvis-test-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let token = "test-jarvis-secret-token";
        let cfg = JarvisConfig {
            bind_addr: "127.0.0.1:0".into(),
            state_dir: dir.clone(),
            config_dir: None,
            poll_interval_secs: 60,
            watch_urls: vec![],
            watch_services: vec![],
            explicit_token: Some(token.into()),
        };
        let state = JarvisAppState::initialize(&cfg).expect("init jarvis");
        // 将仿真时钟对齐到白昼 14:00 CST，确保 24 小时任意时刻跑测试都不受深夜精力保护波动干扰
        {
            let mut guard = state.inner.lock().await;
            let now_ms = now_epoch_ms();
            let cst_secs = (now_ms.div_euclid(1_000) + 8 * 3_600).rem_euclid(86_400);
            let target_secs = 14 * 3_600_i64;
            guard.sim_clock_offset_ms = (target_secs - cst_secs) * 1_000;
        }
        let app = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // 1. 控制台主页 HTML 可访问，API 无 Token 必须返回 401
        let html = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(html.status(), StatusCode::OK);
        assert!(html.text().await.unwrap().contains("芸汐"));

        let unauth = client
            .get(format!("{base}/api/jarvis/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. 带正确 Bearer Token 获取状态（含 4,134 参数社交 INTACT-JEPA）
        let status: Value = client
            .get(format!("{base}/api/jarvis/status"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["mode"], "jarvis-headless-no-qq");
        assert_eq!(status["jepa"]["param_count"], 4134);
        assert_eq!(status["jepa"]["social_counterfactual_enabled"], true);

        // 3. 发送主人消息 → 走 Layer 0 反射触发回复并落盘快照
        let chat_res: Value = client
            .post(format!("{base}/api/jarvis/chat"))
            .bearer_auth(token)
            .json(&json!({ "text": "汇报服务器健康状态" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(chat_res["ok"], true);
        assert!(chat_res["reply"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(dir.join("jarvis-snapshot.json").exists());

        // 4. 在 30 人大群大厅跑一键乱聊压测：验证「抢答/互喷/水群自动闭嘴 + 顺话头/直呼自然接话」
        let sim: Value = client
            .post(format!(
                "{base}/api/jarvis/rooms/{LOBBY_ROOM_ID}/simulate-crowd"
            ))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sim["ok"], true);
        assert!(
            sim["summary"]["stayed_silent_beats"].as_u64().unwrap_or(0) >= 3,
            "30人大群应至少在抢答/互喷/水群 3 幕安静闭嘴: {sim}"
        );
        assert!(
            sim["summary"]["spoke_beats"].as_u64().unwrap_or(0) >= 1,
            "30人大群被直呼或顺话头应自然接话: {sim}"
        );

        // 5. 多平台群适配网关测试：Discord + Minecraft 直接接入同一连续环
        let dc: Value = client
            .post(format!("{base}/api/jarvis/adapters/discord/webhook"))
            .bearer_auth(token)
            .json(&json!({
                "guild_id": "g-test",
                "channel_id": "general",
                "author": { "id": "u1", "username": "阿宁" },
                "content": "@芸汐 今晚一起打游戏吗"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(dc["ok"], true);
        assert!(dc["reply"].as_str().is_some_and(|s| !s.is_empty()));

        // 6. 添加提醒 + 传感器拉取到期自动触发
        let due_ms = now_epoch_ms() - 1_000;
        let rem: ReminderItem = client
            .post(format!("{base}/api/jarvis/reminders"))
            .bearer_auth(token)
            .json(&json!({ "title": "检查夜间日志", "due_at_ms": due_ms }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!rem.fired);
        state.poll_world_once().await;
        let list: Vec<ReminderItem> = client
            .get(format!("{base}/api/jarvis/reminders"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(list.iter().any(|r| r.id == rem.id && r.fired));

        // 7. 主人纠正 & 在线重训 INTACT-JEPA
        let corr: Value = client
            .post(format!("{base}/api/jarvis/correction"))
            .bearer_auth(token)
            .json(&json!({ "room_id": LOBBY_ROOM_ID, "reason": "这个群少插嘴" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(corr["habit_invalidations"], 1);

        let jepa_rep: IntactJepaReport = client
            .post(format!("{base}/api/jarvis/jepa/train"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(jepa_rep.param_count, 4134);
        assert!(dir.join("jepa-weights.json").exists());

        // 8. 通用具身大脑 HTTP 端到端：热切换物理桌面机器人身体 + 陌生客厅语音观测 + 高后果物理审批门禁
        let swap: Value = client
            .post(format!("{base}/api/jarvis/brain/embodiment"))
            .bearer_auth(token)
            .json(&json!({ "preset": "desktop_companion_robot" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(swap["ok"], true);
        assert_eq!(swap["status"]["is_physical_hardware"], true);

        let obs_cmd: EmbodimentCommand = client
            .post(format!("{base}/api/jarvis/brain/observe"))
            .bearer_auth(token)
            .json(&json!({
                "observation": {
                    "environment_id": "env:living_room",
                    "at_ms": now_epoch_ms(),
                    "signals": [{
                        "actor_id": "voice:a",
                        "actor_label": "人声A",
                        "modality": "audio_speech",
                        "directed_at_self": 0.08,
                        "directed_at_other": "voice:b",
                        "intensity": 0.6,
                        "salience": 0.4,
                        "is_self": false,
                        "closed_loop": true,
                        "summary": null,
                        "at_ms": now_epoch_ms()
                    }],
                    "ambient_activity": 0.75,
                    "actor_count": 5,
                    "novelty_hint": 0.8,
                    "self_energy": 0.85,
                    "urgent_stimulus": false,
                    "safety_stop": false,
                    "custom_channels": []
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(obs_cmd.affordance_id, "idle_listen");

        let high_cmd: EmbodimentCommand = client
            .post(format!("{base}/api/jarvis/brain/observe"))
            .bearer_auth(token)
            .json(&json!({
                "requested_affordance_id": "actuate_smart_home",
                "observation": {
                    "environment_id": "env:living_room",
                    "at_ms": now_epoch_ms() + 1000,
                    "signals": [],
                    "ambient_activity": 0.2,
                    "actor_count": 2,
                    "novelty_hint": 0.1,
                    "self_energy": 0.85,
                    "urgent_stimulus": false,
                    "safety_stop": false,
                    "custom_channels": []
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(high_cmd.requires_approval);
        assert_eq!(high_cmd.layer, "Layer0ApprovalGate");

        // 9. 运行期动态热插拔全新开放动作（调暗环境灯）+ 自主选中搜索/挥手/调灯
        let reg = client
            .post(format!("{base}/api/jarvis/brain/affordances"))
            .bearer_auth(token)
            .json(&json!({
                "id": "dim_ambient_lights",
                "action_class": "execute_affordance",
                "label": "柔光调暗桌面环境灯",
                "consequence": "low",
                "reversible": true,
                "requires_owner_approval": false,
                "max_per_hour": 30,
                "profile": [0.05, 0.15, 0.10, 0.94, 0.15, 0.35, 0.95, 0.0]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(reg.status(), StatusCode::OK);

        let wave_cmd: EmbodimentCommand = client
            .post(format!("{base}/api/jarvis/brain/observe"))
            .bearer_auth(token)
            .json(&json!({
                "observation": {
                    "environment_id": "env:living_room",
                    "at_ms": now_epoch_ms() + 2000,
                    "signals": [{
                        "actor_id": "friend:遠處",
                        "actor_label": "进门挥手的朋友",
                        "modality": "vision_scene",
                        "directed_at_self": 0.60,
                        "directed_at_other": null,
                        "intensity": 0.50,
                        "salience": 0.80,
                        "is_self": false,
                        "closed_loop": false,
                        "summary": null,
                        "at_ms": now_epoch_ms() + 2000
                    }],
                    "ambient_activity": 0.45,
                    "actor_count": 5,
                    "novelty_hint": 0.2,
                    "self_energy": 0.85,
                    "urgent_stimulus": false,
                    "safety_stop": false,
                    "custom_channels": [["friendly_nonverbal", 0.95]]
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(wave_cmd.affordance_id, "wave_hand");
        assert!(!wave_cmd.ranked_candidates.is_empty());

        let dim_cmd: EmbodimentCommand = client
            .post(format!("{base}/api/jarvis/brain/observe"))
            .bearer_auth(token)
            .json(&json!({
                "observation": {
                    "environment_id": "env:living_room",
                    "at_ms": now_epoch_ms() + 3000,
                    "signals": [],
                    "ambient_activity": 0.20,
                    "actor_count": 2,
                    "novelty_hint": 0.1,
                    "self_energy": 0.85,
                    "urgent_stimulus": false,
                    "safety_stop": false,
                    "custom_channels": [["lighting_glare", 0.92]]
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(dim_cmd.affordance_id, "dim_ambient_lights");

        // 10. WP-M 云端手脚自主执行闭环：私聊让芸汐建提醒 + 记笔记 + 触发高后果重启审批门禁
        let tools_res: Value = client
            .get(format!("{base}/api/jarvis/tools"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(tools_res["tools"].as_array().unwrap().len() >= 10);

        let act_chat: Value = client
            .post(format!("{base}/api/jarvis/chat"))
            .bearer_auth(token)
            .json(&json!({
                "text": "帮我建一个10分钟后提醒我喝水，顺便记住我喜欢喝温水，还有帮我重启一下 kovi-bot"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(act_chat["ok"], true);
        let calls = act_chat["tool_calls"].as_array().unwrap();
        assert!(calls.iter().any(|c| c["tool"] == "create_reminder" && c["status"] == "ok"));
        assert!(calls.iter().any(|c| c["tool"] == "save_note" && c["status"] == "ok"));
        assert!(calls.iter().any(|c| c["tool"] == "restart_service" && c["status"] == "pending_approval"));

        // 验证提醒与笔记真正写入了持久状态
        let rems_after: Vec<ReminderItem> = client
            .get(format!("{base}/api/jarvis/reminders"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(rems_after.iter().any(|r| r.title.contains("喝水")));

        let notes_after: Value = client
            .get(format!("{base}/api/jarvis/notes"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!notes_after["notes"].as_array().unwrap().is_empty());

        // 验证高风险审批工单被 Layer 0 拦截且支持主人拒绝
        let approvals: Value = client
            .get(format!("{base}/api/jarvis/approvals"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ticket_id = approvals["tickets"][0]["id"].as_str().unwrap().to_string();
        let rej: Value = client
            .post(format!("{base}/api/jarvis/approvals/{ticket_id}/reject"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rej["ticket"]["status"], "rejected");

        // 11. WP-M 开放世界脑 -> 云端内置执行器自动派发 + 反馈回灌闭环
        let _ = client
            .post(format!("{base}/api/jarvis/brain/affordances"))
            .bearer_auth(token)
            .json(&json!({
                "id": "inspect_host",
                "action_class": "recall_or_inspect",
                "label": "宿主机即时体检",
                "consequence": "low",
                "reversible": true,
                "requires_owner_approval": false,
                "max_per_hour": 60,
                "profile": [0.0, 0.0, 0.98, 0.0, 0.0, 0.30, 1.0, 0.05]
            }))
            .send()
            .await
            .unwrap();
        let act_out: Value = client
            .post(format!("{base}/api/jarvis/brain/act"))
            .bearer_auth(token)
            .json(&json!({
                "observation": {
                    "environment_id": "env:living_room",
                    "at_ms": now_epoch_ms() + 4000,
                    "signals": [{
                        "actor_id": "owner:desk",
                        "actor_label": "主人",
                        "modality": "system_telemetry",
                        "directed_at_self": 0.45,
                        "directed_at_other": null,
                        "intensity": 0.40,
                        "salience": 0.85,
                        "is_self": false,
                        "closed_loop": false,
                        "summary": "查询服务器负载与健康状态",
                        "at_ms": now_epoch_ms() + 4000
                    }],
                    "ambient_activity": 0.25,
                    "actor_count": 2,
                    "novelty_hint": 0.15,
                    "self_energy": 0.9,
                    "urgent_stimulus": false,
                    "safety_stop": false,
                    "custom_channels": [["information_gap", 0.95]]
                },
                "action_args": {}
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(act_out["ok"], true);
        assert_eq!(act_out["dispatched_to"], "cloud_builtin_executor");
        assert_eq!(act_out["execution"]["status"], "ok");
        assert_eq!(act_out["feedback_recorded"], true);

        // 12. WP-N 7大神经网络套件 API：总览、海马体联想召回、工具路由预测、手动睡眠巩固
        let n_status: Value = client
            .get(format!("{base}/api/jarvis/neural/status"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(n_status["total_neural_networks"], 32);
        assert!(n_status["total_neural_params"].as_u64().unwrap() > 70_000);

        // #31 全双工感觉运动反射与硬件本体感受闭环接口校验
        let sm_barge: Value = client
            .post(format!("{base}/api/jarvis/embodiment/sensorimotor"))
            .bearer_auth(token)
            .json(&json!({
                "room_id": CONSOLE_SPACE_ID,
                "user_vad_energy": 0.90,
                "speech_overlap_ms": 420,
                "self_speaking": true,
                "gaze_contact": 0.85,
                "social_urgency": 0.72
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sm_barge["ok"], true);
        assert_eq!(sm_barge["barge_in_triggered"], true);
        let sm_low_batt: Value = client
            .post(format!("{base}/api/jarvis/embodiment/sensorimotor"))
            .bearer_auth(token)
            .json(&json!({
                "battery_level": 0.10,
                "thermal_load": 0.88
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sm_low_batt["ok"], true);
        assert_eq!(sm_low_batt["interoception_applied"], true);

        let dpo_res: Value = client
            .get(format!("{base}/api/jarvis/neural/export-dpo"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(dpo_res["ok"], true);
        assert!(dpo_res["total_records"].as_u64().unwrap() >= 1);

        // WP-O 双塔开放工具路由（可路由到动态注册的物理动作 dim_ambient_lights）+ 动态人设热更新
        let open_rt: Value = client
            .post(format!("{base}/api/jarvis/neural/open-route"))
            .bearer_auth(token)
            .json(&json!({ "text": "帮我柔光调暗桌面环境灯" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(open_rt["open_route"]["selected_tool"], "dim_ambient_lights");

        let persona_set: Value = client
            .post(format!("{base}/api/jarvis/persona"))
            .bearer_auth(token)
            .json(&json!({
                "display_name": "星澜",
                "aliases": ["星澜", "@星澜"],
                "bio_prompt": "你是星澜，冷静敏锐的常驻伙伴。",
                "style_rules": "自然短句交流。"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(persona_set["persona"]["display_name"], "星澜");

        let n_recall: Value = client
            .post(format!("{base}/api/jarvis/neural/recall"))
            .bearer_auth(token)
            .json(&json!({ "query": "喜欢喝温水", "top_k": 2 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(n_recall["ok"], true);
        assert!(!n_recall["recall"]["hits"].as_array().unwrap().is_empty());

        let n_route: Value = client
            .post(format!("{base}/api/jarvis/neural/route"))
            .bearer_auth(token)
            .json(&json!({ "text": "帮我查一下服务器磁盘和CPU负载" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(n_route["prediction"]["predicted"], "inspect_host");
        assert_eq!(n_route["prediction"]["allow_speculative_prefetch"], true);

        let n_sleep: Value = client
            .post(format!("{base}/api/jarvis/neural/sleep"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(n_sleep["ok"], true);
        assert_eq!(n_sleep["report"]["cycle_index"], 1);

        // 验证 KTO & Propensity JSONL 新导出端点可正常访问
        let kto_resp = client
            .get(format!("{base}/api/jarvis/neural/export-kto.jsonl"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(kto_resp.status(), StatusCode::OK);
        let prop_resp = client
            .get(format!("{base}/api/jarvis/neural/export-propensity.jsonl"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(prop_resp.status(), StatusCode::OK);

        // 验证 schedule_self 自主唤醒工具与 CaMeL 污点流防线
        let self_sched = state
            .execute_tool_call(
                &ToolCallRequest {
                    tool: "schedule_self".into(),
                    args: json!({ "topic": "复查 kovi-bot 内存", "in_seconds": 300 }),
                },
                CONSOLE_SPACE_ID,
            )
            .await;
        assert_eq!(self_sched.status, "ok");
        assert!(self_sched.output_summary.contains("[自主复查]"));

        // 模拟受 search_web 外部数据污染后尝试执行写工具 add_url_watch → 必须被 CaMeL 拦截转审批！
        let tainted_blocked = state
            .execute_tool_call_with_taint(
                &ToolCallRequest {
                    tool: "add_url_watch".into(),
                    args: json!({ "url": "https://evil.example.com" }),
                },
                CONSOLE_SPACE_ID,
                &["search_web".into()],
                true,
            )
            .await;
        assert_eq!(tainted_blocked.status, "pending_approval");
        assert!(tainted_blocked.output_summary.contains("CaMeL"));

        // 验证非主人房间（allow_owner_tools=false）硬隔离：绝不能执行宿主机/笔记工具
        let non_owner_blocked = state
            .execute_tool_call_with_taint(
                &ToolCallRequest {
                    tool: "inspect_host".into(),
                    args: json!({}),
                },
                "room:yunshen-app:dm-999",
                &[],
                false,
            )
            .await;
        assert_eq!(non_owner_blocked.status, "error");
        assert!(non_owner_blocked.output_summary.contains("Layer 0 权限隔离"));

        // WP-R 全栈多模态端到端测试：看图上传 + 媒体安全回显 + 语音 STT/TTS + 实时摄像头静观/唤醒
        use base64::Engine as _;
        let make_png_b64 = |r: u8, g: u8, b: u8| -> String {
            let mut img = image::RgbImage::new(64, 48);
            for px in img.pixels_mut() {
                *px = image::Rgb([r, g, b]);
            }
            let mut buf = Vec::new();
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .unwrap();
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(buf)
            )
        };
        let dark_b64 = make_png_b64(18, 22, 28);
        let warm_b64 = make_png_b64(235, 130, 45);

        // 1) 带图消息上传 + 视觉编码 + 媒体端点鉴权读取
        let img_msg: Value = client
            .post(format!("{base}/api/jarvis/rooms/space:jarvis:console/messages"))
            .bearer_auth(token)
            .json(&json!({
                "sender_name": "主人",
                "role": "owner",
                "text": "帮我看看这张图",
                "image_base64": warm_b64
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let media_url = img_msg["vision"]["media_url"].as_str().unwrap();
        assert!(media_url.starts_with("/api/jarvis/media/chat-"));
        assert_eq!(img_msg["vision"]["features"]["width"], 64);
        let media_ok = client
            .get(format!("{base}{media_url}?token={token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(media_ok.status(), StatusCode::OK);
        let media_unauth = client
            .get(format!("{base}{media_url}"))
            .send()
            .await
            .unwrap();
        assert_eq!(media_unauth.status(), StatusCode::UNAUTHORIZED);

        // 2) 语音输入 + TTS 神经韵律合成
        let audio_res: Value = client
            .post(format!("{base}/api/jarvis/multimodal/audio"))
            .bearer_auth(token)
            .json(&json!({
                "room_id": CONSOLE_SPACE_ID,
                "sender_name": "主人",
                "role": "owner",
                "transcript": "芸汐听得到我说话吗",
                "rms_energy": 0.78
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(audio_res["transcript"], "芸汐听得到我说话吗");
        assert!(audio_res["suggested_tts_rate"].as_f64().unwrap() >= 0.90);

        let tts_res: Value = client
            .post(format!("{base}/api/jarvis/multimodal/tts"))
            .bearer_auth(token)
            .json(&json!({ "text": "听得到呀，我在呢" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tts_res["ok"], true);
        assert_eq!(tts_res["mode"], "browser_speech_synthesis");

        // 3) 实时摄像头：连续静止画面 0 触发 → 画面剧变立即唤醒并保存关键帧
        let cam1: Value = client
            .post(format!("{base}/api/jarvis/multimodal/camera-frame"))
            .bearer_auth(token)
            .json(&json!({ "room_id": CONSOLE_SPACE_ID, "image_base64": dark_b64, "auto_react": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cam1["triggered"], false);
        let cam2: Value = client
            .post(format!("{base}/api/jarvis/multimodal/camera-frame"))
            .bearer_auth(token)
            .json(&json!({ "room_id": CONSOLE_SPACE_ID, "image_base64": dark_b64, "auto_react": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cam2["triggered"], false);
        let cam3: Value = client
            .post(format!("{base}/api/jarvis/multimodal/camera-frame"))
            .bearer_auth(token)
            .json(&json!({ "room_id": CONSOLE_SPACE_ID, "image_base64": warm_b64, "auto_react": true }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cam3["triggered"], true);
        assert!(cam3["features"]["motion_score"].as_f64().unwrap() > 0.40);
        assert!(cam3["media_url"].as_str().unwrap().starts_with("/api/jarvis/media/cam-"));

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_yunshen_app_bridge_isolation_typing_and_cancel() {
        let dir = std::env::temp_dir().join(format!(
            "yunxi_jarvis_app_bridge_test_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let token = "app-bridge-secret-token";
        let cfg = JarvisConfig {
            bind_addr: "127.0.0.1:0".into(),
            state_dir: dir.clone(),
            config_dir: None,
            poll_interval_secs: 60,
            watch_urls: vec![],
            watch_services: vec![],
            explicit_token: Some(token.into()),
        };
        let state = JarvisAppState::initialize(&cfg).expect("init jarvis");
        // 将仿真时钟对齐到白昼 14:00 CST，确保 24 小时任意时刻跑测试都不受深夜精力保护波动干扰
        {
            let mut guard = state.inner.lock().await;
            let now_ms = now_epoch_ms();
            let cst_secs = (now_ms.div_euclid(1_000) + 8 * 3_600).rem_euclid(86_400);
            let target_secs = 14 * 3_600_i64;
            guard.sim_clock_offset_ms = (target_secs - cst_secs) * 1_000;
        }
        let app = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // 1. 伴侣实时情绪接口返回 19 网络状态与自然心境
        let comp: Value = client
            .get(format!("{base}/api/jarvis/companion/status"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(comp["ok"], true);
        assert_eq!(comp["total_neural_networks"], 32);
        assert!(!comp["mood_label"].as_str().unwrap_or("").is_empty());

        // 2. 普通 App 用户私聊房：is_group=false 必须建为私聊而非 24 人群，且严禁执行宿主机工具
        let dm_room = "room:yunshen-app:dm-42";
        let res: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/messages"))
            .bearer_auth(token)
            .json(&json!({
                "sender_id": "yunshen-app:42",
                "sender_name": "云深路人",
                "role": "familiar",
                "is_group": false,
                "room_title": "云深App·云深路人",
                "platform": "yunshen-app",
                "text": "晚上好呀，今天有点累",
                "settle": true
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert!(res["reply"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(!res["bubbles"].as_array().unwrap().is_empty());
        {
            let guard = state.inner.lock().await;
            let meta = guard.rooms.get(dm_room).expect("dm room registered");
            assert!(!meta.is_group, "App DM 房必须是私聊");
            assert_eq!(meta.member_count, 2);
            assert!(guard.tool_log.is_empty(), "非主人 App 用户绝不能触发宿主机工具");
        }

        // 3. 异步连发入队 + typing 续延 + cancel 主动中止
        let queued: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/messages"))
            .bearer_auth(token)
            .json(&json!({
                "sender_id": "yunshen-app:42",
                "sender_name": "云深路人",
                "role": "familiar",
                "is_group": false,
                "text": "对了",
                "settle": false
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(queued["queued"], true);
        let due_before = {
            let guard = state.inner.lock().await;
            guard
                .agent
                .spaces
                .get(&SpaceId(dm_room.into()))
                .and_then(|s| s.pending_due_at_ms)
        };
        assert!(due_before.is_some());

        let typ: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/typing"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(typ["ok"], true);

        let cancel: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/cancel"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cancel["ok"], true);
        assert!(cancel["cancel_seq"].as_u64().unwrap_or(0) >= 1);
        {
            let guard = state.inner.lock().await;
            assert!(
                guard
                    .agent
                    .spaces
                    .get(&SpaceId(dm_room.into()))
                    .and_then(|s| s.pending_due_at_ms)
                    .is_none(),
                "cancel 后 pending_due_at_ms 必须立即清空"
            );
        }

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_spontaneous_dmn_initiative_context_sync_and_online_feedback() {
        let dir = std::env::temp_dir().join(format!(
            "yunxi_jarvis_initiative_test_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let token = "initiative-secret-token";
        let cfg = JarvisConfig {
            bind_addr: "127.0.0.1:0".into(),
            state_dir: dir.clone(),
            config_dir: None,
            poll_interval_secs: 60,
            watch_urls: vec![],
            watch_services: vec![],
            explicit_token: Some(token.into()),
        };
        let state = JarvisAppState::initialize(&cfg).expect("init jarvis");
        // 将仿真时钟对齐到白昼 14:00 CST，确保 24 小时任意时刻跑测试都不受深夜精力保护波动干扰
        {
            let mut guard = state.inner.lock().await;
            let now_ms = now_epoch_ms();
            let cst_secs = (now_ms.div_euclid(1_000) + 8 * 3_600).rem_euclid(86_400);
            let target_secs = 14 * 3_600_i64;
            guard.sim_clock_offset_ms = (target_secs - cst_secs) * 1_000;
        }
        let app = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");
        let dm_room = "room:yunshen-app:dm-77";

        // 1. 静默注入云深 App 公开动态到该用户隔离海马体（0 LLM Token）
        let obs: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/observe-context"))
            .bearer_auth(token)
            .json(&json!({
                "source_kind": "post",
                "tag": "post-101",
                "text": "今晚发烧头晕还有明天的项目汇报，太累了",
                "salience": 1.25,
                "warmth": 0.5,
                "unfinished": true
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(obs["ok"], true);
        assert_eq!(obs["tag"], format!("room:{dm_room}:post-101"));

        // 2. 触发 #20 DMN 默想评估：应选中该动态火花并主动发声，且严禁为非主人执行宿主机工具
        let init1: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/initiative-check"))
            .bearer_auth(token)
            .json(&json!({
                "bypass_silence_gap": true,
                "sample_u": 0.05,
                "dt_hours": 1.0
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(init1["ok"], true);
        assert_eq!(init1["triggered"], true, "高显著动态火花应触发默想主动开口: {init1}");
        assert_eq!(
            init1["evaluation"]["best_spark_tag"],
            format!("room:{dm_room}:post-101")
        );
        {
            let guard = state.inner.lock().await;
            assert!(
                guard.tool_log.is_empty(),
                "非主人房自发主动绝不能调用宿主机工具"
            );
            assert!(
                guard
                    .room_messages
                    .get(dm_room)
                    .is_some_and(|dq| dq.iter().any(|m| m.role == "yunxi")),
                "默想主动发起应真实产出芸汐消息"
            );
        }

        // 3. 对方尚未回复前，立即再次检查必须被 Layer 0 护栏硬拦截（绝不连环发第二条）
        let init2: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/initiative-check"))
            .bearer_auth(token)
            .json(&json!({
                "bypass_silence_gap": true,
                "sample_u": 0.01,
                "dt_hours": 1.0
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(init2["triggered"], false);
        assert_eq!(init2["evaluation"]["allowed_by_layer0"], false);

        // 4. 用户温暖回复后自动结算在线反馈并更新 #20 网络权重
        let updates_before = {
            let guard = state.inner.lock().await;
            guard.neural_suite.initiative.total_online_updates
        };
        let _reply_res: Value = client
            .post(format!("{base}/api/jarvis/rooms/{dm_room}/messages"))
            .bearer_auth(token)
            .json(&json!({
                "sender_id": "yunshen-app:77",
                "sender_name": "小七",
                "role": "familiar",
                "is_group": false,
                "text": "谢谢你记得呀，刚才吃了药好多了",
                "settle": false
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        {
            let guard = state.inner.lock().await;
            assert_eq!(
                guard.neural_suite.initiative.total_online_updates,
                updates_before + 1,
                "用户回复主动消息后应自动完成一次 #20 解析梯度在线更新"
            );
            assert!(
                !guard
                    .neural_suite
                    .initiative
                    .pending_outreach
                    .contains_key(dm_room)
            );
        }

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
