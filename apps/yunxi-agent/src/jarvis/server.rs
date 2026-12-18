// SPDX-License-Identifier: GPL-3.0-only
//! 独立无 QQ 贾维斯常驻服务（Axum HTTP + SSE Web 控制台 + 世界传感器 + INTACT-JEPA + 连续环）。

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
use tokio::sync::{Mutex, broadcast, mpsc};
use yunxi_contracts::identity::{
    AccountBinding, AgentId, PlatformKind, Principal, PrincipalId, PrincipalRole, Space, SpaceId,
    SpaceKind,
};
use yunxi_runtime::continuous::{
    AgentSnapshot, ContinuousAgent, ContinuousConfig, ExternalAction, HABIT_FEATURE_DIM,
    HabitAction, InMemoryCognitiveExecutor, IntactJepaHabitPolicy, IntactJepaModel,
    IntactJepaReport, IntactJepaTrainConfig, IntactJepaTrainer, IntactJepaWeights, LoopTraceEntry,
    PerceptionEvent, WorldTransition, generate_jarvis_world_transitions, jarvis_healthy_goal_obs,
};

use super::llm::{LlmConfig, generate_jarvis_reply};
use super::sensors::{
    HostAlertTracker, HostMetrics, ReminderItem, ReminderStore, SensorThresholds, UrlWatchStatus,
    WorldSignal, collect_host_metrics, encode_world_observation, probe_urls_with_diff,
};
use super::ui::JARVIS_INDEX_HTML;

const CONSOLE_SPACE_ID: &str = "space:jarvis:console";
const MAX_WORLD_TRANSITIONS: usize = 512;
const MAX_CHAT_HISTORY: usize = 100;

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
    pub role: String,
    pub layer: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
struct SseEventPayload {
    kind: String,
    layer: String,
    signal_kind: String,
    text: String,
    at_ms: i64,
}

pub struct JarvisInner {
    pub agent: ContinuousAgent<IntactJepaHabitPolicy>,
    pub console_space: Space,
    pub owner_principal: Principal,
    pub host_metrics: HostMetrics,
    pub host_tracker: HostAlertTracker,
    pub thresholds: SensorThresholds,
    pub watch_urls: Vec<String>,
    pub watch_services: Vec<String>,
    pub url_statuses: BTreeMap<String, UrlWatchStatus>,
    pub reminders: ReminderStore,
    pub last_world_obs: Option<[f32; HABIT_FEATURE_DIM]>,
    pub last_jepa_surprise: f64,
    pub last_jepa_familiarity: f64,
    pub last_jepa_report: Option<IntactJepaReport>,
    pub collected_transitions: VecDeque<WorldTransition>,
    pub history: VecDeque<ChatRecord>,
    pub last_owner_active_ms: i64,
    pub last_input_hint: String,
}

#[derive(Clone)]
pub struct JarvisAppState {
    pub inner: Arc<Mutex<JarvisInner>>,
    pub auth_token: Arc<String>,
    pub llm_cfg: Arc<LlmConfig>,
    pub http_client: reqwest::Client,
    pub state_dir: Arc<PathBuf>,
    pub sse_tx: broadcast::Sender<String>,
}

impl JarvisAppState {
    pub fn initialize(cfg: &JarvisConfig) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(&cfg.state_dir)?;
        let auth_token = resolve_or_create_token(&cfg.state_dir, cfg.explicit_token.as_deref())?;
        let now_ms = now_epoch_ms();

        // 1. 加载或初始化纯 Rust INTACT-JEPA 模型权重
        let jepa_path = cfg.state_dir.join("jepa-weights.json");
        let (jepa_model, initial_report) = load_or_bootstrap_jepa(&jepa_path);
        let policy = IntactJepaHabitPolicy::new(jepa_model, &jarvis_healthy_goal_obs())
            .map_err(|e| format!("init INTACT-JEPA policy failed: {e}"))?;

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

        let llm_cfg = LlmConfig::from_env_or_bot_conf(cfg.config_dir.as_deref());
        let http_client = reqwest::Client::builder()
            .user_agent("yunxi-jarvis/0.1")
            .build()?;
        let (sse_tx, _) = broadcast::channel(128);

