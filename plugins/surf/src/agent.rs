// SPDX-License-Identifier: GPL-3.0-only
//! reserved2 agent loop. A wake becomes a real chat: one fixed system message,
//! one runtime system message (the wake context plus system notices), the
//! recent turns as `assistant` / `user`, and the new messages as trailing user
//! turns (image messages keep their own turn) — or a system message when the
//! wake was proactive. Only direct replies can fall back to plain text.
//! The completer is the caller's tool-calling client (production: the
//! same gateway the legacy path uses). Tests pass a scripted completer.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::chat_turns;
use crate::constants::NO_ACTION_LIMIT;
use crate::inbound::Host;
use crate::journal::{self, ledger_line};
use crate::js::Val;
use crate::memory_card::iso;
use crate::persona::{QQ_CHAT_V2_PRESET, RolePack};
use crate::pricing::{self, UsageBuckets};
use crate::qq_port::{BoxFuture, ImageBytes, QqPort, QqQuery};
use crate::social::default_wake_config;
use crate::store::memory::MemoryCardStore;
use crate::tools::{self, ToolOutcome, TurnMode};
use crate::turn_guard::{self, TurnGuard, TurnGuardConfig};
use crate::turn_policy::{self, Access, Speech};

/// Apply the role pack's persona substitutions and keep one line per
/// section so private chats can drop group-only instructions as a unit.
pub fn reserved2_system_prompt(pack: &RolePack) -> String {
    let rendered = pack
        .render_preset(QQ_CHAT_V2_PRESET)
        .unwrap_or_else(|error| {
            tracing::warn!("[surf] 角色包无法渲染 preset，固定 system 使用原文: {error}");
            QQ_CHAT_V2_PRESET.to_owned()
        });
    rendered
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .split(|line| line.is_empty())
        .filter(|section| !section.is_empty())
        .map(|section| section.join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fixed-preset sections that only make sense in a group. Private sessions
/// share the same agent preset, but a one-to-one chat does not need
/// 「群聊不是客服队列」 or 「主动开话题」: keeping them makes her read the
/// private chat as a room to manage. The rest of the protocol stays intact.
const GROUP_ONLY_PRESET_SECTIONS: [&str; 2] =
    ["【群聊不是客服队列】", "【主动开话题（冷场/没人说话时）】"];

fn drop_group_only_sections(prompt: &str) -> String {
    prompt
        .lines()
        .filter(|line| {
            !GROUP_ONLY_PRESET_SECTIONS
                .iter()
                .any(|prefix| line.starts_with(prefix))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug)]
pub struct ProviderUsage {
    pub prompt_tokens: f64,
    pub completion_tokens: f64,
    pub cached_tokens: f64,
}

#[derive(Clone, Debug)]
pub struct Completion {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
    pub usage: Option<ProviderUsage>,
    pub model: String,
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: String,
    /// Image bytes for this message. The tool-calling client turns these into
    /// the multimodal parts it already sends when the model supports vision.
    /// Only the wake user message carries them.
    pub images: Vec<ImageBytes>,
}

pub struct CompletionRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<Value>,
    /// 本轮允许的输出上限；`None` 表示交给网关的默认值。
    ///
    /// 只有 tick 回合会填：这一轮不该写出长文本，压到
    /// [`turn_guard::TICK_MAX_OUTPUT_TOKENS`] 才能真正限制住。
    pub max_output_tokens: Option<u32>,
}

pub trait Completer: Send {
    fn complete<'a>(
        &'a mut self,
        request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>>;
}

/// Plays a fixed list of model turns, then returns an empty completion.
pub struct Scripted {
    pub turns: Vec<Completion>,
}

impl Completer for Scripted {
    fn complete<'a>(
        &'a mut self,
        _request: &'a CompletionRequest,
    ) -> BoxFuture<'a, Result<Completion, String>> {
        let next = if self.turns.is_empty() {
            Completion {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
                model: "deepseek-flash".into(),
            }
        } else {
            self.turns.remove(0)
        };
        Box::pin(async move { Ok(next) })
    }
}

#[derive(Clone, Debug)]
pub struct AgentOptions {
    pub max_steps: f64,
    pub max_repeated_errors: f64,
    /// 来源由调度器绑定，不能让同一个回合同时获得聊天、电话和游戏权限。
    pub mode: TurnMode,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            max_steps: turn_guard::DEFAULT_MAX_STEPS,
            max_repeated_errors: turn_guard::DEFAULT_MAX_REPEATED_ERRORS,
            mode: TurnMode::Chat,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AgentReport {
    pub key: String,
    pub steps: u32,
    pub held: usize,
    pub stopped: Option<String>,
    pub text: String,
}

pub enum LoopOutcome {
    Done(AgentReport),
    Parked(ParkedLoop),
}

impl LoopOutcome {
    pub fn expect_done(self) -> AgentReport {
        match self {
            Self::Done(report) => report,
            Self::Parked(park) => panic!(
                "agent parked on {} until {}; the session lock must be dropped before this wait elapses",
                park.key, park.resume_at
            ),
        }
    }
}

/// A turn paused inside `qq_wait_for_messages`. Holding this does not borrow
/// the host, so the session lock can be released until [`resume`].
pub struct ParkedLoop {
    pub key: String,
    pub resume_at: f64,
    state: Box<Drive>,
}

/// In-flight agent state between LLM round-trips. Does not borrow the host, so
/// the session lock can be dropped while [`Completer::complete`] runs.
pub struct LiveLoop {
    state: Drive,
}

/// Next action after preparing tools / applying a completion. [`NeedCompletion`]
/// carries no host borrow — callers drop the session lock before calling the
/// completer, then feed the result to [`absorb_completion`].
pub enum TurnPrep {
    NeedCompletion {
        request: CompletionRequest,
        live: Box<LiveLoop>,
    },
    /// 释放会话锁，执行查询并放进同一端口的 `ToolReads`，再交给 `prep_turn`。
    NeedQuery {
        query: QqQuery,
        live: Box<LiveLoop>,
    },
    /// 已投递错句，等待撤回和补正期间释放宿主会话锁。
    CorrectTypo {
        pending: Box<crate::outbound::Correction>,
        live: Box<LiveLoop>,
    },
    /// 已算好打字延迟与发送列表，释放宿主会话锁后执行真实打字等待与发信。
    Deliver {
        pending: Box<crate::outbound::PendingDelivery>,
        live: Box<LiveLoop>,
    },
    /// 慢外部工具（工坊、搜索、抓取、MC sidecar）释放宿主会话锁后执行。
    ExternalTool {
        task: Box<crate::tools::ExternalToolTask>,
        live: Box<LiveLoop>,
    },
    Parked(ParkedLoop),
    Done(AgentReport),
}

struct Drive {
    key: String,
    session_id: String,
    messages: Vec<ChatMessage>,
    guard: TurnGuard,
    steps: u32,
    held: usize,
    text: String,
    closed: bool,
    step_no: f64,
    pending_tools: Vec<ToolCall>,
    mode: TurnMode,
    speech: Speech,
    publication: Option<&'static str>,
    through: i64,
    parked_call: Option<ToolCall>,
    stopped: Option<String>,
    halt: bool,
    /// Only a direct reply can fall back to plain text, at most once.
    sent: bool,
    /// Index of the wake's current user turn. Images fetched mid-turn belong
    /// on that message, not on a history turn or a reminder.
    wake_user: Option<usize>,
    /// The wake was abandoned before the model ran because preparing it took
    /// too long; `finish_drive` must not count it as a no-action turn.
    stale: bool,
}

/// How long each wake-preparation step may take. If the image preload exceeds
/// its budget we abandon the turn instead of replying to a snapshot the chat
/// has already moved past.
#[derive(Clone, Copy)]
struct WakeBudget {
    quote: Duration,
    image: Duration,
    stale_after: Duration,
}

const DEFAULT_WAKE_BUDGET: WakeBudget = WakeBudget {
    quote: Duration::from_secs(3),
    image: Duration::from_secs(4),
    stale_after: Duration::from_secs(6),
};

/// 图片预载离 `stale_after` 至少留这么多：图片再慢也不能把这一轮顶过
/// “太旧了”的门槛，否则“丢图照回”又会退化成“整轮放弃”。
const PREP_STALE_MARGIN: Duration = Duration::from_millis(400);

/// 预载自己按预算收尾，这个兜底只防它内部的 `get_msg` 查询卡住（那条路
/// 没有自己的超时）。留出余量，保证兜底触发时还没到 `stale_after`。
const IMAGE_BACKSTOP_SLOP: Duration = Duration::from_millis(200);

// 8 个参数：编排入口，多出来的是记忆归档（工具要查档案）。拆成结构体只会
// 把同一批东西换个地方传，反而更难读。
#[allow(clippy::too_many_arguments)]
pub async fn run<C: Completer, Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    key: &str,
    prompt: &str,
    completer: &mut C,
    qq: &mut Q,
    now: f64,
    options: AgentOptions,
) -> LoopOutcome {
    let live = begin_run(host, key, prompt, qq, now, options).await;
    let prep = prep_turn(host, store, qq, live, now).await;
    drive(host, store, completer, qq, prep, now).await
}

pub async fn resume<C: Completer, Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    parked: ParkedLoop,
    completer: &mut C,
    qq: &mut Q,
    now: f64,
) -> LoopOutcome {
    let prep = resume_prep(host, store, parked, qq, now).await;
    drive(host, store, completer, qq, prep, now).await
}

/// Mark the conversation busy and build the initial live loop. Does not call
/// the completer — use [`prep_turn`] next.
///
/// Message shape:
///
/// ```text
/// system     fixed persona + tool protocol
/// assistant  her own verified lines, oldest first
/// user       the owner / group members
/// user       the new messages that woke her          ← images ride here
/// system     wake context (status, reason, watermark) + notices
/// ```
///
/// The wake context is last on purpose: it has to be the most recent thing
/// the model reads, or it treats the chat tail as an ordinary conversation and
/// answers in text, which only reaches QQ for a direct reply.
///
/// A wake with no new messages ends with a `system` trigger instead of a
/// fabricated user turn.
pub async fn begin_run<Q: QqPort>(
    host: &mut Host,
    key: &str,
    prompt: &str,
    qq: &mut Q,
    now: f64,
    options: AgentOptions,
) -> LiveLoop {
    begin_run_with_budget(host, key, prompt, qq, now, options, DEFAULT_WAKE_BUDGET).await
}

