// SPDX-License-Identifier: GPL-3.0-only
//! Append-only audit and ledger rows the inbound path can write.
//! Shapes match surfcore's jsonl records:
//! `owner-audit.jsonl` (`src/owner-audit.js:72`), `gate-events.jsonl`
//! (`src/gate-events.js:113` + `classifyGateEvent`), `qq-public-feed.jsonl`
//! (`src/bridge.js:720`), `tool-calls.jsonl` (the entry object the bridge
//! appends), and `token-usage.jsonl` (`src/token-ledger.js` line kinds
//! `base` / `turn`).

use crate::js::{self, Val};
use crate::memory_card::iso;

pub const STREAMS: [&str; 4] = ["tool-calls", "owner-audit", "gate-events", "qq-public-feed"];

/// `auditOwner` entry — surfcore `src/bridge.js:1503` + `owner-audit.js:72`.
#[allow(clippy::too_many_arguments)]
pub fn owner_audit(
    event: &str,
    actor_id: &str,
    is_owner: bool,
    rule: &str,
    decision: &str,
    ok: bool,
    error_code: &str,
    session: &str,
    now: f64,
) -> Val {
    let mut result = Val::obj().with("ok", ok);
    if !error_code.is_empty() {
        result.set("errorCode", Val::str(error_code));
    }
    Val::obj()
        .with("at", iso(now))
        .with("event", js::slice16(event, 0, 60))
        .with(
            "actor",
            Val::obj()
                .with("platform", "qq")
                .with("id", actor_id)
                .with("isOwner", is_owner),
        )
        .with(
            "auth",
            Val::obj().with("rule", rule).with("decision", decision),
        )
        .with("result", result)
        .with("ref", Val::obj().with("session", session))
}

fn safe_evidence(value: &Val, depth: usize) -> Val {
    if depth > 4 {
        return Val::str("[deep]");
    }
    match value {
        Val::Undefined => Val::Undefined,
        Val::Null => Val::Null,
        Val::Bool(b) => Val::Bool(*b),
        Val::Num(n) => Val::Num(*n),
        Val::Str(s) => Val::str(s.chars().take(500).collect::<String>()),
        Val::Arr(a) => Val::Arr(
            a.iter()
                .take(30)
                .map(|v| safe_evidence(v, depth + 1))
                .collect(),
        ),
        Val::Obj(entries) => {
            let mut out = Val::obj();
            for (k, v) in entries {
                if js::test(
                    &js::regex(
                        "token|secret|password|authorization|cookie|api[-_]?key",
                        "i",
                    ),
                    k,
                ) {
                    out.set(k, Val::str("********"));
                } else {
                    out.set(k, safe_evidence(v, depth + 1));
                }
            }
            out
        }
    }
}

/// `classifyGateEvent` — surfcore `src/gate-events.js:40`.
pub fn classify_gate_event(event: &Val) -> &'static str {
    let kind = {
        let k = event.get("kind").to_string_or_empty();
        if k.is_empty() { "security".into() } else { k }
    };
    let name = event.get("event").to_string_or_empty();
    let confidence = {
        let c = event.get("confidence").to_string_or_empty();
        if c.is_empty() { "confirmed".into() } else { c }
    };
    let repeat = event.get("repeatCount").to_number();
    let active = event.get("activeTurn").is_true();
    let impact = {
        let i = event.get("impactLevel").to_string_or_empty();
        if i.is_empty() {
            event.get("severityHint").to_string_or_empty()
        } else {
            i
        }
    };
    let action = event.get("action").to_string_or_empty();
    if action == "stopped"
        && (kind == "cost" || js::test(&js::regex("turn|loop|budget|step|repeat", "i"), &name))
    {
        return "L3";
    }
    if kind == "fault"
        && js::test(
            &js::regex("security-unverified|guard-missing|duplicate-send", "i"),
            &name,
        )
    {
        return "L3";
    }
    if kind == "cost" {
        if js::test(
            &js::regex("budget-failure|still-spending|runaway", "i"),
            &name,
        ) {
            return "L3";
        }
        if js::test(&js::regex("budget-exhausted", "i"), &name) {
            return if active { "L3" } else { "L2" };
        }
        if js::test(&js::regex("cost-anomaly|spike", "i"), &name) {
            return "L2";
        }
        return "L1";
    }
    if kind == "security" {
        if js::test(
            &js::regex("sensitive-outbound|credential-outbound|exfil", "i"),
            &name,
        ) {
            return if confidence == "confirmed" {
                "L3"
            } else {
                "L2"
            };
        }
        if js::test(&js::regex("auth-repeat|bruteforce|attack", "i"), &name) {
            return "L2";
        }
        return "L0";
    }
    if kind == "compat" {
        if impact == "core" || js::test(&js::regex("context|compression|core", "i"), &name) {
            return "L2";
        }
        if repeat >= 3.0 && active {
            return "L3";
        }
        return "L1";
    }
    if kind == "fault" {
        if js::test(&js::regex("restored|recovered", "i"), &name) {
            return "L1";
        }
        if js::test(&js::regex("send-failed", "i"), &name) {
            return "L1";
        }
        if js::test(
            &js::regex("security-unverified|guard-missing|config-corrupt", "i"),
            &name,
        ) {
            return "L3";
        }
        if js::test(
            &js::regex(
                "service-down|bridge-exit|port-conflict|duplicate-process",
                "i",
            ),
            &name,
        ) {
            return "L2";
        }
        return "L2";
    }
    if repeat >= 3.0 && active {
        return "L3";
    }
    "L1"
}