        let inner = JarvisInner {
            agent,
            console_space,
            owner_principal,
            host_metrics: HostMetrics::default(),
            host_tracker: HostAlertTracker::default(),
            thresholds: SensorThresholds::default(),
            watch_urls: cfg.watch_urls.clone(),
            watch_services: cfg.watch_services.clone(),
            url_statuses: BTreeMap::new(),
            reminders,
            last_world_obs: None,
            last_jepa_surprise: 0.0,
            last_jepa_familiarity: 1.0,
            last_jepa_report: initial_report,
            collected_transitions: VecDeque::new(),
            history: VecDeque::new(),
            last_owner_active_ms: 0,
            last_input_hint: String::new(),
        };

        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            auth_token: Arc::new(auth_token),
            llm_cfg: Arc::new(llm_cfg),
            http_client,
            state_dir: Arc::new(cfg.state_dir.clone()),
            sse_tx,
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
    }

    fn emit_sse(&self, payload: &SseEventPayload) {
        if let Ok(text) = serde_json::to_string(payload) {
            let _ = self.sse_tx.send(text);
        }
    }

    /// 推进连续环：锁内执行 Layer 0 / Layer 1；需要 Layer 2 深思时在锁外异步调用大模型，避免阻塞接口。
    pub async fn step_continuous_loop(
        &self,
        now_ms: i64,
        latest_text: &str,
    ) -> Vec<LoopTraceEntry> {
        let (layer1_entries, prepared, world_brief) = {
            let mut guard = self.inner.lock().await;
            let exec = InMemoryCognitiveExecutor::default();
            let (l1, prep) = guard.agent.prepare_due_thoughts(now_ms, &exec);
            let brief = format_world_brief(&guard);
            (l1, prep, brief)
        };

        let mut all_entries = layer1_entries;
        for prep in prepared {
            let (proposal, _used_live) = generate_jarvis_reply(
                &self.http_client,
                &self.llm_cfg,
                &prep.space_id,
                &prep.card,
                &prep.trigger,
                &world_brief,
                latest_text,
            )
            .await;

            let commit_now = now_epoch_ms().max(now_ms);
            let committed = {
                let mut guard = self.inner.lock().await;
                guard
                    .agent
                    .commit_prepared_thought(prep, proposal, Vec::new(), commit_now)
            };
            if let Some(entry) = committed {
                all_entries.push(entry);
            }
        }

        if !all_entries.is_empty() {
            let mut guard = self.inner.lock().await;
            for entry in &all_entries {
                if let ExternalAction::Say { text, .. } = &entry.outcome.accepted_external {
                    let layer = format!("{:?}", entry.decision_layer);
                    push_history(
                        &mut guard.history,
                        ChatRecord {
                            at_ms: entry.at_ms,
                            role: "yunxi".into(),
                            layer: Some(layer.clone()),
                            text: text.clone(),
                        },
                    );
                    self.emit_sse(&SseEventPayload {
                        kind: "reply".into(),
                        layer,
                        signal_kind: String::new(),
                        text: text.clone(),
                        at_ms: entry.at_ms,
                    });
                }
            }
        }
        all_entries
    }

    /// 执行一轮完整世界传感器扫描（宿主机 + systemd + URL + 定时提醒）并更新 INTACT-JEPA 潜空间状态。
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

            // 将实时世界状态编码送入 INTACT-JEPA：计算潜空间预测意外度，并采样真实 WorldTransition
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
            }
            guard.last_world_obs = Some(obs_now);

            for sig in &signals {
                let space_id = guard.console_space.id.clone();
                guard.agent.observe(PerceptionEvent::GoalDue {
                    space_id,
                    goal_summary: sig.summary.clone(),
                    occurred_at_ms: sig.occurred_at_ms,
                });
                guard.last_input_hint = sig.summary.clone();
                self.emit_sse(&SseEventPayload {
                    kind: "signal".into(),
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
            // GoalDue 默认有短间隔，直接推进到到期后立即执行汇报
            let _ = self.step_continuous_loop(now_ms + 5_000, &joined).await;
        }
    }
}

