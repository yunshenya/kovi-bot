// SPDX-License-Identifier: GPL-3.0-only
//! 只记录实际发出的模型 HTTP 尝试。按用途聚合，不保存正文、地址、令牌或请求体。
use super::server::now_epoch_ms;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

const HOUR: i64 = 3_600_000;

#[derive(Default, Serialize)]
struct ChatAttempt {
    max_tokens: u32,
    thinking: Option<bool>,
    retry: bool,
    truncated: bool,
    // 正常工具调用可以没有正文，非聊天请求和无有效响应的失败也不参与空正文率。
    empty_content: Option<bool>,
    reasoning_tokens: Option<u64>,
    reasoning_exhausted: Option<bool>,
}

impl ChatAttempt {
    fn observe(&mut self, value: &Value, output_tokens: Option<u64>) {
        self.truncated = value
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            == Some("length");
        self.reasoning_tokens = [
            "/usage/completion_tokens_details/reasoning_tokens",
            "/usage/output_tokens_details/reasoning_tokens",
        ]
        .iter()
        .find_map(|path| value.pointer(path).and_then(Value::as_u64));
        let Some(message) = value
            .pointer("/choices/0/message")
            .and_then(Value::as_object)
        else {
            return;
        };
        if message
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
        {
            return;
        }
        let empty = message
            .get("content")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty());
        self.empty_content = Some(empty);
        // 只凭 length 不能断定推理耗光了额度。缺失或互相矛盾的用量不进入分母。
        if let (Some(reasoning), Some(output)) = (self.reasoning_tokens, output_tokens)
            && reasoning <= output
        {
            self.reasoning_exhausted = Some(
                empty
                    && self.truncated
                    && output >= u64::from(self.max_tokens)
                    && reasoning == output,
            );
        }
    }
}

#[derive(Default, Serialize)]
struct Counters {
    attempts: u64,
    completed: u64,
    failed: u64,
    abandoned: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    missing_input: u64,
    missing_output: u64,
    reply_attempts: u64,
    empty_content: u64,
    truncated: u64,
    reasoning_tokens: Option<u64>,
    reasoning_checked: u64,
    reasoning_exhausted: u64,
    retries: u64,
    retry_succeeded: u64,
    retry_duration_ms: u64,
}

impl Counters {
    fn add(&mut self, event: &Event) {
        self.attempts += 1;
        match event.outcome {
            "ok" => self.completed += 1,
            "cancelled" => self.abandoned += 1,
            _ => self.failed += 1,
        }
        fn add_tokens(total: &mut Option<u64>, miss: &mut u64, v: Option<u64>) {
            if let Some(v) = v {
                *total = Some(total.unwrap_or_default().saturating_add(v));
            } else {
                *miss += 1
            }
        }
        add_tokens(
            &mut self.input_tokens,
            &mut self.missing_input,
            event.input_tokens,
        );
        add_tokens(
            &mut self.output_tokens,
            &mut self.missing_output,
            event.output_tokens,
        );
        if let Some(chat) = &event.chat {
            if let Some(empty) = chat.empty_content {
                self.reply_attempts += 1;
                self.empty_content += u64::from(empty);
            }
            self.truncated += u64::from(chat.truncated);
            if let Some(tokens) = chat.reasoning_tokens {
                self.reasoning_tokens = Some(
                    self.reasoning_tokens
                        .unwrap_or_default()
                        .saturating_add(tokens),
                );
            }
            if let Some(exhausted) = chat.reasoning_exhausted {
                self.reasoning_checked += 1;
                self.reasoning_exhausted += u64::from(exhausted);
            }
            if chat.retry {
                self.retries += 1;
                self.retry_succeeded += u64::from(event.outcome == "ok");
                self.retry_duration_ms = self.retry_duration_ms.saturating_add(event.duration_ms);
            }
        }
    }
    fn merge(&mut self, other: &Self) {
        self.attempts += other.attempts;
        self.completed += other.completed;
        self.failed += other.failed;
        self.abandoned += other.abandoned;
        self.missing_input += other.missing_input;
        self.missing_output += other.missing_output;
        self.reply_attempts += other.reply_attempts;
        self.empty_content += other.empty_content;
        self.truncated += other.truncated;
        self.reasoning_checked += other.reasoning_checked;
        self.reasoning_exhausted += other.reasoning_exhausted;
        self.retries += other.retries;
        self.retry_succeeded += other.retry_succeeded;
        self.retry_duration_ms = self
            .retry_duration_ms
            .saturating_add(other.retry_duration_ms);
        if let Some(n) = other.reasoning_tokens {
            self.reasoning_tokens =
                Some(self.reasoning_tokens.unwrap_or_default().saturating_add(n));
        }
        if let Some(n) = other.input_tokens {
            self.input_tokens = Some(self.input_tokens.unwrap_or_default().saturating_add(n));
        }
        if let Some(n) = other.output_tokens {
            self.output_tokens = Some(self.output_tokens.unwrap_or_default().saturating_add(n));
        }
    }
}

