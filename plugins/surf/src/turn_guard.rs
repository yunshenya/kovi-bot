// SPDX-License-Identifier: GPL-3.0-only
//! M34 single-turn circuit breaker. Port of surfcore `src/turn-guard.js` (59ec306).
//!
//! Pure policy: stop a turn when tool steps exceed the cap, when the same tool
//! fails with the same (normalised) error repeatedly, or when the daily budget
//! runs out mid-turn. Cancelling / notifying is the caller's job.

use std::collections::HashMap;
use std::sync::LazyLock;

use fancy_regex::Regex;
use serde::Serialize;

use crate::js::{self, Val};

/// `DEFAULT_TURN_GUARD.maxSteps` — surfcore `src/turn-guard.js:12`.
pub const DEFAULT_MAX_STEPS: f64 = 40.0;
/// `DEFAULT_TURN_GUARD.maxRepeatedErrors` — surfcore `src/turn-guard.js:13`.
pub const DEFAULT_MAX_REPEATED_ERRORS: f64 = 3.0;
/// Fingerprint length cap. surfcore `src/turn-guard.js:32`.
pub const ERROR_FINGERPRINT_MAX: usize = 240;

/// 游戏内自主决策回合（tick）的输出上限。
///
/// 这一轮只够「一个工具调用 + 一句台词」：让她做决定，不是写独白。
/// 200 是需求给定的硬上限（`docs/mc-brain.md` §四）。
pub const TICK_MAX_OUTPUT_TOKENS: u32 = 200;

/// Expected business rejections (do not count as repeated errors).
/// surfcore `src/turn-guard.js:20`.
static EXPECTED_REJECTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    js::regex(
        "(收尾失败|不能收尾|还没到收尾|请先|不在允许|未授权|白名单|黑名单|审计|令牌|参数|不能为空|格式|频率|限流|已禁用|未开启|没有配|not allowed|permission|invalid)",
        "i",
    )
});
static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\b\d+(?:\.\d+)?\b", "g"));
static WS_RE: LazyLock<Regex> = LazyLock::new(|| js::regex(r"\s+", "g"));

/// `isExpectedToolError` — surfcore `src/turn-guard.js:23`.
pub fn is_expected_tool_error(text: &str) -> bool {
    js::test(&EXPECTED_REJECTION_RE, text)
}