pub fn build_router(state: JarvisAppState) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/api/jarvis/status", get(api_status))
        .route("/api/jarvis/events", get(api_events))
        .route("/api/jarvis/chat", post(api_chat))
        .route(
            "/api/jarvis/reminders",
            get(api_list_reminders).post(api_add_reminder),
        )
        .route("/api/jarvis/reminders/{id}", delete(api_delete_reminder))
        .route("/api/jarvis/sensors/urls", post(api_add_url))
        .route("/api/jarvis/jepa/train", post(api_train_jepa))
        .route("/api/jarvis/correction", post(api_owner_correction))
        .with_state(state)
}

pub async fn serve_jarvis(cfg: JarvisConfig) -> Result<(), Box<dyn std::error::Error>> {
    let state = JarvisAppState::initialize(&cfg)?;
    let router = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await?;
    let local_addr = listener.local_addr()?;

    eprintln!(
        "[yunxi-jarvis] 无 QQ 贾维斯常驻服务已启动：http://{local_addr}/\n\
         [yunxi-jarvis] 控制台 Token 文件：{}/jarvis.token\n\
         [yunxi-jarvis] 大模型配置：{}（{}，live={}）\n\
         [yunxi-jarvis] 监控 URL：{} 个，监控 systemd 服务：{} 个",
        cfg.state_dir.display(),
        state.llm_cfg.model_name,
        state.llm_cfg.source,
        state.llm_cfg.is_live_enabled(),
        cfg.watch_urls.len(),
        cfg.watch_services.len(),
    );

    // 后台传感器与定时提醒主循环 + 定期快照持久化
    let bg_state = state.clone();
    let poll_secs = cfg.poll_interval_secs.max(3);
    let bg_handle = tokio::spawn(async move {
        bg_state.poll_world_once().await;
        let mut sensor_tick = tokio::time::interval(Duration::from_secs(poll_secs));
        let mut reminder_tick = tokio::time::interval(Duration::from_secs(2));
        let mut snap_tick = tokio::time::interval(Duration::from_secs(60));
        sensor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        reminder_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        snap_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = sensor_tick.tick() => {
                    bg_state.poll_world_once().await;
                }
                _ = reminder_tick.tick() => {
                    let now_ms = now_epoch_ms();
                    let due_signals = {
                        let mut guard = bg_state.inner.lock().await;
                        let due = guard.reminders.drain_due(now_ms);
                        if !due.is_empty() {
                            let rem_path = bg_state.state_dir.join("reminders.json");
                            let _ = guard.reminders.save(&rem_path);
                            for sig in &due {
                                let space_id = guard.console_space.id.clone();
                                guard.agent.observe(PerceptionEvent::GoalDue {
                                    space_id,
                                    goal_summary: sig.summary.clone(),
                                    occurred_at_ms: sig.occurred_at_ms,
                                });
                                bg_state.emit_sse(&SseEventPayload {
                                    kind: "signal".into(),
                                    layer: "Reminder".into(),
                                    signal_kind: sig.kind.clone(),
                                    text: sig.summary.clone(),
                                    at_ms: sig.occurred_at_ms,
                                });
                            }
                        }
                        due
                    };
                    if !due_signals.is_empty() {
                        let summary = due_signals.iter().map(|s| s.summary.as_str()).collect::<Vec<_>>().join("；");
                        let _ = bg_state.step_continuous_loop(now_ms + 5_000, &summary).await;
                    }
                }
                _ = snap_tick.tick() => {
                    let guard = bg_state.inner.lock().await;
                    bg_state.persist_snapshot_and_reminders(&guard, now_epoch_ms());
                }
            }
        }
    });

    let shutdown_state = state.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            wait_for_shutdown_signal().await;
            eprintln!("[yunxi-jarvis] 收到退出信号，正在落盘连续态快照与提醒...");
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
    let now_ms = now_epoch_ms();
    let energy = guard.agent.self_state.energy_at(now_ms);
    let mood = guard.agent.self_state.mood.dominant_mood(energy, now_ms);
    let urls: Vec<&UrlWatchStatus> = guard.url_statuses.values().collect();
    let jepa_w = guard.agent.habit_policy.model.weights();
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
        "self_state": {
            "mood": format!("{mood:?}"),
            "energy": energy,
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
            "last_report": guard.last_jepa_report,
        },
        "history": guard.history,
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
    let (tx, rx) = mpsc::channel(64);
    let welcome = serde_json::to_string(&SseEventPayload {
        kind: "info".into(),
        layer: "System".into(),
        signal_kind: String::new(),
        text: "已接通芸汐 Jarvis 实时事件流（无 QQ 独立运行中）".into(),
        at_ms: now_epoch_ms(),
    })
    .unwrap_or_default();
    let _ = tx.try_send(welcome);

    tokio::spawn(async move {
        loop {
            match rx_bcast.recv().await {
                Ok(msg) => {
                    if tx.send(msg).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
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
        guard.last_input_hint = text.clone();
        push_history(
            &mut guard.history,
            ChatRecord {
                at_ms: now_ms,
                role: "owner".into(),
                layer: None,
                text: text.clone(),
            },
        );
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

    // 主人直呼反射（Layer 0）推进到反射到期立即执行
    let entries = state.step_continuous_loop(now_ms + 600, &text).await;
    let reply = entries
        .iter()
        .find_map(|e| match &e.outcome.accepted_external {
            ExternalAction::Say { text, .. } => Some(text.clone()),
            _ => None,
        });
    {
        let guard = state.inner.lock().await;
        state.persist_snapshot_and_reminders(&guard, now_epoch_ms());
    }
    Ok(Json(json!({
        "ok": true,
        "reply": reply,
        "traces": entries.len(),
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
        let mut all = generate_jarvis_world_transitions(200, 2026_1218);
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

    let policy = IntactJepaHabitPolicy::new(model, &jarvis_healthy_goal_obs())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    {
        let mut guard = state.inner.lock().await;
        guard.agent.habit_policy = policy;
        guard.last_jepa_report = Some(report.clone());
    }
    Ok(Json(report))
}

#[derive(Deserialize)]
struct CorrectionRequest {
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
    let space_id = guard.console_space.id.clone();
    guard.agent.observe(PerceptionEvent::OwnerCorrection {
        space_id: Some(space_id),
        cue_tag: None,
        reason,
        occurred_at_ms: now_ms,
    });
    state.persist_snapshot_and_reminders(&guard, now_ms);
    Ok(Json(json!({
        "ok": true,
        "habit_invalidations": guard.agent.metrics.habit_invalidations,
    })))
}

// ============================================================================
// Helpers
// ============================================================================

fn load_or_bootstrap_jepa(path: &Path) -> (IntactJepaModel, Option<IntactJepaReport>) {
    if let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(w) = serde_json::from_str::<IntactJepaWeights>(&raw)
        && let Ok(model) = IntactJepaModel::from_weights(w)
    {
        return (model, None);
    }
    let transitions = generate_jarvis_world_transitions(180, 2026_1218);
    let (model, report) = IntactJepaTrainer::train(&transitions, &IntactJepaTrainConfig::default());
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
        "CPU {:.1}% / 内存 {:.1}% / 磁盘 {:.1}% / 1m负载 {:.2} / URL监控 {}/{}正常 / 待响提醒 {}条 / JEPA意外度 {:.4}",
        h.cpu_percent,
        h.mem_used_percent,
        h.disk_max_used_percent,
        h.load_avg_1m,
        urls_total.saturating_sub(urls_down),
        urls_total,
        pending_rem,
        guard.last_jepa_surprise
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
        assert!(html.text().await.unwrap().contains("Jarvis"));

        let unauth = client
            .get(format!("{base}/api/jarvis/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. 带正确 Bearer Token 获取状态（含 4,134 参数 INTACT-JEPA）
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

        // 4. 添加提醒 + 传感器拉取到期自动触发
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

        // 5. 添加 URL 监控 & 主人纠正 & 在线重训 INTACT-JEPA
        let add_url = client
            .post(format!("{base}/api/jarvis/sensors/urls"))
            .bearer_auth(token)
            .json(&json!({ "url": format!("{base}/") }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_url.status(), StatusCode::OK);
        state.poll_world_once().await;

        let corr: Value = client
            .post(format!("{base}/api/jarvis/correction"))
            .bearer_auth(token)
            .json(&json!({ "reason": "测试主人纠正" }))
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
        assert!(jepa_rep.val_direct_intent_accuracy >= 0.85);
        assert!(dir.join("jepa-weights.json").exists());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