#[derive(Serialize)]
struct Event {
    turn: u64,
    call: u64,
    attempt: u64,
    at_ms: i64,
    duration_ms: u64,
    #[serde(flatten)]
    chat: Option<ChatAttempt>,
    purpose: &'static str,
    outcome: &'static str,
    http_status: Option<u16>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Default)]
struct Ledger {
    journal: VecDeque<Event>,
    minutes: BTreeMap<(i64, &'static str), Counters>,
}

impl Ledger {
    fn prune(&mut self, now: i64) {
        let oldest = (now - 24 * HOUR).div_euclid(60_000);
        self.minutes.retain(|(minute, _), _| *minute > oldest);
        self.journal.retain(|e| e.at_ms.div_euclid(60_000) > oldest);
    }
}

#[derive(Clone)]
pub struct Meter {
    first_ms: i64,
    sequence: Arc<AtomicU64>,
    ledger: Arc<Mutex<Ledger>>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            first_ms: now_epoch_ms(),
            sequence: Default::default(),
            ledger: Default::default(),
        }
    }
}

impl Meter {
    pub fn turn(&self) -> TurnUsage {
        TurnUsage {
            meter: self.clone(),
            turn: self.sequence.fetch_add(1, Ordering::Relaxed) + 1,
            count: AtomicU64::new(0),
            responses: Arc::default(),
        }
    }
    pub fn summary(&self) -> Value {
        let now = now_epoch_ms();
        let mut ledger = self.ledger.lock().unwrap_or_else(|p| p.into_inner());
        ledger.prune(now);
        let mut totals = Counters::default();
        let mut by_purpose = BTreeMap::new();
        for ((_, purpose), counts) in &ledger.minutes {
            totals.merge(counts);
            by_purpose
                .entry(*purpose)
                .or_insert_with(Counters::default)
                .merge(counts);
        }
        json!({"window_start_ms":self.first_ms.max((now-24*HOUR).div_euclid(60_000)*60_000+60_000),
            "scope":"process_since_start_max_24h","token_totals":"reported_only",
            "totals":totals,"by_purpose":by_purpose,"recent":ledger.journal})
    }
}

pub struct TurnUsage {
    meter: Meter,
    pub turn: u64,
    count: AtomicU64,
    responses: Arc<AtomicU64>,
}