/// `normalizeError` — surfcore `src/turn-guard.js:27`.
pub fn normalize_error(text: &str) -> String {
    let s = js::replace_all(&NUMBER_RE, text, "#");
    let s = js::replace_all(&WS_RE, &s, " ");
    js::slice16(js::trim(&s), 0, ERROR_FINGERPRINT_MAX)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StopReason {
    pub code: &'static str,
    pub reason: String,
    pub evidence: Val,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TurnState {
    pub session_id: String,
    pub key: String,
    pub started_at: f64,
    pub steps: u32,
    pub errors: HashMap<String, u32>,
    pub stopped: bool,
    pub stop_reason: Option<StopReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnGuardConfig {
    pub max_steps: f64,
    pub max_repeated_errors: f64,
}

/// `createTurnGuard` — surfcore `src/turn-guard.js:35`.
#[derive(Debug, Default)]
pub struct TurnGuard {
    pub config: TurnGuardConfig,
    turns: HashMap<String, TurnState>,
}

impl Default for TurnGuardConfig {
    fn default() -> Self {
        TurnGuardConfig::from_val(&Val::Undefined)
    }
}

impl TurnGuardConfig {
    /// surfcore `src/turn-guard.js:36-38`.
    pub fn from_val(options: &Val) -> TurnGuardConfig {
        let pick = |key: &str, default: f64| {
            let v = if options.has(key) {
                options.get(key).to_number()
            } else {
                default
            };
            js::round(js::or_num(v, default)).max(1.0)
        };
        TurnGuardConfig {
            max_steps: pick("maxSteps", DEFAULT_MAX_STEPS),
            max_repeated_errors: pick("maxRepeatedErrors", DEFAULT_MAX_REPEATED_ERRORS),
        }
    }
}

impl TurnGuard {
    pub fn new(config: TurnGuardConfig) -> TurnGuard {
        TurnGuard {
            config,
            turns: HashMap::new(),
        }
    }

    /// surfcore `src/turn-guard.js:41`.
    pub fn begin(&mut self, session_id: &str, key: &str, now: f64) -> &TurnState {
        let state = TurnState {
            session_id: session_id.to_string(),
            key: key.to_string(),
            started_at: now,
            steps: 0,
            errors: HashMap::new(),
            stopped: false,
            stop_reason: None,
        };
        self.turns.insert(session_id.to_string(), state);
        &self.turns[session_id]
    }

    /// surfcore `src/turn-guard.js:55`.
    pub fn get(&self, session_id: &str) -> Option<&TurnState> {
        self.turns.get(session_id)
    }

    fn stop(
        state: &mut TurnState,
        code: &'static str,
        reason: String,
        evidence: Val,
    ) -> Option<StopReason> {
        if state.stopped {
            return None;
        }
        state.stopped = true;
        let r = StopReason {
            code,
            reason,
            evidence,
        };
        state.stop_reason = Some(r.clone());
        Some(r)
    }

    /// One assistant step. surfcore `src/turn-guard.js:67`.
    pub fn note_step(&mut self, session_id: &str) -> Option<StopReason> {
        let max_steps = self.config.max_steps;
        let state = self.turns.get_mut(session_id).filter(|s| !s.stopped)?;
        state.steps += 1;
        if f64::from(state.steps) > max_steps {
            let evidence = Val::obj()
                .with("steps", f64::from(state.steps))
                .with("maxSteps", max_steps);
            return Self::stop(
                state,
                "TURN_STEPS_EXCEEDED",
                format!("单轮工具步数超过 {}", js::num_to_string(max_steps)),
                evidence,
            );
        }
        None
    }

    /// Tool error. surfcore `src/turn-guard.js:81`.
    pub fn note_tool_error(
        &mut self,
        session_id: &str,
        tool: &str,
        error: &str,
    ) -> Option<StopReason> {
        let max_rep = self.config.max_repeated_errors;
        let state = self.turns.get_mut(session_id).filter(|s| !s.stopped)?;
        if is_expected_tool_error(error) {
            return None;
        }
        let fingerprint = format!("{tool}:{}", normalize_error(error));
        let count = state.errors.get(&fingerprint).copied().unwrap_or(0) + 1;
        state.errors.insert(fingerprint.clone(), count);
        if f64::from(count) >= max_rep {
            let evidence = Val::obj()
                .with("tool", tool)
                .with("fingerprint", fingerprint)
                .with("count", f64::from(count))
                .with("maxRepeatedErrors", max_rep);
            return Self::stop(
                state,
                "TURN_REPEATED_TOOL_ERROR",
                format!("同一工具错误连续出现 {count} 次"),
                evidence,
            );
        }
        None
    }

    /// Budget exhausted mid-turn. surfcore `src/turn-guard.js:101`.
    pub fn note_budget_exhausted(&mut self, session_id: &str, hits: Val) -> Option<StopReason> {
        let state = self.turns.get_mut(session_id).filter(|s| !s.stopped)?;
        Self::stop(
            state,
            "TURN_BUDGET_EXHAUSTED",
            "回合进行中每日额度已耗尽".into(),
            Val::obj().with("hits", hits),
        )
    }

    /// surfcore `src/turn-guard.js:107`.
    pub fn end(&mut self, session_id: &str) {
        self.turns.remove(session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_error_stops_after_threshold() {
        let mut g = TurnGuard::new(TurnGuardConfig::default());
        g.begin("s", "k", 0.0);
        assert!(
            g.note_tool_error("s", "t", "timeout after 300 ms")
                .is_none()
        );
        assert!(
            g.note_tool_error("s", "t", "timeout  after 5000 ms")
                .is_none()
        );
        let stop = g.note_tool_error("s", "t", "timeout after 1.5 ms").unwrap();
        assert_eq!(stop.code, "TURN_REPEATED_TOOL_ERROR");
        assert!(g.note_step("s").is_none());
    }

    #[test]
    fn expected_rejections_do_not_count() {
        let mut g = TurnGuard::new(TurnGuardConfig::from_val(
            &Val::obj().with("maxRepeatedErrors", 1.0),
        ));
        g.begin("s", "", 0.0);
        assert!(
            g.note_tool_error("s", "qq_close_conversation", "收尾失败：请先回答")
                .is_none()
        );
        assert!(g.note_tool_error("s", "t", "boom").is_some());
    }

    #[test]
    fn normalizes_numbers_and_spaces() {
        assert_eq!(normalize_error("  a 12 b3  1.5 "), "a # b3 #");
    }
}