async fn begin_run_with_budget<Q: QqPort>(
    host: &mut Host,
    key: &str,
    prompt: &str,
    qq: &mut Q,
    now: f64,
    options: AgentOptions,
    budget: WakeBudget,
) -> LiveLoop {
    let mode = options.mode;
    let game = matches!(mode, TurnMode::Game { .. } | TurnMode::Tick);
    let session_id = format!("surf:{key}");
    if let Some(st) = host.conversations.get_mut(key) {
        if st.get("agentSessionId").to_string_or_empty().is_empty() {
            st.set("agentSessionId", Val::str(session_id.as_str()));
        }
        // 组装唤醒到真正拿锁之间，新来的群友可能已经接过话头。
        if key.starts_with("group:") && !crate::inbound::latest_owner_message(st) {
            st.set("wakeOwner", Val::Bool(false));
        }
        st.set("agentBusy", Val::Bool(true));
        // 每一轮重新计出站条数，自动补表情只在第一条文字之后触发一次。
        st.set("turnOutboundCount", Val::Num(0.0));
        st.set("autoStickerTurnSent", Val::Bool(false));
    }
    let mut guard = TurnGuard::new(TurnGuardConfig::from_val(
        &Val::obj()
            .with("maxSteps", options.max_steps)
            .with("maxRepeatedErrors", options.max_repeated_errors),
    ));
    guard.begin(&session_id, key, now);
    // Preparation has a budget: a single slow QQ media download must not hold
    // the turn for two minutes while the group moves on (2026-11-06 19:50:
    // one image timeout made her answer a message 30+ lines above).
    let started = Instant::now();
    // tick 回合没有人在等她回话：不解析引用、不预载图片。这两步都是网络
    // I/O，而「这轮太旧了」那道软放弃对她毫无意义——晚两秒决定挖不挖树没有代价。
    if !game {
        let _ =
            tokio::time::timeout(budget.quote, tools::enrich_quoted_summaries(host, qq, key)).await;
    }
    let mut images_dropped = false;
    let wake_images = if host.cfg.attach_inbound_images && !game {
        // 图片只是锦上添花：拉不下来就得丢图继续，不能把整轮判死。
        // 2026-11-12 09:44 群 784469488：一条 @ 被十分钟前的两张旧图拖到
        // 4s 预算用尽，整轮算 stale，直呼再也没有回。
        let stale_left = budget
            .stale_after
            .saturating_sub(started.elapsed())
            .saturating_sub(PREP_STALE_MARGIN);
        let image_budget = budget.image.min(stale_left);
        if image_budget.is_zero() {
            images_dropped = true;
            Vec::new()
        } else {
            match tokio::time::timeout(
                image_budget + IMAGE_BACKSTOP_SLOP,
                tools::load_wake_images(host, qq, key, now, image_budget),
            )
            .await
            {
                Ok(images) => images,
                Err(_) => {
                    images_dropped = true;
                    Vec::new()
                }
            }
        }
    } else {
        Vec::new()
    };
    if images_dropped {
        tracing::warn!("[surf] {key} 图片预载没在预算内取全，本轮按无图继续");
    }
    if !game && started.elapsed() >= budget.stale_after {
        if let Some(st) = host.conversations.get_mut(key) {
            st.set("wakeAttachedImageMessageIds", Val::Arr(vec![]));
        }
        tracing::warn!(
            "[surf] {key} 唤醒准备耗时 {:?}，放弃本轮等新消息",
            started.elapsed()
        );
        return stale_loop(key, session_id, guard, mode);
    }
    let image_message_ids: HashSet<String> = wake_images
        .iter()
        .map(|wake_image| wake_image.message_id.clone())
        .filter(|message_id| !message_id.is_empty())
        .collect();
    let self_name = host.cfg.self_display_name.clone();
    // `build` records the shown unread as seen, which is the read watermark
    // `qq_mark_read` later submits.
    // 游戏借用 QQ 的会话锁和令牌，绝不把主人私聊、图片或经历放进游戏上下文。
    let chat = match host.conversations.get_mut(key) {
        _ if game => chat_turns::WakeChat::default(),
        Some(st) => {
            let reason = st.get("lastWakeReason").to_string_or_empty();
            chat_turns::build(st, now, &reason, &self_name, &image_message_ids)
        }
        None => chat_turns::WakeChat {
            tick: chat_turns::tick_notice(&Val::Undefined, now),
            ..chat_turns::WakeChat::default()
        },
    };
    let speech = Speech::from_chat(host, key, &chat);
    let mut runtime = prompt.to_string();
    if !game
        && mode != TurnMode::Call
        && let Some(st) = host.conversations.get(key)
    {
        let experiences = crate::experiences::prompt(st, key, &host.plans, now);
        if !experiences.is_empty() {
            runtime.push_str("\n\n");
            runtime.push_str(&experiences);
        }
    }
    if !chat.notes.is_empty() {
        if !runtime.is_empty() {
            runtime.push_str("\n\n");
        }
        runtime.push_str(&chat.notes.join("\n\n"));
    }
    let system_prompt = reserved2_system_prompt(&host.pack);
    let system_prompt = if key.starts_with("private:") {
        drop_group_only_sections(&system_prompt)
    } else {
        system_prompt
    };
    let mut messages = vec![system_message(&system_prompt)];
    for turn in &chat.history {
        messages.push(ChatMessage {
            role: turn.role_str().into(),
            content: turn.content.clone(),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
            images: Vec::new(),
        });
    }
    // Pictures follow the message that carried them: the image message keeps
    // its own user turn (built above), so a picture sent by A is never attached
    // to B's turn just because B spoke last.
    let mut images_by_message: HashMap<String, Vec<tools::WakeImage>> = HashMap::new();
    for wake_image in wake_images {
        images_by_message
            .entry(wake_image.message_id.clone())
            .or_default()
            .push(wake_image);
    }
    let mut wake_user = None;
    let mut attached_sources: Vec<String> = Vec::new();
    let mut attached_seen: HashSet<String> = HashSet::new();
    for turn in &chat.current {
        let mut images = Vec::new();
        if !turn.message_id.is_empty()
            && let Some(list) = images_by_message.remove(&turn.message_id)
        {
            for wake_image in list {
                if !wake_image.source_message_id.is_empty()
                    && attached_seen.insert(wake_image.source_message_id.clone())
                {
                    attached_sources.push(wake_image.source_message_id.clone());
                }
                images.push(wake_image.image);
            }
        }
        messages.push(ChatMessage {
            role: "user".into(),
            content: turn.content.clone(),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
            images,
        });
        wake_user = Some(messages.len() - 1);
    }
    if host.cfg.attach_inbound_images
        && let Some(st) = host.conversations.get_mut(key)
    {
        st.set(
            "wakeAttachedImageMessageIds",
            Val::Arr(attached_sources.into_iter().map(Val::str).collect()),
        );
    }
    // The wake context (instructions, reason, watermark) is the *last* thing
    // the model reads — right after the message it answers. With it in front
    // of the history instead, the chat tail read as an ordinary conversation
    // and the model answered in prose without calling a send tool
    // (production 2026-11-04 15:35: the owner got no reply at all).
    messages.push(system_message(&runtime));
    // 「本轮没有新消息，你可以接着说」是 QQ 闲聊的引导语；tick 回合已经在卡里
    // 说明了这是游戏内决策，再叠一句会让她以为该回 QQ。
    if chat.current.is_empty() && mode == TurnMode::Chat {
        messages.push(system_message(&chat.tick));
    }
    LiveLoop {
        state: Drive {
            key: key.to_string(),
            session_id,
            messages,
            guard,
            steps: 0,
            held: 0,
            text: String::new(),
            closed: false,
            step_no: 0.0,
            pending_tools: Vec::new(),
            mode,
            speech,
            through: chat.read_through,
            publication: turn_policy::publication(host, key),
            parked_call: None,
            stopped: None,
            halt: false,
            sent: false,
            wake_user,
            stale: false,
        },
    }
}

/// A wake that gave up during preparation. It still needs a `LiveLoop` so the
/// caller's `prep_turn` can run `finish_drive` (clear agentBusy, release the
/// guard) without asking the model anything.
fn stale_loop(key: &str, session_id: String, guard: TurnGuard, mode: TurnMode) -> LiveLoop {
    LiveLoop {
        state: Drive {
            key: key.to_string(),
            session_id,
            messages: Vec::new(),
            guard,
            steps: 0,
            held: 0,
            text: String::new(),
            closed: false,
            step_no: 0.0,
            pending_tools: Vec::new(),
            mode,
            speech: Speech::Aside,
            through: 0,
            publication: None,
            parked_call: None,
            stopped: Some("wake-stale".into()),
            halt: true,
            sent: false,
            wake_user: None,
            stale: true,
        },
    }
}

impl Drive {
    fn can_publish(&self, name: &str) -> bool {
        use crate::blog::*;
        if !matches!(
            name,
            POST_MOMENT_TOOL
                | UPLOAD_IMAGE_TOOL
                | QZONE_POST_TOOL
                | QZONE_DELETE_TOOL
                | crate::allowlist::RELAY_TOOL
        ) {
            return true;
        }
        self.mode == TurnMode::Chat
            && self.speech == Speech::Direct
            && (self.publication == Some(name)
                || (name == UPLOAD_IMAGE_TOOL && self.publication == Some(POST_MOMENT_TOOL)))
    }

    fn tool_mode(&self) -> TurnMode {
        // 主人私聊的定时醒来不能借聊天权限安排命令或代发。
        if self.mode == TurnMode::Chat
            && self.speech != Speech::Direct
            && self.key.starts_with("private:")
        {
            TurnMode::Background
        } else {
            self.mode
        }
    }

    fn specs(&self, host: &Host) -> Vec<Value> {
        match self.mode {
            TurnMode::Tick => return tools::tick_tool_specs(),
            TurnMode::Call => return tools::call_tool_specs(),
            _ => {}
        }
        let access = Access::of(host, self.tool_mode());
        let mut specs = tools::tool_specs();
        specs.retain(|spec| {
            spec["function"]["name"]
                .as_str()
                .is_some_and(|name| access.allows(name) && self.can_publish(name))
        });
        if access.autonomous()
            && let Some(spec) = specs
                .iter_mut()
                .find(|s| s["function"]["name"] == crate::plan::PLAN_TOOL)
        {
            let function = &mut spec["function"];
            function["description"] =
                Value::from("自查只可 list 或 add 一次性探索和游戏。执行活动只可 done 或 fail。");
            function["parameters"]["properties"]["verify"]["description"] = Value::from(format!(
                "add 只填目标工具名，禁止命令：{}",
                crate::plan::ACTIVITY_TOOLS.join("、")
            ));
        }
        specs
    }

    fn over_budget(&mut self, host: &mut Host, now: f64) -> bool {
        let limit = host.cfg.token_guard.max_daily_cost_cny;
        // 私聊的预算豁免只给正在等答复的主人，后台与游戏不能借用。
        let bypass = host.cost_bypass(&self.key)
            && (self.mode == TurnMode::Call
                || (self.mode == TurnMode::Chat && self.speech == Speech::Direct));
        if host.cfg.token_guard.enabled
            && !bypass
            && limit > 0.0
            && host.cfg.daily_cost(now) >= limit
            && let Some(reason) = self
                .guard
                .note_budget_exhausted(&self.session_id, Val::obj())
        {
            self.stopped = Some(reason.reason);
            record_gate(host, &self.key, now, "TURN_BUDGET_EXHAUSTED");
            return true;
        }
        false
    }
}

fn system_message(content: &str) -> ChatMessage {
    ChatMessage {
        role: "system".into(),
        content: content.to_string(),
        tool_calls: Vec::new(),
        tool_call_id: String::new(),
        images: Vec::new(),
    }
}

