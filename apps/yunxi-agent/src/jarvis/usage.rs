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
struct Counters {
    attempts: u64,
    completed: u64,
    failed: u64,
    abandoned: u64,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    missing_input: u64,
    missing_output: u64,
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
    }
    fn merge(&mut self, other: &Self) {
        self.attempts += other.attempts;
        self.completed += other.completed;
        self.failed += other.failed;
        self.abandoned += other.abandoned;
        self.missing_input += other.missing_input;
        self.missing_output += other.missing_output;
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
    duration_ms: i64,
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
            event: Some(Event {
                turn: self.turn,
                call: self.meter.sequence.fetch_add(1, Ordering::Relaxed) + 1,
                attempt: self.count.fetch_add(1, Ordering::Relaxed) + 1,
                at_ms: now_epoch_ms(),
                duration_ms: 0,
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
    meter: Meter,
    responses: Arc<AtomicU64>,
    event: Option<Event>,
}

impl Attempt {
    pub fn finish(&mut self, kind: &'static str) {
        let Some(mut record) = self.event.take() else {
            return;
        };
        let now = now_epoch_ms();
        record.outcome = kind;
        if kind == "ok" {
            self.responses.fetch_add(1, Ordering::Relaxed);
        }
        record.duration_ms = (now - record.at_ms).max(0);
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
