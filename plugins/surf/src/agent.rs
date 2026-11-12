// SPDX-License-Identifier: GPL-3.0-only
//! reserved2 agent loop. A wake becomes a real chat: one fixed system message,
//! one runtime system message (the wake context plus system notices), the
//! recent turns as `assistant` / `user`, and the new messages as trailing user
//! turns (image messages keep their own turn) — or a system message when the
//! wake was proactive. The model
//! answers only by calling tools; text is kept on the conversation and is not
//! sent. The completer is the caller's tool-calling client (production: the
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
use crate::persona::RolePack;
use crate::pricing::{self, UsageBuckets};
use crate::qq_port::{BoxFuture, ImageBytes, QqPort};
use crate::social::default_wake_config;
use crate::store::memory::MemoryCardStore;
use crate::tools::{self, ToolOutcome};
use crate::turn_guard::{self, TurnGuard, TurnGuardConfig};

const PRESET: &str = include_str!("../assets/presets/qq-chat-v2/agent.cordis.yml");

/// Fixed system message: the bundled preset rendered for this role pack.
///
/// The asset is surfcore's verbatim template written for 小鲸鱼, and the
/// template's own persona words are not the live one. Rendering applies the
/// pack's `presetSubstitutions` first, so what the model reads matches the
/// wake prompt ("芸汐") instead of the baseline the asset was copied from.
pub fn reserved2_system_prompt(pack: &RolePack) -> String {
    match pack.render_preset(PRESET) {
        Ok(rendered) => fold_prefix(&rendered),
        Err(error) => {
            // A pack without a usable substitution table must not lose the
            // whole protocol; keep the template but say so loudly.
            tracing::warn!("[surf] 角色包无法渲染 preset，固定 system 使用原文: {error}");
            fold_prefix(PRESET)
        }
    }
}

fn fold_prefix(preset: &str) -> String {
    let mut lines = preset.lines();
    let start = lines.position(|line| line.trim() == "prefix: >-");
    if start.is_none() {
        return String::new();
    }
    let mut paragraphs: Vec<String> = vec![String::new()];
    for line in lines {
        if line.starts_with("- id:") || line.starts_with("# ──") {
            break;
        }
        if !line.starts_with(' ') && !line.trim().is_empty() {
            break;
        }
        if line.trim().is_empty() {
            paragraphs.push(String::new());
            continue;
        }
        let text = line.trim();
        let slot = paragraphs.last_mut().unwrap();
        if !slot.is_empty() {
            slot.push(' ');
        }
        slot.push_str(text);
    }
    paragraphs
        .into_iter()
        .filter(|p| !p.is_empty())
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
    /// 电话模式：只暴露挂断工具，避免聊天工具混进通话。
    pub call_mode: bool,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            max_steps: turn_guard::DEFAULT_MAX_STEPS,
            max_repeated_errors: turn_guard::DEFAULT_MAX_REPEATED_ERRORS,
            call_mode: false,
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
    parked_call: Option<ToolCall>,
    stopped: Option<String>,
    halt: bool,
    /// Whether anything was actually delivered to QQ in this turn. Drives the
    /// "text is the reply" contract: a text-only completion is sent unless the
    /// turn already spoke through a tool.
    sent: bool,
    /// Index of the wake's current user turn. Images fetched mid-turn belong
    /// on that message, not on a history turn or a reminder.
    wake_user: Option<usize>,
    call_mode: bool,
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
    drive(host, store, completer, qq, live.state, now).await
}