/// Drain pending tools (may park) and either finish or hand back the next
/// completion request. Safe to drop the session lock before calling the
/// completer with a [`TurnPrep::NeedCompletion`].
pub async fn prep_turn<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    mut live: LiveLoop,
    now: f64,
) -> TurnPrep {
    if live.state.mode == TurnMode::Chat && live.state.speech == Speech::EmptyCheck {
        live.state.closed = true;
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    if !live.state.halt && live.state.over_budget(host, now) {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    match drain_pending(host, store, qq, &mut live.state, now).await {
        Drain::Correction(pending) => {
            return TurnPrep::CorrectTypo {
                pending,
                live: Box::new(live),
            };
        }
        Drain::Deliver(pending) => {
            return TurnPrep::Deliver {
                pending,
                live: Box::new(live),
            };
        }
        Drain::ExternalTool(task) => {
            return TurnPrep::ExternalTool {
                task,
                live: Box::new(live),
            };
        }
        Drain::Query(query) => {
            return TurnPrep::NeedQuery {
                query,
                live: Box::new(live),
            };
        }
        Drain::Wait(until) => {
            return TurnPrep::Parked(ParkedLoop {
                key: live.state.key.clone(),
                resume_at: until,
                state: Box::new(live.state),
            });
        }
        Drain::Done => {}
    }
    // `qq_close_conversation` / `qq_mark_read` 已经给这一轮收尾了：再要一次
    // completion 只会得到一句被 `closed` 丢掉的话（线上 22:25:49、19:23:39
    // 都是这样白花一次模型调用）。
    if live.state.halt || live.state.closed {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    // tick 回合只做一件事：模型给出一个动作，工具跑完就收工，不再回头问它
    // 「还要不要做别的」。这是需求里「一次只允许一个工具调用」的硬保证——
    // 提示词说的可以被忽略，这里不能。
    if live.state.mode == TurnMode::Tick && live.state.steps >= 1 {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    let request = CompletionRequest {
        messages: live.state.messages.clone(),
        tools: live.state.specs(host),
        max_output_tokens: (live.state.mode == TurnMode::Tick)
            .then_some(turn_guard::TICK_MAX_OUTPUT_TOKENS),
    };
    TurnPrep::NeedCompletion {
        request,
        live: Box::new(live),
    }
}

/// Apply one model completion under the session lock, then [`prep_turn`] again.
pub async fn absorb_completion<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    mut live: LiveLoop,
    completion: Result<Completion, String>,
    now: f64,
) -> TurnPrep {
    // Shared-port loops (tests / `run`) spent wake budget during begin_run;
    // switch so qq_get_message_images can still fetch the current message.
    qq.prefer_tool_image_budget();
    let mut completion = match completion {
        Ok(completion) => completion,
        Err(error) => {
            record_turn(host, &live.state.key, now, &error, &[], None);
            live.state.stopped = Some(error);
            return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
        }
    };
    // tick 回合只做一个动作。模型有时一次给好几个调用；被丢掉的那些不会有
    // tool 结果，留在 assistant 消息里就是协议错误，所以从源头只留第一个。
    if live.state.mode == TurnMode::Tick && completion.tool_calls.len() > 1 {
        let kept = completion.tool_calls[0].name.clone();
        let dropped = completion.tool_calls.len() - 1;
        tracing::info!(
            "[surf] {} tick 回合给了 {} 个工具调用，只执行第一个（{kept}），丢掉 {dropped} 个",
            live.state.key,
            dropped + 1
        );
        completion.tool_calls.truncate(1);
    }
    live.state.steps += 1;
    live.state.step_no += 1.0;
    live.state.text = completion.content.clone();
    record_usage(
        host,
        &live.state.key,
        &live.state.session_id,
        &completion,
        &live.state.messages,
        now,
        live.state.step_no,
    );
    if live.state.over_budget(host, now) {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    record_turn(
        host,
        &live.state.key,
        now,
        &completion.content,
        &completion.tool_calls,
        completion.finish_reason.as_deref(),
    );
    let session_id = live.state.session_id.clone();
    if let Some(reason) = live.state.guard.note_step(&session_id) {
        live.state.stopped = Some(reason.reason);
        record_gate(host, &live.state.key, now, reason.code);
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    if completion.tool_calls.is_empty() {
        if live.state.closed {
            return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
        }
        // 后台正文给调度器和电话等原调用方。即使恰有未读也不能代发或代为已读。
        if live.state.mode != TurnMode::Chat {
            return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
        }
        let text = &completion.content;
        if live.state.speech == Speech::Direct
            && !live.state.sent
            && live.state.held == 0
            && let Some(outcome) =
                send_text_reply(host, store, qq, &live.state.key, text, now).await
        {
            if let Some(pending) = outcome.correction {
                return TurnPrep::CorrectTypo {
                    pending,
                    live: Box::new(live),
                };
            }
            if let Some(pending) = outcome.pending_delivery {
                return TurnPrep::Deliver {
                    pending,
                    live: Box::new(live),
                };
            }
            live.state.sent = !outcome.is_error && outcome.value.get("sent").to_number() > 0.0;
        }
        if live.state.sent || (live.state.speech == Speech::Aside && live.state.wake_user.is_some())
        {
            // 只确认本轮已展示的消息，避免下次唤醒再接已经放下的旧话。
            tools::ack_shown(host, &live.state.key, now);
        }
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    live.state.messages.push(ChatMessage {
        role: "assistant".into(),
        content: completion.content.clone(),
        tool_calls: completion.tool_calls.clone(),
        tool_call_id: String::new(),
        images: Vec::new(),
    });
    live.state.pending_tools = completion.tool_calls;
    prep_turn(host, store, qq, live, now).await
}

/// Settle a parked wait under the session lock and return the next prep.
pub async fn resume_prep<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    mut parked: ParkedLoop,
    qq: &mut Q,
    now: f64,
) -> TurnPrep {
    qq.prefer_tool_image_budget();
    let key = parked.state.key.clone();
    match tools::settle_wait(host, &key, now) {
        tools::WaitSettle::Later(until) => {
            parked.resume_at = until;
            TurnPrep::Parked(parked)
        }
        tools::WaitSettle::Ready(outcome) => {
            let Some(call) = parked.state.parked_call.take() else {
                return TurnPrep::Done(finish_drive(host, *parked.state, now).expect_done());
            };
            account_tool(host, &mut parked.state, &call, &outcome, now);
            if parked.state.halt {
                return TurnPrep::Done(finish_drive(host, *parked.state, now).expect_done());
            }
            prep_turn(
                host,
                store,
                qq,
                LiveLoop {
                    state: *parked.state,
                },
                now,
            )
            .await
        }
    }
}

async fn drive<C: Completer, Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    completer: &mut C,
    qq: &mut Q,
    mut prep: TurnPrep,
    now: f64,
) -> LoopOutcome {
    loop {
        match prep {
            TurnPrep::Done(report) => return LoopOutcome::Done(report),
            TurnPrep::Parked(park) => return LoopOutcome::Parked(park),
            TurnPrep::CorrectTypo { pending, live } => {
                let result = pending.recall(qq).await;
                prep = resume_correction(host, store, qq, *live, result, now).await;
            }
            TurnPrep::Deliver { pending, live } => {
                let receipt = pending.execute(qq).await;
                prep = resume_delivery(host, store, qq, *live, receipt, now).await;
            }
            TurnPrep::ExternalTool { task, live } => {
                let result = task.execute().await;
                prep = resume_external_tool(host, store, qq, *live, result, now).await;
            }
            TurnPrep::NeedQuery { query, live } => {
                let answer = qq.query(query.clone()).await;
                qq.tool_reads()
                    .expect("挂起的查询需要原端口")
                    .insert(query, answer);
                prep = prep_turn(host, store, qq, *live, now).await;
            }
            TurnPrep::NeedCompletion { request, live } => {
                let completion = completer.complete(&request).await;
                prep = absorb_completion(host, store, qq, *live, completion, now).await;
            }
        }
    }
}

enum Drain {
    Query(QqQuery),
    Correction(Box<crate::outbound::Correction>),
    Deliver(Box<crate::outbound::PendingDelivery>),
    ExternalTool(Box<crate::tools::ExternalToolTask>),
    Wait(f64),
    Done,
}

async fn drain_pending<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    state: &mut Drive,
    now: f64,
) -> Drain {
    while let Some(call) = state.pending_tools.first() {
        if qq.tool_reads().is_none_or(|reads| reads.is_empty()) {
            log_call(host, &state.key, &state.session_id, call, now);
        }
        let name = crate::allowlist::canonical_name(&call.name);
        let changed = host
            .conversations
            .get(&state.key)
            .is_some_and(|st| st.get("lastUnreadSeq").to_number() > state.through as f64);
        if changed {
            state.publication = None;
        }
        if changed
            && state.speech == Speech::Aside
            && state.key.starts_with("group:")
            && (name.starts_with("qq_send_") || name == "qq_reply")
        {
            // 模型思考时群聊已向前走。没看过的新消息交给下一轮，别把旧回答插进去。
            state.closed = true;
            state.halt = true;
            return Drain::Done;
        }
        let outcome = if call
            .arguments
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|key| key != state.key)
        {
            ToolOutcome::err("工具只可使用当前会话的 key")
        } else if !state.can_publish(name) {
            ToolOutcome::err("需要主人在当前私聊明确指定发布操作和平台")
        } else {
            tools::invoke_with_store(
                host,
                store,
                qq,
                &call.name,
                &call.arguments,
                now,
                state.tool_mode(),
            )
            .await
        };
        if let Some(query) = outcome.pending_query {
            // 保留队首，下一次重走权限和只读准备。还没执行的工具不计结果。
            return Drain::Query(*query);
        }
        if let Some(pending) = outcome.correction {
            return Drain::Correction(pending);
        }
        if let Some(pending) = outcome.pending_delivery {
            return Drain::Deliver(pending);
        }
        if let Some(task) = outcome.external_tool {
            return Drain::ExternalTool(task);
        }
        if let Some(reads) = qq.tool_reads() {
            reads.clear();
        }
        let call = state.pending_tools.remove(0);
        if let Some(until) = outcome.defer_until {
            state.parked_call = Some(call);
            return Drain::Wait(until);
        }
        account_tool(host, state, &call, &outcome, now);
        if state.halt {
            return Drain::Done;
        }
    }
    Drain::Done
}

/// 撤回已有结果。补正后只结算一次，不再重走队首的发送调用。
pub async fn resume_correction<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    mut live: LiveLoop,
    result: crate::outbound::CorrectionResult,
    now: f64,
) -> TurnPrep {
    let outcome = result.finish(host, qq, now).await;
    if let Some(reads) = qq.tool_reads() {
        reads.clear();
    }
    if live.state.pending_tools.is_empty() {
        live.state.sent = outcome.value.get("sent").to_number() > 0.0;
        if live.state.sent {
            tools::ack_shown(host, &live.state.key, now);
        }
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    let call = live.state.pending_tools.remove(0);
    account_tool(host, &mut live.state, &call, &outcome, now);
    if live.state.halt {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    prep_turn(host, store, qq, live, now).await
}

/// 锁外打字等待与发信已完成。回到锁内用真实发出时间戳落账并继续本轮。
pub async fn resume_delivery<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    mut live: LiveLoop,
    receipt: crate::outbound::DeliveryReceipt,
    now: f64,
) -> TurnPrep {
    let outcome = receipt.finish(host, now);
    if let Some(reads) = qq.tool_reads() {
        reads.clear();
    }
    if live.state.pending_tools.is_empty() {
        live.state.sent = !outcome.is_error && outcome.value.get("sent").to_number() > 0.0;
        if live.state.sent {
            tools::ack_shown(host, &live.state.key, now);
        }
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    let call = live.state.pending_tools.remove(0);
    account_tool(host, &mut live.state, &call, &outcome, now);
    if live.state.halt {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    prep_turn(host, store, qq, live, now).await
}

/// 锁外慢外部工具已完成。回到锁内记账并继续本轮。
pub async fn resume_external_tool<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    mut live: LiveLoop,
    result: crate::tools::ExternalToolResult,
    now: f64,
) -> TurnPrep {
    let outcome = result.finish(host, qq).await;
    if let Some(reads) = qq.tool_reads() {
        reads.clear();
    }
    let Some(call) =
        (!live.state.pending_tools.is_empty()).then(|| live.state.pending_tools.remove(0))
    else {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    };
    account_tool(host, &mut live.state, &call, &outcome, now);
    if live.state.halt {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    prep_turn(host, store, qq, live, now).await
}

const META_NOTE_MARKERS: &[&str] = &[
    "收尾",
    "不硬续",
    "不回复",
    "沉默",
    "潜水",
    "结束",
    "无需",
    "不打扰",
    "内部",
    "状态",
    "已读",
    "不接",
    "留白",
    "不续",
];

/// 整条正文只有一对括号：这是舞台说明/心理活动，不是台词。
fn is_pure_parenthetical(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let Some(last) = chars.next_back() else {
        return false;
    };
    let paired = matches!((first, last), ('（', '）') | ('(', ')'));
    if !paired {
        return false;
    }
    let inner: String = chars.collect();
    !inner.trim().is_empty()
}

/// 正文**开头**如果直接是一个内部工具名（`qq_close_conversation 收尾，…`），
/// 说明模型把"调用工具"写成了"说话"。发出去等于把内部工具暴露给用户。
///
/// 只认开头整词：正文中间提到 `qq_xxx` 不动（哪怕她真在解释工具），不替她删正常台词。
/// 2026-11-30 线上真实发过一条 `qq_close_conversation 收尾，这段已经聊完了。`
fn leaked_tool_name(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix("qq_")?;
    let end = rest
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let after = rest[end..].chars().next();
    if after.is_some_and(|c| {
        !matches!(
            c,
            ' ' | '\t' | '（' | '(' | '：' | ':' | '，' | ',' | '。' | '.'
        )
    }) {
        return None;
    }
    Some(&trimmed[.."qq_".len() + end])
}

/// 「这句话不是冲我来的，我就在旁边看着」这类自我交代。
///
/// 群友本来就看得到谁在跟谁说话，不需要她复述一遍再声明自己退出。这种旁白
/// 一旦落进正文，而这一轮又没调发送工具，宿主会把正文当成台词发出去。
/// 2026-12-03 线上真实发过：「这句是鸦鸦跟月月说的，没叫我，我就不插了。」
///
/// 判据宁可漏、不可误伤：只有同时出现「排除自己」与「退出」两种标记，或
/// 「转述别人在聊」+「退出」且整句没有第二人称时，才当成旁白。
fn is_withdrawal_narration(text: &str) -> bool {
    // 真的台词会在旁边夹别的内容；超过这个长度的不再当旁白，交给正文原样发。
    if text.chars().count() > 40 {
        return false;
    }
    const NOT_FOR_ME: &[&str] = &[
        "没叫我",
        "没点我",
        "没提我",
        "没喊我",
        "没问我",
        "不是叫我",
        "不是对我",
        "不是跟我",
        "不是冲我",
        "没@我",
        "没艾特我",
    ];
    const WITHDRAW: &[&str] = &[
        "不插",
        "不掺和",
        "不参与",
        "不接",
        "不出声",
        "不吭声",
        "不说话",
        "不发言",
        "不搭腔",
        "不搭话",
        "潜水",
        "安静",
    ];
    if !WITHDRAW.iter().any(|marker| text.contains(marker)) {
        return false;
    }
    if NOT_FOR_ME.iter().any(|marker| text.contains(marker)) {
        return true;
    }
    // 「鸦鸦和月月在聊，我就不插了」：转述别人在聊，且没有对着谁说话。
    ["说的", "在聊", "聊天"]
        .iter()
        .any(|marker| text.contains(marker))
        && !text.contains('你')
        && !text.contains('您')
}

/// 去掉“晚安（这段已经收尾了，不硬续）”这类附加在正文末尾的舞台说明；
/// 纯括号说明返回空串。普通的“晚安（笑）”保持不动。
fn sanitize_reply_text(text: &str) -> String {
    let trimmed = text.trim();
    if is_pure_parenthetical(trimmed) {
        return String::new();
    }
    if is_withdrawal_narration(trimmed) {
        tracing::warn!("[surf] 模型把「我不插话」的自我交代写进了正文，这条不发送");
        return String::new();
    }
    if let Some(tool) = leaked_tool_name(trimmed) {
        tracing::warn!("[surf] 模型把工具名写进了正文（{tool}），这条不发送");
        return String::new();
    }
    let mut out = trimmed;
    for (open, close) in [('（', '）'), ('(', ')')] {
        let Some(index) = out.rfind(open) else {
            continue;
        };
        if !out.ends_with(close) {
            continue;
        }
        let inner = &out[index + open.len_utf8()..out.len() - close.len_utf8()];
        if inner.chars().count() <= 40
            && META_NOTE_MARKERS
                .iter()
                .any(|marker| inner.contains(marker))
        {
            out = out[..index].trim_end();
            break;
        }
    }
    out.to_string()
}

/// Deliver the assistant's final text as the reply it is.
///
/// Goes through `qq_send_message` so the token guard, the sensitive-content
/// audit and the outbound ledger apply exactly as a tool send would.
async fn send_text_reply<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    key: &str,
    text: &str,
    now: f64,
) -> Option<ToolOutcome> {
    let text = sanitize_reply_text(text);
    if text.is_empty() {
        return None;
    }
    let token = host
        .conversations
        .get(key)
        .map(|st| st.get("agentToken").to_string_or_empty())
        .unwrap_or_default();
    if token.is_empty() {
        return None;
    }
    let args = serde_json::json!({"key": key, "token": token, "messages": text});
    let outcome = tools::invoke_with_store(
        host,
        store,
        qq,
        "qq_send_message",
        &args,
        now,
        tools::TurnMode::Chat,
    )
    .await;
    Some(outcome)
}

fn account_tool(
    host: &mut Host,
    state: &mut Drive,
    call: &ToolCall,
    outcome: &ToolOutcome,
    now: f64,
) {
    let name = crate::allowlist::canonical_name(&call.name);
    if state.publication == Some(name) {
        state.publication = None;
    }
    if !matches!(state.mode, TurnMode::Game { .. })
        && let Some(st) = host.conversations.get_mut(&state.key)
    {
        crate::experiences::record_tool(st, name, outcome, now);
        if !outcome.is_error
            && matches!(
                name,
                "qq_wait_for_messages" | "qq_get_unread_messages" | "qq_get_context_snapshot"
            )
        {
            // 一轮里等到的新 @ 也要能答。只看这一批实际读到的消息，
            // 新消息可以收回先前的权限，不能在半途授予代发或主人权限。
            let through = tools::read_through(st);
            if through > state.through {
                state.publication = None;
                let mut directed = false;
                let mut other_sender = false;
                for msg in st.get("unread").as_array().unwrap_or_default() {
                    let seq = msg.get("seq").to_number();
                    if !(seq > state.through as f64 && seq <= through as f64)
                        || msg.get("history").is_true()
                        || msg.get("isSelf").is_true()
                    {
                        continue;
                    }
                    other_sender |= !msg.get("isOwner").is_true();
                    directed |= crate::pacing::stored_addresses(
                        msg,
                        &host.matcher,
                        &host.cfg.self_user_id,
                        &host.pack.name,
                    );
                }
                if state.key.starts_with("group:") {
                    if other_sender {
                        st.set("wakeOwner", Val::Bool(false));
                    }
                    if directed {
                        state.speech = Speech::Direct;
                    }
                }
                state.through = through;
            }
        }
    }
    if let TurnMode::Plan(run) = state.mode
        && crate::plan::note_activity(&mut host.plans, &state.key, run, name, outcome, now)
    {
        host.plans_dirty = true;
    }
    if outcome.sent_held {
        state.held += 1;
    }
    // 只有发到**本会话**才算这一轮已经开过口。代发（qq_relay_group_message）
    // 的 key 是目标群，不能因此吞掉回执给主人的那句文本。
    let sent = outcome.value.get("sent").to_number() > 0.0;
    let sent_key = outcome.value.get("key").to_string_or_empty();
    if sent && (sent_key.is_empty() || sent_key == state.key) {
        state.sent = true;
    }
    if outcome.closed_turn {
        state.closed = true;
    }
    if outcome.settle_turn {
        state.closed = true;
        state.halt = true;
    }
    log_result(
        host,
        &state.key,
        &state.session_id,
        &call.name,
        outcome,
        now,
    );
    if outcome.is_error {
        let error = outcome.value.get("error").to_string_or_empty();
        let session_id = state.session_id.clone();
        if let Some(reason) = state.guard.note_tool_error(&session_id, &call.name, &error) {
            state.stopped = Some(reason.reason);
            record_gate(host, &state.key, now, reason.code);
            state.halt = true;
        }
    }
    if host.cfg.attach_inbound_images && call.name == "qq_get_message_images" && !outcome.is_error {
        // 字节走 `ToolOutcome::images` 侧通道：`value` 里只有 mime/字节数，
        // 否则整张图的 base64 会作为工具结果正文进模型上下文。
        absorb_tool_images(&mut state.messages, state.wake_user, &outcome.images);
    }
    state.messages.push(ChatMessage {
        role: "tool".into(),
        content: outcome.value.to_json_string(),
        tool_calls: Vec::new(),
        tool_call_id: call.id.clone(),
        images: Vec::new(),
    });
}

/// `qq_get_message_images` already fetched the bytes. Keep them on the wake's
/// current user turn so the next completion can send them as image parts.
/// When the wake preload already filled [`tools::WAKE_IMAGE_LIMIT`], drop the
/// oldest preload slots so the current on-demand fetch can still ride.
fn absorb_tool_images(
    messages: &mut [ChatMessage],
    wake_user: Option<usize>,
    extra: &[ImageBytes],
) {
    let Some(user) = wake_user
        .and_then(|index| messages.get_mut(index))
        .filter(|message| message.role == "user")
    else {
        return;
    };
    for image in extra {
        if user.images.iter().any(|have| have.base64 == image.base64) {
            continue;
        }
        if user.images.len() >= tools::WAKE_IMAGE_LIMIT {
            user.images.remove(0);
        }
        user.images.push(image.clone());
    }
}

fn finish_drive(host: &mut Host, mut state: Drive, now: f64) -> LoopOutcome {
    // tick 回合不是「她被叫醒却没动静」：不挖树、不走路都是合法决定，
    // 不能让它在 QQ 的 no-action 计数里积累成「她一直不理人」。
    if !state.stale && state.mode == TurnMode::Chat {
        finish_no_action(host, &state.key, now, state.closed);
    }
    if let Some(st) = host.conversations.get_mut(&state.key) {
        st.set("agentBusy", Val::Bool(false));
        if st.get("pendingWait").is_object() {
            st.set("pendingWait", Val::Null);
        }
        if st.get("pendingAsk").is_object() {
            st.set("pendingAsk", Val::Null);
        }
    }
    state.guard.end(&state.session_id);
    LoopOutcome::Done(AgentReport {
        key: state.key,
        steps: state.steps,
        held: state.held,
        stopped: state.stopped,
        text: state.text,
    })
}

fn finish_no_action(host: &mut Host, key: &str, now: f64, closed: bool) {
    let Some(st) = host.conversations.get_mut(key) else {
        return;
    };
    if closed || st.get("lastActionAt").to_number() >= now {
        if let Val::Obj(_) = st.get("wakeConfig") {
            let mut wc = st.get("wakeConfig").clone();
            wc.set("noActionCount", Val::Num(0.0));
            st.set("wakeConfig", wc);
        }
        return;
    }
    let mut wc = st.get("wakeConfig").clone();
    let count = wc.get("noActionCount").to_number() + 1.0;
    if count >= NO_ACTION_LIMIT {
        let mut fresh = default_wake_config(&host.pack);
        fresh.set("noActionCount", Val::Num(0.0));
        st.set("wakeConfig", fresh);
    } else {
        wc.set("noActionCount", Val::Num(count));
        st.set("wakeConfig", wc);
    }
}

fn record_usage(
    host: &mut Host,
    key: &str,
    session_id: &str,
    completion: &Completion,
    request_messages: &[ChatMessage],
    now: f64,
    step: f64,
) {
    let (buckets, estimated) = match &completion.usage {
        Some(usage) => (
            UsageBuckets::from_provider(
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.cached_tokens,
            ),
            false,
        ),
        None => {
            // provider 不返回 usage（本地端点、未开 stream_options 的中转）时
            // 不能直接 return：`daily_cost_cny` 不涨，`max_daily_cost_cny`
            // 这道闸就永远不触发。用与 metrics 同口径的估算兜底，并在账本上
            // 标 `estimated`，读的人知道这不是精确值。
            let mut prompt = 0.0;
            for message in request_messages {
                prompt += pricing::estimate_tokens(&message.content);
                for call in &message.tool_calls {
                    prompt += pricing::estimate_tokens(&call.name);
                    prompt += pricing::estimate_tokens(&call.arguments.to_string());
                }
            }
            (
                UsageBuckets {
                    cache_miss: prompt.round(),
                    cache_hit: 0.0,
                    cache_write: 0.0,
                    output: pricing::estimate_tokens(&completion.content).round(),
                    reasoning: 0.0,
                },
                true,
            )
        }
    };
    let model = if completion.model.is_empty() {
        "deepseek-flash"
    } else {
        completion.model.as_str()
    };
    let (cny, unknown_model) = pricing::price_usage(buckets, model, now);
    host.cfg.charge_daily_cost(now, cny);
    host.ledger_seq += 1.0;
    let packed = Val::obj()
        .with("cacheMiss", buckets.cache_miss)
        .with("cacheHit", buckets.cache_hit)
        .with("cacheWrite", buckets.cache_write)
        .with("output", buckets.output)
        .with("input", buckets.cache_miss + buckets.cache_hit)
        .with("reasoning", buckets.reasoning);
    let mut line = ledger_line(
        "turn",
        now,
        session_id,
        key,
        host.ledger_seq,
        model,
        pricing::provider_for(model),
        &packed,
        Some((1.0, step, 0.0)),
    );
    line.set("cny", Val::Num(cny));
    line.set("estimated", Val::Bool(estimated || unknown_model));
    host.ledger.push(line);
}

fn record_turn(
    host: &mut Host,
    key: &str,
    now: f64,
    content: &str,
    calls: &[ToolCall],
    finish: Option<&str>,
) {
    let Some(st) = host.conversations.get_mut(key) else {
        return;
    };
    let mut turns = st
        .get("modelTurns")
        .as_array()
        .map(|a| a.to_vec())
        .unwrap_or_default();
    let names: Vec<Val> = calls.iter().map(|c| Val::str(c.name.as_str())).collect();
    turns.push(
        Val::obj()
            .with("at", iso(now))
            .with("content", content)
            .with("toolCalls", Val::Arr(names))
            .with("finishReason", finish.unwrap_or("")),
    );
    if turns.len() > 40 {
        turns = turns.split_off(turns.len() - 40);
    }
    st.set("modelTurns", Val::Arr(turns));
}

fn log_call(host: &mut Host, key: &str, session_id: &str, call: &ToolCall, now: f64) {
    let entry = Val::obj()
        .with("type", "call")
        .with("time", iso(now))
        .with("key", key)
        .with("sessionId", session_id)
        .with("tool", call.name.as_str())
        .with("args", tools::redact_args(host, &call.arguments));
    host.audits
        .push(("tool-calls", journal::tool_call(&entry, now)));
}

fn log_result(
    host: &mut Host,
    key: &str,
    session_id: &str,
    tool: &str,
    outcome: &ToolOutcome,
    now: f64,
) {
    let error = if outcome.is_error {
        outcome.value.get("error").to_string_or_empty()
    } else {
        String::new()
    };
    let mut entry = Val::obj()
        .with("type", "result")
        .with("time", iso(now))
        .with("key", key)
        .with("sessionId", session_id)
        .with("tool", tool)
        .with("ok", !outcome.is_error);
    if !error.is_empty() {
        entry.set("error", Val::str(error));
    }
    if tool == "qq_get_message_images" {
        entry.set("imageBytes", outcome.value.get("imageBytes").clone());
        if outcome.value.get("alreadyInContext").truthy() {
            entry.set("alreadyInContext", Val::Bool(true));
        }
        let errors = outcome.value.get("imageErrors");
        if errors
            .as_array()
            .map(|items| !items.is_empty())
            .unwrap_or(false)
        {
            entry.set("imageErrors", errors.clone());
        }
    }
    host.audits
        .push(("tool-calls", journal::tool_call(&entry, now)));
}

fn record_gate(host: &mut Host, key: &str, now: f64, code: &str) {
    let event = Val::obj()
        .with("kind", "cost")
        .with("event", code)
        .with("action", "stopped")
        .with("gate", "turn-guard")
        .with("subject", Val::obj().with("key", key));
    host.audits.push((
        "gate-events",
        journal::gate_event(&event, now, &format!("gate-{}", now as u64)),
    ));
}

#[cfg(test)]
mod activity_tests;
#[cfg(test)]
mod conversation_tests;
#[cfg(test)]
mod delivery_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbound::{Host, HostCfg};
    use crate::persona::RolePack;
    use crate::qq_port::{MapPort, NoQq};
    use crate::rng::SeqRng;
    use crate::rollout::RolloutStage;
    use crate::runtime::{Decision, InboundMessage, Kind};
    use crate::store::memory::InMemoryMemoryCardStore;

    pub(super) fn host() -> Host {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.owner_qq = "10001".into();
        cfg.rollout = RolloutStage::Full;
        cfg.self_user_id = "1".into();
        cfg.admin = Val::obj()
            .with("qq", "10001")
            .with("displayName", "甲")
            .with("gentle", true);
        Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.9, 0.9, 0.9])))
    }

    pub(super) fn private_msg(text: &str) -> InboundMessage {
        InboundMessage {
            kind: Kind::Private,
            conversation_id: 10001,
            user_id: 10001,
            self_id: 1,
            message_id: 1,
            display_name: "甲".into(),
            plain: text.into(),
            segments: Val::Arr(vec![]),
            is_owner: true,
            quote_target_is_self: false,
            sender_blocked: false,
        }
    }

    fn group_msg(text: &str) -> InboundMessage {
        InboundMessage {
            kind: Kind::Group,
            conversation_id: 20002,
            user_id: 30003,
            self_id: 1,
            message_id: 2,
            display_name: "乙".into(),
            plain: text.into(),
            segments: Val::Arr(vec![]),
            is_owner: false,
            quote_target_is_self: false,
            sender_blocked: false,
        }
    }

    /// The fixed system must speak as the live persona. Rendering replaces
    /// the template's 小鲸鱼 identity with the one from the wake prompt.
    ///
    /// Mutation: skip `render_preset` → red.
    #[test]
    fn system_prompt_renders_the_role_pack_persona() {
        let prompt = reserved2_system_prompt(&RolePack::yunxi());
        assert!(prompt.contains("（芸汐）"), "{prompt}");
        assert!(
            !prompt.contains("小鲸鱼"),
            "the fixed system keeps the template persona: {prompt}"
        );
    }

    #[test]
    fn system_prompt_carries_the_tool_protocol() {
        let prompt = reserved2_system_prompt(&RolePack::yunxi());
        // 普通发言和后台回执明确分流。
        assert!(prompt.contains("发言优先用发送工具"), "{prompt}");
        assert!(prompt.contains("qq_send_message"));
        assert!(prompt.contains("workshop_open"));
        assert!(!prompt.contains("prefix:"));
        // 群聊段落仍在基础预设里；私聊会话在 begin_run 里单独剔除。
        assert!(prompt.contains("【群聊不是客服队列】"), "{prompt}");
        assert!(prompt.contains("【主动开话题"), "{prompt}");
    }

    /// 潜水/不接话是**动作**，不是台词。2026-12-01 用户点名：
    /// 「群里正热闹，我插不上话，就先安静看着吧。」这种句子不许发到群里。
    ///
    /// 旧提示词在两处写着「插不上就安静看」，且禁令把正文说成群友看不到的
    /// 东西——模型于是把「我要安静了」写进正文，而这一轮没有工具调用，
    /// 正文就是她说的话，会照发。变异：把这两句改回「插不上就安静看」⇒ 红。
    #[test]
    fn system_prompt_forbids_narrating_its_own_silence() {
        let prompt = reserved2_system_prompt(&RolePack::yunxi());
        assert!(prompt.contains("插不上就不发"), "{prompt}");
        assert!(!prompt.contains("插不上就安静看"), "{prompt}");
        assert!(!prompt.contains("插不上再安静看"), "{prompt}");
        assert!(prompt.contains("不要用一句台词广播自己的决定"), "{prompt}");
        // 判断归属同样不是台词：2026-12-03 线上发过
        // 「这句是鸦鸦跟月月说的，没叫我，我就不插了。」
        assert!(
            prompt.contains("不要写“这句是某某跟某某说的，没叫我，我就不插了”"),
            "{prompt}"
        );
        // 被直接问到时仍有纯文本兜底。
        assert!(
            !prompt.contains("群友只会在你调用发送工具后看到消息"),
            "{prompt}"
        );
    }

    /// 看不懂不是开口的理由。2026-12-01 用户点名：
    /// 「这串表情是在表达什么，我有点没看懂」这种追问不许出现——没看懂就不追问。
    ///
    /// 旧提示词只说了「不要复述/分析」和「不要猜图里内容」，没说不许**问对方**，
    /// 于是她把没底写成问句发了出去。变异：删掉这条规则 ⇒ 红。
    #[test]
    fn system_prompt_does_not_ask_what_a_sticker_means() {
        let prompt = reserved2_system_prompt(&RolePack::yunxi());
        assert!(prompt.contains("没看懂的表情包"), "{prompt}");
        assert!(
            prompt.contains("不要追问“这是什么意思、在表达什么”"),
            "{prompt}"
        );
    }

    /// 图片预载卡住时不能拖住整轮，更不能把这一轮整个吞掉：超过预算就丢图、
    /// 照常用文本回复。2026-11-12 09:44 群 784469488：一条 @ 被十分钟前的
    /// 两张旧图拖到 4s，整轮被判 stale，直呼没有回。
    ///
    /// 变异：把 `images_dropped` 并回放弃条件 ⇒ `live.state.stale` 为真，红。
    struct SlowImage;

    impl crate::qq_port::QqPort for SlowImage {
        fn query<'a>(
            &'a mut self,
            query: crate::qq_port::QqQuery,
        ) -> crate::qq_port::BoxFuture<'a, crate::qq_port::QqAnswer> {
            let slow = matches!(query, crate::qq_port::QqQuery::Image { .. });
            Box::pin(async move {
                if slow {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                crate::qq_port::QqAnswer::Missing
            })
        }
    }

    #[tokio::test]
    async fn a_slow_wake_image_still_answers_the_turn() {
        let mut host = host();
        host.cfg.attach_inbound_images = true;
        let mut store = InMemoryMemoryCardStore::new();
        let mut picture = private_msg("看这张");
        picture.message_id = 7;
        picture.segments = Val::Arr(vec![
            Val::obj()
                .with("type", "image")
                .with("data", Val::obj().with("file", "slow").with("url", "")),
        ]);
        let report = host.handle_message(&picture, &mut store, 1_000.0);
        assert!(matches!(report.decision, Decision::Wake { .. }));

        let budget = WakeBudget {
            quote: Duration::from_millis(10),
            image: Duration::from_millis(20),
            stale_after: Duration::from_secs(1),
        };
        let mut port = SlowImage;
        let live = begin_run_with_budget(
            &mut host,
            "private:10001",
            "wake",
            &mut port,
            2_000.0,
            AgentOptions::default(),
            budget,
        )
        .await;
        assert!(!live.state.stale, "图片超时不能让整轮作废");
        match prep_turn(&mut host, &mut store, &mut port, live, 2_000.0).await {
            TurnPrep::NeedCompletion { request, .. } => {
                let user = request
                    .messages
                    .iter()
                    .rfind(|message| message.role == "user")
                    .expect("wake turn");
                assert!(user.images.is_empty(), "拉不到的图不该挂在用户消息上");
            }
            _ => panic!("丢图之后仍然要问模型，不能整轮放弃"),
        }
    }

    /// 预载真的卡住（引用消息的 `get_msg` 不返回）时，兜底超时触发，也必须
    /// 丢图继续，不能把整轮作废。
    ///
    /// 变异：把 `images_dropped` 并回放弃条件 ⇒ `live.state.stale` 为真，红。
    struct SlowQuote;

    impl crate::qq_port::QqPort for SlowQuote {
        fn query<'a>(
            &'a mut self,
            query: crate::qq_port::QqQuery,
        ) -> crate::qq_port::BoxFuture<'a, crate::qq_port::QqAnswer> {
            let slow = matches!(query, crate::qq_port::QqQuery::GetMsg { .. });
            Box::pin(async move {
                if slow {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                crate::qq_port::QqAnswer::Missing
            })
        }
    }

    #[tokio::test]
    async fn a_hung_wake_preload_still_answers_the_turn() {
        let mut host = host();
        host.cfg.attach_inbound_images = true;
        let mut store = InMemoryMemoryCardStore::new();
        let report = host.handle_message(&private_msg("看这张"), &mut store, 1_000.0);
        assert!(matches!(report.decision, Decision::Wake { .. }));
        // 未读里挂一个指向未知消息的引用：`media_for_id` 只能去问 OneBot，
        // 而这正是兜底要防的那条没有自己超时的查询。
        {
            let st = host.conversations.get_mut("private:10001").unwrap();
            let unread = st.get("unread").as_array().unwrap_or(&[]).to_vec();
            let rebuilt: Vec<Val> = unread
                .into_iter()
                .map(|mut msg| {
                    msg.set("replyMessageId", Val::str("999999"));
                    msg
                })
                .collect();
            st.set("unread", Val::Arr(rebuilt));
        }

        let budget = WakeBudget {
            quote: Duration::from_millis(10),
            image: Duration::from_millis(150),
            stale_after: Duration::from_secs(1),
        };
        let mut port = SlowQuote;
        let live = begin_run_with_budget(
            &mut host,
            "private:10001",
            "wake",
            &mut port,
            2_000.0,
            AgentOptions::default(),
            budget,
        )
        .await;
        assert!(!live.state.stale, "预载卡住也不能让整轮作废");
        match prep_turn(&mut host, &mut store, &mut port, live, 2_000.0).await {
            TurnPrep::NeedCompletion { .. } => {}
            _ => panic!("预载卡住之后仍然要问模型"),
        }
    }

    /// 准备真的拖过了 `stale_after` 仍然放弃：这条防的是“等她开口时群已经
    /// 刷过去 30 多条”。丢图继续并不等于取消这个上限。
    ///
    /// 变异：去掉 `started.elapsed() >= budget.stale_after` 判断 ⇒ 红。
    #[tokio::test]
    async fn preparation_over_the_stale_budget_still_gives_up() {
        let mut host = host();
        host.cfg.attach_inbound_images = false;
        let mut store = InMemoryMemoryCardStore::new();
        let report = host.handle_message(&private_msg("在吗"), &mut store, 1_000.0);
        assert!(matches!(report.decision, Decision::Wake { .. }));

        let budget = WakeBudget {
            quote: Duration::from_millis(10),
            image: Duration::from_millis(20),
            stale_after: Duration::ZERO,
        };
        let mut port = NoQq;
        let live = begin_run_with_budget(
            &mut host,
            "private:10001",
            "wake",
            &mut port,
            2_000.0,
            AgentOptions::default(),
            budget,
        )
        .await;
        assert!(live.state.stale, "准备超过 stale_after 就该放弃这一轮");
        match prep_turn(&mut host, &mut store, &mut port, live, 2_000.0).await {
            TurnPrep::Done(report) => {
                assert_eq!(report.stopped.as_deref(), Some("wake-stale"));
                assert_eq!(report.steps, 0);
            }
            _ => panic!("stale wake must not ask the model"),
        }
        assert!(
            !host
                .conversations
                .get("private:10001")
                .unwrap()
                .get("agentBusy")
                .is_true(),
            "abandoning the wake must release the session"
        );
    }

    #[tokio::test]
    async fn deferred_queries_resume_one_tool_at_a_time_before_sending() {
        use crate::qq_port::{QqAnswer, ToolReads};
        use serde_json::json;

        struct Deferred(ToolReads);
        impl QqPort for Deferred {
            fn query(&mut self, query: QqQuery) -> BoxFuture<'_, QqAnswer> {
                panic!("工具应把查询交给宿主：{query:?}");
            }

            fn tool_reads(&mut self) -> Option<&mut ToolReads> {
                Some(&mut self.0)
            }
        }

        let mut host = host();
        let key = "private:10001";
        host.cfg.deliver_outbound = false;
        let mut conversation = crate::social::new_conversation(&host.pack);
        conversation.set("agentToken", Val::str("token"));
        host.conversations.insert(key.into(), conversation);
        let mut port = Deferred(ToolReads::default());
        let mut store = InMemoryMemoryCardStore::new();
        let now = 1_793_000_000_000.0;
        let live = begin_run(
            &mut host,
            key,
            "wake",
            &mut port,
            now,
            AgentOptions::default(),
        )
        .await;
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "qq_send_image".into(),
            arguments: json!({"key":key, "token":"token", "messageId":"42"}),
        };
        let completion = Completion {
            content: String::new(),
            tool_calls: vec![call("a"), call("b")],
            finish_reason: Some("tool_calls".into()),
            usage: None,
            model: "test".into(),
        };
        let mut prep =
            absorb_completion(&mut host, &mut store, &mut port, live, Ok(completion), now).await;
        let get_msg = QqQuery::GetMsg { message_id: 42 };
        let message = QqAnswer::Json(json!({
            "user_id": 10001, "message":[{"type":"image","data":{"file":"photo"}}]
        }));
        // 同一个工具先取消息再取图，后一条工具必须重新查询同一个消息号。
        for (expected, answer, held) in [
            (get_msg.clone(), message.clone(), 0),
            (
                QqQuery::Image {
                    file: Some("photo".into()),
                    url: None,
                },
                QqAnswer::Image {
                    mime: "image/png".into(),
                    base64: "YQ==".into(),
                },
                0,
            ),
            (get_msg, message, 1),
        ] {
            let TurnPrep::NeedQuery { query, live } = prep else {
                panic!("未向宿主请求 {expected:?}");
            };
            assert_eq!(query, expected);
            assert_eq!(live.state.held, held);
            if held == 1 {
                // 等待第二个工具的查询时令牌失效，不能使用旧凭据继续发送。
                host.conversations
                    .get_mut(key)
                    .unwrap()
                    .set("agentToken", Val::str("new"));
            }
            port.0.insert(query, answer);
            prep = prep_turn(&mut host, &mut store, &mut port, *live, now).await;
        }
        let TurnPrep::NeedCompletion { request, live } = prep else {
            panic!("两个工具应已返回");
        };
        assert_eq!(live.state.held, 1);
        let results: Vec<_> = request
            .messages
            .iter()
            .filter(|m| m.role == "tool")
            .collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].tool_call_id, "a");
        assert_eq!(results[1].tool_call_id, "b");
        assert!(results[1].content.contains("agent token 无效"));
        let events: Vec<_> = host
            .audits
            .iter()
            .filter(|(kind, _)| *kind == "tool-calls")
            .map(|(_, event)| event.get("type").to_string_or_empty())
            .collect();
        assert_eq!(events, ["call", "result", "call", "result"]);
        assert!(port.0.is_empty());
    }

    #[tokio::test]
    async fn private_agent_mid_completion_still_allows_group_ingest() {
        let mut host = host();
        let mut store = InMemoryMemoryCardStore::new();
        let mut port = NoQq;
        let _ = host.handle_message(&private_msg("hi"), &mut store, 1_000.0);
        let live = begin_run(
            &mut host,
            "private:10001",
            "wake",
            &mut port,
            2_000.0,
            AgentOptions::default(),
        )
        .await;
        let prep = prep_turn(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            &mut port,
            live,
            2_000.0,
        )
        .await;
        let TurnPrep::NeedCompletion { live, .. } = prep else {
            panic!("expected NeedCompletion before any model call");
        };
        assert!(
            host.conversations
                .get("private:10001")
                .is_some_and(|st| st.get("agentBusy").is_true())
        );
        // While the private agent is mid-flight (busy, awaiting completer), a
        // group message must still ingest on the same Host — surf_entry drops
        // the session lock across Completer::complete.
        let group = host.handle_message(&group_msg("群里说话"), &mut store, 2_100.0);
        assert!(
            host.conversations.contains_key("group:20002"),
            "group conversation should be created during private agent busy"
        );
        assert!(
            matches!(
                group.decision,
                Decision::Wake { .. } | Decision::Ingest | Decision::Blocked { .. }
            ),
            "group decision should complete, got {:?}",
            group.decision
        );
        let done = absorb_completion(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            &mut port,
            *live,
            Ok(Completion {
                content: String::new(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
                model: "deepseek-flash".into(),
            }),
            2_200.0,
        )
        .await;
        assert!(matches!(done, TurnPrep::Done(_)));
        assert!(
            host.conversations
                .get("private:10001")
                .is_some_and(|st| !st.get("agentBusy").is_true())
        );
    }

    pub(super) fn line(sender: &str, text: &str, is_self: bool, origin: &str, at: f64) -> Val {
        Val::obj()
            .with("sender", sender)
            .with("plain", text)
            .with("text", text)
            .with("tail", text)
            .with("isSelf", is_self)
            .with("origin", origin)
            .with("time", at)
    }

    pub(super) fn conversation(
        host: &Host,
        recent: Vec<Val>,
        unread: Vec<Val>,
        reason: &str,
        now: f64,
    ) -> Val {
        let last_seq = recent.len().max(unread.len()) as f64 + 1.0;
        let mut st = crate::social::new_conversation(&host.pack);
        st.set("recentMessages", Val::Arr(recent));
        st.set("unread", Val::Arr(unread));
        st.set("lastUnreadSeq", Val::Num(last_seq));
        st.set("lastWakeReason", Val::str(reason));
        st.set("wakeConfig", default_wake_config(&host.pack));
        st.set("lastAiReplyAt", Val::Num(now - 3_600_000.0));
        st
    }

    async fn first_request(host: &mut Host, key: &str, now: f64) -> CompletionRequest {
        let live = begin_run(
            host,
            key,
            "唤醒上下文",
            &mut NoQq,
            now,
            AgentOptions::default(),
        )
        .await;
        let prep = prep_turn(
            host,
            &mut InMemoryMemoryCardStore::new(),
            &mut NoQq,
            live,
            now,
        )
        .await;
        let TurnPrep::NeedCompletion { request, .. } = prep else {
            panic!("expected NeedCompletion before any model call");
        };
        request
    }

    /// The wake is a real chat: fixed system, runtime system, then her own
    /// verified lines as `assistant`, others as `user`, current unread last.
    /// Account history that cannot be verified goes into a system notice.
    ///
    /// Mutation: render verified self as `user` (or fold the unverified line
    /// into assistant) → red.
    #[tokio::test]
    async fn begin_run_builds_a_multi_turn_chat_not_a_user_json_blob() {
        let mut host = host();
        let key = "private:10001";
        let now = 1_793_000_000_000.0;
        let mut st = conversation(
            &host,
            vec![
                line("甲", "你在吗", false, "", now - 120_000.0),
                line("我", "我在", true, "bot", now - 60_000.0),
                line("我", "刚忙完", true, "bot", now - 55_000.0),
                line(
                    "我",
                    "我没说过这句",
                    true,
                    "self_unverified",
                    now - 40_000.0,
                ),
            ],
            vec![
                Val::obj()
                    .with("seq", 4.0)
                    .with("sender", "甲")
                    .with("plain", "问你个事")
                    .with("text", "问你个事")
                    .with("time", now - 5_000.0),
            ],
            "atMention",
            now,
        );
        st.set("lastAiReplyAt", Val::Num(now - 55_000.0));
        host.conversations.insert(key.to_string(), st);

        let request = first_request(&mut host, key, now).await;
        let roles: Vec<(&str, &str)> = request
            .messages
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect();
        assert_eq!(roles.len(), 5, "{roles:?}");
        assert_eq!(roles[0].0, "system");
        assert!(roles[0].1.contains("发言优先用发送工具"), "{}", roles[0].1);
        assert!(
            !roles[0].1.contains("【群聊不是客服队列】"),
            "private prompt still carries the group-queue section: {}",
            roles[0].1
        );
        assert!(
            !roles[0].1.contains("【主动开话题"),
            "private prompt still carries the group topic-starter section: {}",
            roles[0].1
        );
        assert!(
            roles[0].1.contains("【反 AI 味"),
            "only the two group sections should be dropped: {}",
            roles[0].1
        );
        assert_eq!(roles[1], ("user", "[甲] 你在吗"));
        assert_eq!(roles[2], ("assistant", "我在\n刚忙完"));
        assert_eq!(roles[3], ("user", "[甲] 问你个事"));
        // The wake context is the last message: the model must read the
        // "act through tools" instructions right after the new message.
        assert_eq!(roles[4].0, "system");
        assert!(roles[4].1.contains("唤醒上下文"), "{}", roles[4].1);
        assert!(
            roles[4].1.contains("【账号历史（未验证）】") && roles[4].1.contains("我没说过这句"),
            "unverified account history is a system notice: {}",
            roles[4].1
        );
        assert!(
            roles[4].1.contains("【已读水位】") && roles[4].1.contains("seq 4"),
            "the read watermark must reach the model: {}",
            roles[4].1
        );
        assert!(
            !request
                .messages
                .iter()
                .any(|message| message.content.contains("我没说过这句")
                    && message.role == "assistant"),
            "unverified self must never become an assistant turn"
        );
    }

    /// A proactive wake ends with a system trigger — it does not fabricate a
    /// user message that nobody sent.
    ///
    /// Mutation: append a `user` tick turn → red.
    #[tokio::test]
    async fn a_proactive_wake_ends_with_a_system_trigger() {
        let mut host = host();
        let key = "private:10001";
        let now = 1_793_000_000_000.0;
        let st = conversation(
            &host,
            vec![
                line("甲", "晚安", false, "", now - 3_700_000.0),
                line("我", "晚安", true, "bot", now - 3_600_000.0),
            ],
            vec![],
            "proactiveCheck",
            now,
        );
        host.conversations.insert(key.to_string(), st);

        let request = first_request(&mut host, key, now).await;
        let last = request.messages.last().expect("messages");
        assert_eq!(last.role, "system", "{}", last.content);
        assert!(last.content.contains("本轮没有新消息"), "{}", last.content);
        assert!(
            request
                .messages
                .iter()
                .all(|message| message.role != "user"),
            "a wake with no new messages must not fake a user turn: {:?}",
            request
                .messages
                .iter()
                .map(|message| (message.role.clone(), message.content.clone()))
                .collect::<Vec<_>>()
        );
    }

    fn usage_messages() -> Vec<ChatMessage> {
        vec![ChatMessage {
            role: "user".into(),
            content: "你好，今天过得怎么样？".into(),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
            images: Vec::new(),
        }]
    }

    /// provider 不报 usage 时也必须计入日花费，否则 `maxDailyCostCNY` 永不触发。
    ///
    /// 变异：把 `record_usage` 的 `None =>` 分支改回 `return`，本用例红。
    #[test]
    fn missing_provider_usage_still_charges_the_daily_budget() {
        let mut host = host();
        let completion = Completion {
            content: "还行。".into(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: None,
            model: "deepseek-flash".into(),
        };
        record_usage(
            &mut host,
            "private:10001",
            "surf:private:10001",
            &completion,
            &usage_messages(),
            1_793_000_000_000.0,
            1.0,
        );
        assert!(
            host.cfg.daily_cost_cny > 0.0,
            "没有 usage 也必须计入成本: {}",
            host.cfg.daily_cost_cny
        );
        let line = host.ledger.last().expect("应记一笔");
        assert!(line.get("estimated").is_true(), "{line:?}");
        assert!(line.get("cny").to_number() > 0.0, "{line:?}");
    }

    /// 直接来信下仍有正文兜底，但不能把沉默的决定当成台词。
    #[tokio::test]
    async fn direct_wake_keeps_silence_narration_out_of_qq() {
        let now = 1_793_000_000_000.0;
        for key in ["private:10001", "group:20002"] {
            for (content, should_send) in [
                ("没有新消息，也没有自然想接的话题，就先安静着。", false),
                ("本轮没有新消息，先保持沉默。", false),
                ("（没有新消息，就先安静着）。", false),
                ("没有新消息，就先安静着～", false),
                (
                    "暂时没新消息，也没什么能接上的话题，我就先不打扰了。",
                    false,
                ),
                ("刚才那首歌叫什么？", true),
                ("没有新消息。", true),
                ("没有新消息，群里好安静。", true),
                ("没有新消息，你先安静一会儿。", true),
                ("没有新消息，我就先安静地看书了。", true),
                ("“没有新消息，就先安静着。”是原话吗？", true),
                ("没有新消息，就先安静着吗？", true),
            ] {
                let mut host = host();
                host.cfg.deliver_outbound = true;
                let msg = line("甲", "芸汐在吗", false, "", now)
                    .with("atSelf", true)
                    .with("seq", 1.0);
                let st = conversation(&host, vec![msg.clone()], vec![msg], "atMention", now);
                host.conversations.insert(key.into(), st);
                let mut port = MapPort {
                    deliver: true,
                    ..Default::default()
                };
                let mut model = Scripted {
                    turns: vec![Completion {
                        content: content.into(),
                        ..empty_completion()
                    }],
                };
                run(
                    &mut host,
                    &mut InMemoryMemoryCardStore::new(),
                    key,
                    "唤醒上下文",
                    &mut model,
                    &mut port,
                    now,
                    AgentOptions::default(),
                )
                .await
                .expect_done();
                assert_eq!(port.sent.len(), usize::from(should_send), "{key} {content}");
                if should_send {
                    assert!(
                        matches!(&port.sent[0], crate::qq_port::Outbound::Text { text, .. } if text == content)
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_stage_direction_is_not_sent_as_a_text_reply() {
        let mut host = host();
        host.cfg.deliver_outbound = true;
        let mut store = InMemoryMemoryCardStore::new();
        let _ = host.handle_message(&private_msg("hi"), &mut store, 1_000.0);
        let mut port = crate::qq_port::MapPort {
            deliver: true,
            ..Default::default()
        };
        let live = begin_run(
            &mut host,
            "private:10001",
            "wake",
            &mut port,
            2_000.0,
            AgentOptions::default(),
        )
        .await;
        let done = absorb_completion(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            &mut port,
            live,
            Ok(Completion {
                content: "（这段已经收尾了，不硬续）".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
                model: "deepseek-flash".into(),
            }),
            2_100.0,
        )
        .await;
        assert!(matches!(done, TurnPrep::Done(_)));
        assert!(
            port.sent.is_empty(),
            "舞台说明不应进入发送队列: {:?}",
            port.sent
        );
    }

    /// 群聊里「不是冲我来的」这种自我交代也不许当台词发出去。
    /// 2026-12-03 线上真实发过；那一轮没有工具调用，正文被照发了。
    #[tokio::test]
    async fn a_withdrawal_narration_is_not_sent_as_a_text_reply() {
        let mut host = host();
        host.cfg.deliver_outbound = true;
        let mut store = InMemoryMemoryCardStore::new();
        let _ = host.handle_message(&group_msg("鸦鸦：月月你看这个"), &mut store, 1_000.0);
        let mut port = crate::qq_port::MapPort {
            deliver: true,
            ..Default::default()
        };
        let live = begin_run(
            &mut host,
            "group:20002",
            "wake",
            &mut port,
            2_000.0,
            AgentOptions::default(),
        )
        .await;
        let done = absorb_completion(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            &mut port,
            live,
            Ok(Completion {
                content: "这句是鸦鸦跟月月说的，没叫我，我就不插了。".into(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".into()),
                usage: None,
                model: "deepseek-flash".into(),
            }),
            2_100.0,
        )
        .await;
        assert!(matches!(done, TurnPrep::Done(_)));
        assert!(
            port.sent.is_empty(),
            "自我交代不应进入发送队列: {:?}",
            port.sent
        );
    }

    #[test]
    fn stage_directions_are_not_spoken() {
        assert_eq!(sanitize_reply_text("（这段已经收尾了，不硬续）"), "");
        assert_eq!(sanitize_reply_text("(这段已经收尾了，不硬续)"), "");
        assert_eq!(sanitize_reply_text("（笑）"), "");
        assert_eq!(sanitize_reply_text("(^_^)"), "");
        assert_eq!(
            sanitize_reply_text("晚安（这段已经收尾了，不硬续）"),
            "晚安"
        );
        assert_eq!(sanitize_reply_text("晚安（笑）"), "晚安（笑）");
    }

    /// 判断归属是内心活动，不是台词。2026-12-03 线上真实发过
    /// 「这句是鸦鸦跟月月说的，没叫我，我就不插了。」——那一轮没调工具，
    /// 正文被当成台词照发了。
    ///
    /// 变异：删掉 `is_withdrawal_narration` 检查 → 前四条红。
    #[test]
    fn withdrawal_narration_is_not_spoken() {
        assert_eq!(
            sanitize_reply_text("这句是鸦鸦跟月月说的，没叫我，我就不插了。"),
            ""
        );
        assert_eq!(sanitize_reply_text("这句不是对我说的，我不参与。"), "");
        assert_eq!(sanitize_reply_text("不是冲我来的，我继续潜水。"), "");
        assert_eq!(sanitize_reply_text("鸦鸦和月月在聊，我就不插了。"), "");
        // 正常台词不误伤：第二人称、别的话题、只是提到“没叫我”。
        assert_eq!(
            sanitize_reply_text("我妈今天没叫我，我睡过头了。"),
            "我妈今天没叫我，我睡过头了。"
        );
        assert_eq!(
            sanitize_reply_text("你没叫我，我就自己来了。"),
            "你没叫我，我就自己来了。"
        );
        assert_eq!(
            sanitize_reply_text("不是对我说的，但我还是想说一句。"),
            "不是对我说的，但我还是想说一句。"
        );
        assert_eq!(
            sanitize_reply_text("你们聊，我不插了。"),
            "你们聊，我不插了。"
        );
        // 夹了真正想说的话（超过长度阈值）时整条保留，不替她删台词。
        assert_eq!(
            sanitize_reply_text(
                "这句是鸦鸦跟月月说的，没叫我，我就不插了，不过刚才那个梗我笑了半天，真的好好笑，下次我也要玩。"
            ),
            "这句是鸦鸦跟月月说的，没叫我，我就不插了，不过刚才那个梗我笑了半天，真的好好笑，下次我也要玩。"
        );
    }

    /// 模型偶尔把工具名当台词写出来（2026-11-30 线上真的发过
    /// "qq_close_conversation 收尾，这段已经聊完了。"）。工具名不能出现在用户眼前。
    /// 变异：删掉 `leaked_tool_name` 检查 → 前四条红。
    #[test]
    fn leaked_tool_names_are_not_spoken() {
        assert_eq!(
            sanitize_reply_text("qq_close_conversation 收尾，这段已经聊完了。"),
            ""
        );
        assert_eq!(sanitize_reply_text("qq_close_conversation"), "");
        assert_eq!(sanitize_reply_text("qq_send_message（两条）"), "");
        assert_eq!(sanitize_reply_text("  qq_wait_for_messages：等我一下"), "");
        // 不在开头的不动：她真在解释工具时保留原话。
        assert_eq!(
            sanitize_reply_text("群里有人问 qq_close_conversation 是干嘛的"),
            "群里有人问 qq_close_conversation 是干嘛的"
        );
        // `qq` 开头但不是工具名（没有下划线）不误伤。
        assert_eq!(sanitize_reply_text("qq空间见"), "qq空间见");
    }

    /// provider 报了 usage 就照实记账，不能标成估算。
    #[test]
    fn provider_usage_is_not_marked_estimated() {
        let mut host = host();
        let completion = Completion {
            content: "还行。".into(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: Some(ProviderUsage {
                prompt_tokens: 1_000.0,
                completion_tokens: 100.0,
                cached_tokens: 0.0,
            }),
            model: "deepseek-flash".into(),
        };
        record_usage(
            &mut host,
            "private:10001",
            "surf:private:10001",
            &completion,
            &usage_messages(),
            1_793_000_000_000.0,
            1.0,
        );
        let line = host.ledger.last().expect("应记一笔");
        assert!(!line.get("estimated").is_true(), "{line:?}");
        assert!(host.cfg.daily_cost_cny > 0.0);
    }

    // ── 游戏内自主决策（tick）回合 ─────────────────────────────────────
    //
    // 这一档的共同前提：tick 回合不是 QQ 对话。它只给游戏动作工具、只做一个
    // 动作、不发 QQ、也不进「她一直不理人」的计数。

    fn tick_options() -> AgentOptions {
        AgentOptions {
            mode: TurnMode::Tick,
            ..AgentOptions::default()
        }
    }

    pub(super) fn empty_completion() -> Completion {
        Completion {
            content: String::new(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".into()),
            usage: None,
            model: "deepseek-flash".into(),
        }
    }

    /// tick 回合只给游戏动作工具，并把输出压到 200 token。
    ///
    /// Mutation: `prep_turn` 的 tick 分支退回 `tool_specs()` → 名单里出现
    /// `qq_*` → red；`max_output_tokens` 改成 `None` → red。
    #[tokio::test]
    async fn tick_turn_offers_only_mc_action_tools_and_caps_output() {
        let mut host = host();
        let key = "private:10001";
        let now = 1_793_000_000_000.0;
        host.conversations.insert(
            key.into(),
            conversation(&host, vec![], vec![], "gameTick", now),
        );
        let live = begin_run(
            &mut host,
            key,
            "【游戏内自主决策】",
            &mut NoQq,
            now,
            tick_options(),
        )
        .await;
        let prep = prep_turn(
            &mut host,
            &mut InMemoryMemoryCardStore::new(),
            &mut NoQq,
            live,
            now,
        )
        .await;
        let TurnPrep::NeedCompletion { request, .. } = prep else {
            panic!("expected NeedCompletion before any model call");
        };
        let names: Vec<&str> = request
            .tools
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "mc_bot_chat",
                "mc_bot_goto",
                "mc_bot_follow",
                "mc_bot_mine",
                "mc_bot_stop",
                "mc_bot_goal",
                "mc_bot_craft",
                "mc_bot_smelt",
                "mc_bot_place",
                "mc_bot_dig",
                "mc_bot_tunnel",
                "mc_bot_container",
                "mc_bot_give",
                "mc_bot_sleep",
                "mc_bot_wake",
                "mc_bot_fish",
                "mc_bot_mount",
                "mc_bot_dismount",
                "mc_bot_plant",
                "mc_bot_pillar",
                "mc_bot_bridge",
                "mc_bot_attack",
                "mc_bot_plan",
            ],
            "tick 回合的工具集只该有游戏动作：{names:?}"
        );
        assert_eq!(
            request.max_output_tokens,
            Some(turn_guard::TICK_MAX_OUTPUT_TOKENS)
        );
        // 「本轮没有新消息，你可以接着说」是 QQ 闲聊的引导语，不能叠在情境卡后面。
        assert!(
            !request
                .messages
                .iter()
                .any(|message| message.content.contains("本轮没有新消息")),
            "tick 回合不该带 QQ 闲聊引导语"
        );
    }

    /// tick 回合做多一个动作就收工，不会回头再要一次 completion。
    ///
    /// Mutation: 去掉 `prep_turn` 里 `tick_mode && steps >= 1` 的早收尾 →
    /// Scripted 会给出第二轮（空）completion，`report.steps` 变 2 → red。
    #[tokio::test]
    async fn tick_turn_runs_at_most_one_action() {
        let mut host = host();
        let key = "private:10001";
        let now = 1_793_000_000_000.0;
        host.conversations.insert(
            key.into(),
            conversation(&host, vec![], vec![], "gameTick", now),
        );
        let mut completer = Scripted {
            turns: vec![Completion {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "t1".into(),
                    name: "mc_bot_stop".into(),
                    arguments: serde_json::json!({"key": key, "token": "t"}),
                }],
                finish_reason: Some("tool_calls".into()),
                usage: None,
                model: "deepseek-flash".into(),
            }],
        };
        let mut store = InMemoryMemoryCardStore::new();
        let mut port = MapPort {
            deliver: true,
            ..MapPort::default()
        };
        let report = run(
            &mut host,
            &mut store,
            key,
            "【游戏内自主决策】",
            &mut completer,
            &mut port,
            now,
            tick_options(),
        )
        .await
        .expect_done();
        assert_eq!(report.steps, 1, "tick 回合不该再要第二次 completion");
    }

    /// 卡里的决策正文是她的思考，不是台词：不发 QQ、也不进暂存。
    ///
    /// Mutation: 去掉 `absorb_completion` 里空 tool_calls 的 tick 早退 →
    /// 正文走 `send_text_reply` → `port.sent` 非空 → red。
    #[tokio::test]
    async fn tick_turn_keeps_its_thinking_out_of_qq() {
        let mut host = host();
        let key = "private:10001";
        let now = 1_793_000_000_000.0;
        host.conversations.insert(
            key.into(),
            conversation(&host, vec![], vec![], "gameTick", now),
        );
        let mut completer = Scripted {
            turns: vec![Completion {
                // 不是纯括号的思考：换成「（…）」会被 sanitize_reply_text 判成
                // 舞台说明直接丢掉，那样即使实现退化成「发到 QQ」也看不出来。
                content: "天快黑了，先回去。".into(),
                ..empty_completion()
            }],
        };
        let mut store = InMemoryMemoryCardStore::new();
        let mut port = MapPort {
            deliver: true,
            ..MapPort::default()
        };
        run(
            &mut host,
            &mut store,
            key,
            "【游戏内自主决策】",
            &mut completer,
            &mut port,
            now,
            tick_options(),
        )
        .await
        .expect_done();
        assert!(port.sent.is_empty(), "{:?}", port.sent);
        let st = host.conversations.get(key).unwrap();
        assert!(
            st.get("heldOutbound")
                .as_array()
                .is_none_or(|held| held.is_empty()),
            "tick 的正文不该进暂存发送"
        );
    }

    /// tick 回合不推进 QQ 的 no-action 计数（对照组证明这个计数器还在动）。
    ///
    /// Mutation: `finish_drive` 去掉 `state.mode == TurnMode::Chat` → tick 也 +1 → red。
    #[tokio::test]
    async fn tick_turn_does_not_count_as_an_ignored_wake() {
        let mut host = host();
        let key = "private:10001";
        let now = 1_793_000_000_000.0;
        host.conversations.insert(
            key.into(),
            conversation(&host, vec![], vec![], "gameTick", now),
        );
        let mut store = InMemoryMemoryCardStore::new();
        let mut port = MapPort::default();
        let mut tick = Scripted {
            turns: vec![empty_completion()],
        };
        run(
            &mut host,
            &mut store,
            key,
            "【游戏内自主决策】",
            &mut tick,
            &mut port,
            now,
            tick_options(),
        )
        .await
        .expect_done();
        let count = host
            .conversations
            .get(key)
            .unwrap()
            .get("wakeConfig")
            .get("noActionCount")
            .to_number();
        assert_eq!(count, 0.0, "tick 回合不该算作「被叫醒却没动静」");

        // 对照组：普通回合同样什么都没做，计数就该 +1。
        let mut idle = Scripted {
            turns: vec![empty_completion()],
        };
        run(
            &mut host,
            &mut store,
            key,
            "唤醒上下文",
            &mut idle,
            &mut port,
            now + 1.0,
            AgentOptions::default(),
        )
        .await
        .expect_done();
        let count = host
            .conversations
            .get(key)
            .unwrap()
            .get("wakeConfig")
            .get("noActionCount")
            .to_number();
        assert_eq!(count, 1.0, "普通回合的空转仍要计数");
    }
}
