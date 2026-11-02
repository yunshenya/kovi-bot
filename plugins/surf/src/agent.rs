// SPDX-License-Identifier: GPL-3.0-only
//! reserved2 agent loop. One wake prompt is the user message; the model answers
//! only by calling tools. Text is kept on the conversation and is not sent.
//! The completer is the caller's tool-calling client (production: the same
//! gateway the legacy path uses). Tests pass a scripted completer.

use std::sync::OnceLock;

use serde_json::Value;

use crate::constants::{MAX_WAKE_CONFIG_REMINDERS, NO_ACTION_LIMIT, PRE_SLEEP_WAIT_MS};
use crate::inbound::Host;
use crate::journal::{self, ledger_line};
use crate::js::Val;
use crate::memory_card::iso;
use crate::pricing::{self, UsageBuckets};
use crate::qq_port::{BoxFuture, QqPort};
use crate::social::default_wake_config;
use crate::tools::{self, ToolOutcome};
use crate::turn_guard::{self, TurnGuard, TurnGuardConfig};

const PRESET: &str = include_str!("../assets/presets/qq-chat-v2/agent.cordis.yml");

pub fn reserved2_system_prompt() -> &'static str {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED.get_or_init(fold_prefix).as_str()
}

fn fold_prefix() -> String {
    let mut lines = PRESET.lines();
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
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            max_steps: turn_guard::DEFAULT_MAX_STEPS,
            max_repeated_errors: turn_guard::DEFAULT_MAX_REPEATED_ERRORS,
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

pub async fn run<C: Completer, Q: QqPort>(
    host: &mut Host,
    key: &str,
    prompt: &str,
    completer: &mut C,
    qq: &mut Q,
    now: f64,
    options: AgentOptions,
) -> AgentReport {
    let session_id = format!("surf:{key}");
    if let Some(st) = host.conversations.get_mut(key) {
        if st.get("agentSessionId").to_string_or_empty().is_empty() {
            st.set("agentSessionId", Val::str(session_id.as_str()));
        }
        st.set("agentBusy", Val::Bool(true));
    }
    let mut guard = TurnGuard::new(TurnGuardConfig::from_val(
        &Val::obj()
            .with("maxSteps", options.max_steps)
            .with("maxRepeatedErrors", options.max_repeated_errors),
    ));
    guard.begin(&session_id, key, now);
    let tools = tools::tool_specs();
    let mut messages = vec![
        ChatMessage {
            role: "system".into(),
            content: reserved2_system_prompt().to_string(),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
        },
        ChatMessage {
            role: "user".into(),
            content: prompt.to_string(),
            tool_calls: Vec::new(),
            tool_call_id: String::new(),
        },
    ];
    let mut steps = 0u32;
    let mut held = 0usize;
    let mut stopped: Option<String> = None;
    let mut text = String::new();
    let mut closed = false;
    let mut step_no = 0.0;
    loop {
        let request = CompletionRequest {
            messages: messages.clone(),
            tools: tools.clone(),
        };
        let completion = match completer.complete(&request).await {
            Ok(completion) => completion,
            Err(error) => {
                record_turn(host, key, now, &error, &[], None);
                stopped = Some(error);
                break;
            }
        };
        steps += 1;
        step_no += 1.0;
        text = completion.content.clone();
        record_usage(host, key, &session_id, &completion, now, step_no);
        let max_cost = host.cfg.token_guard.max_daily_cost_cny;
        if host.cfg.token_guard.enabled
            && max_cost > 0.0
            && host.cfg.daily_cost_cny >= max_cost
            && let Some(reason) = guard.note_budget_exhausted(&session_id, Val::obj())
        {
            stopped = Some(reason.reason);
            record_gate(host, key, now, "TURN_BUDGET_EXHAUSTED");
            break;
        }
        record_turn(
            host,
            key,
            now,
            &completion.content,
            &completion.tool_calls,
            completion.finish_reason.as_deref(),
        );
        if let Some(reason) = guard.note_step(&session_id) {
            stopped = Some(reason.reason);
            record_gate(host, key, now, reason.code);
            break;
        }
        if completion.tool_calls.is_empty() {
            if closed {
                break;
            }
            let miss = host
                .conversations
                .get(key)
                .map(|st| st.get("wakeConfigMissCount").to_number())
                .unwrap_or(0.0)
                + 1.0;
            if miss < MAX_WAKE_CONFIG_REMINDERS {
                if let Some(st) = host.conversations.get_mut(key) {
                    st.set("wakeConfigMissCount", Val::Num(miss));
                }
                messages.push(ChatMessage {
                    role: "assistant".into(),
                    content: completion.content,
                    tool_calls: Vec::new(),
                    tool_call_id: String::new(),
                });
                messages.push(ChatMessage {
                    role: "user".into(),
                    content: reminder_prompt(host, key),
                    tool_calls: Vec::new(),
                    tool_call_id: String::new(),
                });
                continue;
            }
            if let Some(st) = host.conversations.get_mut(key) {
                st.set("wakeConfig", default_wake_config(&host.pack));
                st.set("wakeConfigMissCount", Val::Num(0.0));
            }
            break;
        }
        messages.push(ChatMessage {
            role: "assistant".into(),
            content: completion.content.clone(),
            tool_calls: completion.tool_calls.clone(),
            tool_call_id: String::new(),
        });
        let mut halt = false;
        for call in &completion.tool_calls {
            log_call(host, key, &session_id, call, now);
            let outcome = tools::invoke(host, qq, &call.name, &call.arguments, now).await;
            if outcome.sent_held {
                held += 1;
            }
            if outcome.closed_turn {
                closed = true;
            }
            log_result(host, key, &session_id, &call.name, &outcome, now);
            if outcome.is_error {
                let error = outcome.value.get("error").to_string_or_empty();
                if let Some(reason) = guard.note_tool_error(&session_id, &call.name, &error) {
                    stopped = Some(reason.reason);
                    record_gate(host, key, now, reason.code);
                    halt = true;
                }
            }
            messages.push(ChatMessage {
                role: "tool".into(),
                content: outcome.value.to_json_string(),
                tool_calls: Vec::new(),
                tool_call_id: call.id.clone(),
            });
            if halt {
                break;
            }
        }
        if halt {
            break;
        }
    }
    finish_no_action(host, key, now, closed);
    if let Some(st) = host.conversations.get_mut(key) {
        st.set("agentBusy", Val::Bool(false));
    }
    guard.end(&session_id);
    AgentReport {
        key: key.to_string(),
        steps,
        held,
        stopped,
        text,
    }
}

fn reminder_prompt(host: &Host, key: &str) -> String {
    let token = host
        .conversations
        .get(key)
        .map(|st| st.get("agentToken").to_string_or_empty())
        .unwrap_or_default();
    format!(
        "【会话令牌】{token}（调用二代状态工具时请在参数中带上此令牌）\n\n【提醒】你还没有完成回合收尾。请调用 qq_set_wake_config 设置下一次唤醒条件（例如继续潜水多久、@/名字/关键词/提问/概率/指定成员等），或者调用 qq_mark_read 表示你看过且决定不接。这是为了防止你忘记收尾后进入“永眠”。注意：设置潜水前先用 qq_wait_for_messages(timeoutMs={}) 完成沉睡前观察；等待期间有人说话时查看 newMessages，判断不需要你参与即可收尾。",
        PRE_SLEEP_WAIT_MS as u64
    )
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
    now: f64,
    step: f64,
) {
    let Some(usage) = &completion.usage else {
        return;
    };
    let buckets = UsageBuckets::from_provider(
        usage.prompt_tokens,
        usage.completion_tokens,
        usage.cached_tokens,
    );
    let model = if completion.model.is_empty() {
        "deepseek-flash"
    } else {
        completion.model.as_str()
    };
    let (cny, _estimated) = pricing::price_usage(buckets, model, now);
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

    #[test]
    fn system_prompt_carries_the_tool_protocol() {
        let prompt = reserved2_system_prompt();
        assert!(prompt.contains("不会自动发送到 QQ"));
        assert!(prompt.contains("qq_send_message"));
        assert!(!prompt.contains("prefix:"));
    }
}