pub async fn resume<C: Completer, Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    parked: ParkedLoop,
    completer: &mut C,
    qq: &mut Q,
    now: f64,
) -> LoopOutcome {
    let mut prep = resume_prep(host, store, parked, qq, now).await;
    loop {
        match prep {
            TurnPrep::Done(report) => return LoopOutcome::Done(report),
            TurnPrep::Parked(park) => return LoopOutcome::Parked(park),
            TurnPrep::NeedCompletion { request, live } => {
                let completion = completer.complete(&request).await;
                prep = absorb_completion(host, store, qq, *live, completion, now).await;
            }
        }
    }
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
/// answers in text (which is never sent).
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
    let session_id = format!("surf:{key}");
    if let Some(st) = host.conversations.get_mut(key) {
        if st.get("agentSessionId").to_string_or_empty().is_empty() {
            st.set("agentSessionId", Val::str(session_id.as_str()));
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
    // Resolve quoted bodies into the stored messages first: the turns below
    // render them inline, so the model never has to read a JSON side channel.
    let _ = tokio::time::timeout(budget.quote, tools::enrich_quoted_summaries(host, qq, key)).await;
    let mut images_dropped = false;
    let wake_images = if host.cfg.attach_inbound_images {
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
    if started.elapsed() >= budget.stale_after {
        if let Some(st) = host.conversations.get_mut(key) {
            st.set("wakeAttachedImageMessageIds", Val::Arr(vec![]));
        }
        tracing::warn!(
            "[surf] {key} 唤醒准备耗时 {:?}，放弃本轮等新消息",
            started.elapsed()
        );
        return stale_loop(key, session_id, guard, options.call_mode);
    }
    let image_message_ids: HashSet<String> = wake_images
        .iter()
        .map(|wake_image| wake_image.message_id.clone())
        .filter(|message_id| !message_id.is_empty())
        .collect();
    let self_name = host.cfg.self_display_name.clone();
    // `build` records the shown unread as seen, which is the read watermark
    // `qq_mark_read` later submits.
    let chat = match host.conversations.get_mut(key) {
        Some(st) => {
            let reason = st.get("lastWakeReason").to_string_or_empty();
            chat_turns::build(st, now, &reason, &self_name, &image_message_ids)
        }
        None => chat_turns::WakeChat {
            tick: chat_turns::tick_notice(&Val::Undefined, now),
            ..chat_turns::WakeChat::default()
        },
    };
    let mut runtime = prompt.to_string();
    if !chat.notes.is_empty() {
        if !runtime.is_empty() {
            runtime.push_str("\n\n");
        }
        runtime.push_str(&chat.notes.join("\n\n"));
    }
    let system_prompt = reserved2_system_prompt(&host.pack);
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
    if chat.current.is_empty() {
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
            parked_call: None,
            stopped: None,
            halt: false,
            sent: false,
            wake_user,
            call_mode: options.call_mode,
            stale: false,
        },
    }
}

/// A wake that gave up during preparation. It still needs a `LiveLoop` so the
/// caller's `prep_turn` can run `finish_drive` (clear agentBusy, release the
/// guard) without asking the model anything.
fn stale_loop(key: &str, session_id: String, guard: TurnGuard, call_mode: bool) -> LiveLoop {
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
            parked_call: None,
            stopped: Some("wake-stale".into()),
            halt: true,
            sent: false,
            wake_user: None,
            call_mode,
            stale: true,
        },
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
    if let Some(until) = drain_pending(host, store, qq, &mut live.state, now).await {
        return TurnPrep::Parked(ParkedLoop {
            key: live.state.key.clone(),
            resume_at: until,
            state: Box::new(live.state),
        });
    }
    // `qq_close_conversation` / `qq_mark_read` 已经给这一轮收尾了：再要一次
    // completion 只会得到一句被 `closed` 丢掉的话（线上 22:25:49、19:23:39
    // 都是这样白花一次模型调用）。
    if live.state.halt || live.state.closed {
        return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
    }
    let request = CompletionRequest {
        messages: live.state.messages.clone(),
        tools: if live.state.call_mode {
            tools::call_tool_specs()
        } else {
            tools::tool_specs()
        },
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
    let completion = match completion {
        Ok(completion) => completion,
        Err(error) => {
            record_turn(host, &live.state.key, now, &error, &[], None);
            live.state.stopped = Some(error);
            return TurnPrep::Done(finish_drive(host, live.state, now).expect_done());
        }
    };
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
    let max_cost = host.cfg.token_guard.max_daily_cost_cny;
    if host.cfg.token_guard.enabled
        && max_cost > 0.0
        && host.cfg.daily_cost_cny >= max_cost
        && let Some(reason) = live
            .state
            .guard
            .note_budget_exhausted(&live.state.session_id.clone(), Val::obj())
    {
        live.state.stopped = Some(reason.reason);
        record_gate(host, &live.state.key, now, "TURN_BUDGET_EXHAUSTED");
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
        // 文本就是她说的话：本轮还没发过、文本非空，就按正常发送路径发出去。
        // 但模型有时会把“（这段已经收尾了，不硬续）”这种舞台说明写进正文；
        // 它不是台词，不能发给用户。
        let text = sanitize_reply_text(&completion.content);
        if !live.state.sent && !text.is_empty() {
            let sent = send_text_reply(host, store, qq, &live.state.key, &text, now).await;
            live.state.sent = live.state.sent || sent;
        }
        if live.state.sent {
            // 回了就等于看过：把本轮展示过的未读确认掉，下一轮不会重复回答。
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
    state: Drive,
    now: f64,
) -> LoopOutcome {
    let mut prep = prep_turn(host, store, qq, LiveLoop { state }, now).await;
    loop {
        match prep {
            TurnPrep::Done(report) => return LoopOutcome::Done(report),
            TurnPrep::Parked(park) => return LoopOutcome::Parked(park),
            TurnPrep::NeedCompletion { request, live } => {
                let completion = completer.complete(&request).await;
                prep = absorb_completion(host, store, qq, *live, completion, now).await;
            }
        }
    }
}

async fn drain_pending<Q: QqPort>(
    host: &mut Host,
    store: &mut dyn MemoryCardStore,
    qq: &mut Q,
    state: &mut Drive,
    now: f64,
) -> Option<f64> {
    while !state.pending_tools.is_empty() {
        let call = state.pending_tools.remove(0);
        log_call(host, &state.key, &state.session_id, &call, now);
        let outcome = tools::invoke_with_store(
            host,
            store,
            qq,
            &call.name,
            &call.arguments,
            now,
            state.call_mode,
        )
        .await;
        if let Some(until) = outcome.defer_until {
            state.parked_call = Some(call);
            return Some(until);
        }
        account_tool(host, state, &call, &outcome, now);
        if state.halt {
            return None;
        }
    }
    None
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

/// 去掉“晚安（这段已经收尾了，不硬续）”这类附加在正文末尾的舞台说明；
/// 纯括号说明返回空串。普通的“晚安（笑）”保持不动。
fn sanitize_reply_text(text: &str) -> String {
    let trimmed = text.trim();
    if is_pure_parenthetical(trimmed) {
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
) -> bool {
    let text = sanitize_reply_text(text);
    if text.is_empty() {
        return false;
    }
    let token = host
        .conversations
        .get(key)
        .map(|st| st.get("agentToken").to_string_or_empty())
        .unwrap_or_default();
    if token.is_empty() {
        return false;
    }
    let args = serde_json::json!({"key": key, "token": token, "messages": text});
    let outcome =
        tools::invoke_with_store(host, store, qq, "qq_send_message", &args, now, false).await;
    !outcome.is_error && outcome.value.get("sent").to_number() > 0.0
}

fn account_tool(
    host: &mut Host,
    state: &mut Drive,
    call: &ToolCall,
    outcome: &ToolOutcome,
    now: f64,
) {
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
    if !state.stale {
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
    host.cfg.daily_cost_cny += cny;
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
mod tests {
    use super::*;
    use crate::inbound::{Host, HostCfg};
    use crate::persona::RolePack;
    use crate::qq_port::NoQq;
    use crate::rng::SeqRng;
    use crate::rollout::RolloutStage;
    use crate::runtime::{Decision, InboundMessage, Kind};
    use crate::store::memory::InMemoryMemoryCardStore;

    fn host() -> Host {
        let pack = RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.allow_groups = vec!["20002".into()];
        cfg.allow_private = vec!["10001".into()];
        cfg.owner_qq = "10001".into();
        cfg.rollout = RolloutStage::Full;
        cfg.self_user_id = "1".into();
        cfg.admin = Val::obj()
            .with("qq", "10001")
            .with("displayName", "甲")
            .with("gentle", true);
        Host::new(pack, cfg, Box::new(SeqRng::new(vec![0.9, 0.9, 0.9])))
    }

    fn private_msg(text: &str) -> InboundMessage {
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

    /// The fixed system must speak as the live persona. The asset is
    /// surfcore's verbatim 小鲸鱼 template, so rendering (not the raw asset) is
    /// what keeps the identity consistent with the wake prompt.
    ///
    /// Mutation: return `fold_prefix(PRESET)` (skip `render_preset`) → red.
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
        // 契约变了：文本就是她说的话，不再要求全部走工具。
        assert!(prompt.contains("你说的就是你的文本"), "{prompt}");
        assert!(prompt.contains("qq_send_message"));
        assert!(prompt.contains("workshop_open"));
        assert!(!prompt.contains("prefix:"));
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

    fn line(sender: &str, text: &str, is_self: bool, origin: &str, at: f64) -> Val {
        Val::obj()
            .with("sender", sender)
            .with("plain", text)
            .with("text", text)
            .with("tail", text)
            .with("isSelf", is_self)
            .with("origin", origin)
            .with("time", at)
    }

    fn conversation(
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
        assert!(roles[0].1.contains("你说的就是你的文本"), "{}", roles[0].1);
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
}