/// `gateEvents.record` stored object, id supplied by the caller (surfcore uses
/// `randomUUID()`; tests pass a fixed id).
pub fn gate_event(event: &Val, now: f64, id: &str) -> Val {
    let given = event.get("level").to_string_or_empty();
    let level = if matches!(given.as_str(), "L0" | "L1" | "L2" | "L3") {
        given
    } else {
        classify_gate_event(event).to_string()
    };
    let slice = |key: &str, n: usize, fallback: &str| {
        let s = event.get(key).to_string_or_empty();
        let s = if s.is_empty() {
            fallback.to_string()
        } else {
            s
        };
        s.chars().take(n).collect::<String>()
    };
    Val::obj()
        .with("schemaVersion", 1.0)
        .with("id", id)
        .with("at", iso(now))
        .with("level", level)
        .with("gate", slice("gate", 80, "unknown"))
        .with("kind", slice("kind", 40, "security"))
        .with("event", slice("event", 80, "unknown"))
        .with("action", slice("action", 30, "blocked"))
        .with("subject", safe_evidence(event.get("subject"), 0))
        .with("reason", safe_evidence(event.get("reason"), 0))
        .with(
            "impact",
            event
                .get("impact")
                .to_string_or_empty()
                .chars()
                .take(500)
                .collect::<String>(),
        )
        .with(
            "recommendation",
            event
                .get("recommendation")
                .to_string_or_empty()
                .chars()
                .take(500)
                .collect::<String>(),
        )
        .with("confidence", slice("confidence", 20, "confirmed"))
        .with(
            "dedupeKey",
            event
                .get("dedupeKey")
                .to_string_or_empty()
                .chars()
                .take(200)
                .collect::<String>(),
        )
        .with("evidence", safe_evidence(event.get("evidence"), 0))
        .with("ack", false)
}

/// `appendPublicFeed` body — surfcore `src/bridge.js:720`. `None` when the
/// text is empty. reserved2 returns before this runs; chat mode would call it.
pub fn public_feed(
    group_id: &str,
    sender_id: &str,
    sender_name: &str,
    is_owner: bool,
    text: &str,
    now: f64,
) -> Option<Val> {
    let text = text.replace(['\r', '\n'], " ");
    let text = text.trim();
    let text: String = text.chars().take(1200).collect();
    if text.is_empty() {
        return None;
    }
    let name: String = sender_name.chars().take(60).collect();
    Some(
        Val::obj()
            .with("at", iso(now))
            .with("groupId", group_id)
            .with("senderId", sender_id)
            .with("senderName", name)
            .with("isOwner", is_owner)
            .with("text", text),
    )
}

/// One `tool-calls.jsonl` object. The inbound path does not invoke tools
/// (P5); the writer still accepts the row the send/tool path will append.
pub fn tool_call(entry: &Val, now: f64) -> Val {
    let mut out = if entry.is_object() {
        entry.clone()
    } else {
        Val::obj()
    };
    if out.get("at").is_nullish() {
        out.set("at", Val::str(iso(now)));
    }
    out
}

/// One `token-usage.jsonl` line (`k` = `base` | `turn`). Buckets are copied
/// as given; pricing stays in the agent loop that actually sees provider
/// usage (P5). The inbound path calls this only when a sample is supplied.
#[allow(clippy::too_many_arguments)]
pub fn ledger_line(
    kind: &str,
    at_ms: f64,
    session_id: &str,
    key: &str,
    seq: f64,
    model: &str,
    provider: &str,
    buckets: &Val,
    turn: Option<(f64, f64, f64)>,
) -> Val {
    let mut line = Val::obj()
        .with("k", if kind == "base" { "base" } else { "turn" })
        .with("t", at_ms)
        .with("sid", session_id)
        .with("key", key)
        .with("seq", seq)
        .with("model", model)
        .with("provider", provider)
        .with(
            "b",
            if buckets.is_object() {
                buckets.clone()
            } else {
                Val::obj()
            },
        );
    if let Some((turn, step, retry)) = turn {
        line.set("turn", Val::Num(turn));
        line.set("step", Val::Num(step));
        line.set("retry", Val::Num(retry));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_denies_are_silent_and_budget_stops_are_l3() {
        let allow = Val::obj()
            .with("kind", "security")
            .with("event", "not-owner");
        assert_eq!(classify_gate_event(&allow), "L0");
        let stop = Val::obj()
            .with("kind", "cost")
            .with("event", "TURN_BUDGET_EXHAUSTED")
            .with("action", "stopped");
        assert_eq!(classify_gate_event(&stop), "L3");
        let row = owner_audit(
            "fish.bypass",
            "10001",
            true,
            "ownerQQ",
            "allow",
            true,
            "",
            "group:42",
            1_793_000_000_000.0,
        );
        assert_eq!(row.get("event").as_str(), Some("fish.bypass"));
        assert!(row.get("actor").get("isOwner").is_true());
        let feed =
            public_feed("42", "10001", "甲", false, "你好\n呀", 1_793_000_000_000.0).unwrap();
        assert_eq!(feed.get("text").as_str(), Some("你好 呀"));
        assert!(public_feed("42", "1", "甲", false, "  ", 0.0).is_none());
    }
}