impl TurnUsage {
    pub fn has_response(&self) -> bool {
        self.responses.load(Ordering::Relaxed) > 0
    }
    pub fn requests(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
    pub fn attempt(&self, purpose: &'static str) -> Attempt {
        Attempt {
            meter: self.meter.clone(),
            responses: self.responses.clone(),
            started: std::time::Instant::now(),
            event: Some(Event {
                turn: self.turn,
                call: self.meter.sequence.fetch_add(1, Ordering::Relaxed) + 1,
                attempt: self.count.fetch_add(1, Ordering::Relaxed) + 1,
                at_ms: now_epoch_ms(),
                duration_ms: 0,
                chat: None,
                purpose,
                outcome: "cancelled",
                http_status: None,
                input_tokens: None,
                output_tokens: None,
            }),
        }
    }
}

pub struct Attempt {
    started: std::time::Instant,
    meter: Meter,
    responses: Arc<AtomicU64>,
    event: Option<Event>,
}

impl Attempt {
    /// 仅标注本次 HTTP 是否为重试。同一工单的新工具续轮、整批重采样都不算网络重试。
    pub(super) fn chat_request(&mut self, max_tokens: u32, thinking: Option<bool>, retry: bool) {
        self.event.as_mut().expect("attempt not sent").chat = Some(ChatAttempt {
            max_tokens,
            thinking,
            retry,
            ..Default::default()
        });
    }

    pub fn finish(&mut self, kind: &'static str) {
        let Some(mut record) = self.event.take() else {
            return;
        };
        let now = now_epoch_ms();
        record.outcome = kind;
        if kind == "ok" {
            self.responses.fetch_add(1, Ordering::Relaxed);
        }
        record.duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut ledger = self.meter.ledger.lock().unwrap_or_else(|p| p.into_inner());
        ledger.prune(now);
        ledger
            .minutes
            .entry((record.at_ms.div_euclid(60_000), record.purpose))
            .or_default()
            .add(&record);
        if ledger.journal.len() >= 128 {
            ledger.journal.pop_front();
        }
        ledger.journal.push_back(record);
    }

    /// 统一在 send 边界登记一次，解析完成由调用者确认结果。取消 future 时 Drop 仍结算。
    pub async fn send(&mut self, request: reqwest::RequestBuilder) -> Result<Value, &'static str> {
        let Ok(response) = request.send().await else {
            self.finish("transport");
            return Err("transport");
        };
        let status = response.status();
        let event = self.event.as_mut().expect("one request per attempt");
        event.http_status = Some(status.as_u16());
        let decoded = response.json::<Value>().await;
        if let Ok(value) = &decoded
            && let Some(usage) = value.get("usage")
        {
            event.input_tokens = usage["prompt_tokens"]
                .as_u64()
                .or_else(|| usage["input_tokens"].as_u64());
            event.output_tokens = usage["completion_tokens"]
                .as_u64()
                .or_else(|| usage["output_tokens"].as_u64());
        }
        if !status.is_success() {
            self.finish("http_error");
            return Err(if status.as_u16() == 400 {
                "http_400"
            } else {
                "http_error"
            });
        }
        if let (Ok(value), Some(chat)) = (&decoded, &mut event.chat) {
            chat.observe(value, event.output_tokens);
        }
        decoded.map_err(|_| {
            self.finish("decode");
            "decode"
        })
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.finish("cancelled");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_is_not_proof_that_reasoning_used_the_entire_budget() {
        for (text, finish, reasoning, output, expected) in [
            ("", "length", Some(768), Some(768), Some(true)),
            ("一半", "length", Some(768), Some(768), Some(false)),
            ("", "stop", Some(768), Some(768), Some(false)),
            ("", "length", Some(740), Some(768), Some(false)),
            ("", "length", Some(15), Some(15), Some(false)),
            ("", "length", Some(768), Some(760), None),
            ("", "length", None, Some(768), None),
            ("", "length", Some(768), None, None),
        ] {
            let mut chat = ChatAttempt {
                max_tokens: 768,
                ..Default::default()
            };
            chat.observe(
                &json!({"choices":[{"message":{"content":text},"finish_reason":finish}],
                "usage":{"completion_tokens_details":{"reasoning_tokens":reasoning}}}),
                output,
            );
            assert_eq!(chat.reasoning_exhausted, expected);
        }
    }
}
