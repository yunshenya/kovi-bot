// SPDX-License-Identifier: GPL-3.0-only
//! 安静期防抖：把连发消息合成一批，再交给唤醒判定。
//!
//! 与 surfcore 的固定 `batchWindowMs` 不同，这里按“谁在说、说的是什么、有
//! 没有人叫她”重算截止时间：
//! - 新批次按安静/活跃选初始等待；同人续发、换人续发各有自己的等待；
//! - 裸图开批至少等 4 秒，纯表情包只能提前、不能延长；
//! - @/提及最多等 1 秒，连续 @ 取最早；
//! - 整批从第一条实际收到起最多 8 秒（`batchWindowMs` 仍作为上限）。
//!
//! 纯逻辑：时间由调用方传入，不读墙钟，不碰状态存储。

use crate::js::Val;

/// 一批消息的形状。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Text,
    BareImage,
    PureEmoji,
}

/// 一次到达。
#[derive(Clone, Copy, Debug)]
pub struct Arrival<'a> {
    pub author: &'a str,
    pub shape: Shape,
    pub at_bot: bool,
    pub received_at: f64,
    pub now: f64,
}

/// 档位参数。当前只有自然档；字段留着是为了以后加档位时不必改调用点。
#[derive(Clone, Copy, Debug)]
pub struct DebounceConfig {
    pub quiet_ms: f64,
    pub active_ms: f64,
    pub same_author_ms: f64,
    pub other_author_ms: f64,
    pub bare_image_min_ms: f64,
    pub batch_max_ms: f64,
    pub mention_cap_ms: f64,
}

impl DebounceConfig {
    #[must_use]
    pub fn natural(batch_max_ms: f64) -> Self {
        let batch_max = if batch_max_ms.is_finite() && batch_max_ms >= 1000.0 {
            batch_max_ms
        } else {
            8000.0
        };
        Self {
            quiet_ms: 2000.0,
            active_ms: 5000.0,
            same_author_ms: 2000.0,
            other_author_ms: 500.0,
            bare_image_min_ms: 4000.0,
            batch_max_ms: batch_max,
            mention_cap_ms: 1000.0,
        }
    }
}

/// 一个会话的防抖状态，持久化在 `runtime.debounce`。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DebounceState {
    pub first_at: f64,
    pub last_at: f64,
    pub last_author: String,
    pub deadline: f64,
    pub urgent_at: f64,
}

impl DebounceState {
    #[must_use]
    pub fn from_val(value: &Val) -> Self {
        Self {
            first_at: value.get("firstAt").to_number(),
            last_at: value.get("lastAt").to_number(),
            last_author: value.get("lastAuthor").to_string_or_empty(),
            deadline: value.get("deadline").to_number(),
            urgent_at: value.get("urgentAt").to_number(),
        }
    }

    #[must_use]
    pub fn to_val(&self) -> Val {
        Val::obj()
            .with("firstAt", self.first_at)
            .with("lastAt", self.last_at)
            .with("lastAuthor", self.last_author.as_str())
            .with("deadline", self.deadline)
            .with("urgentAt", self.urgent_at)
    }

    /// 本批已收走：保留上一条的时间与作者，供下一批判断安静/活跃。
    pub fn consume(&mut self) {
        self.first_at = 0.0;
        self.deadline = 0.0;
        self.urgent_at = 0.0;
    }
}

/// 一次观察的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    pub deadline: f64,
    pub reason: String,
}

const QUIET_GAP_MS: f64 = 30_000.0;

/// 观察一条新消息，更新状态并返回新的截止时间。
pub fn observe(
    state: &mut DebounceState,
    cfg: &DebounceConfig,
    arrival: Arrival<'_>,
) -> Observation {
    let received = if arrival.received_at.is_finite() {
        arrival.received_at
    } else {
        arrival.now
    };
    // 预处理耗掉的时间也算进去，但不让乱序时间轴倒退。
    let at = arrival.now - (arrival.now - received).max(0.0);
    let at = at.max(state.last_at);
    let previous = state.last_at;
    let previous_author = state.last_author.clone();
    let new_batch = state.first_at <= 0.0;
    if new_batch {
        state.first_at = at;
    }
    if arrival.at_bot {
        let urgent = at + cfg.mention_cap_ms;
        state.urgent_at = if state.urgent_at > 0.0 {
            state.urgent_at.min(urgent)
        } else {
            urgent
        };
    }

    // 已到期但还没被消费的批次，不允许被新消息重新延长。
    if state.deadline > 0.0 && state.deadline <= arrival.now {
        state.last_at = at;
        state.last_author = arrival.author.to_string();
        return Observation {
            deadline: state.deadline,
            reason: "批次已到期，不再延长等待".to_string(),
        };
    }

    let mut reasons: Vec<String> = Vec::new();
    let mut wait = if new_batch {
        let active = previous > 0.0 && at - previous <= QUIET_GAP_MS;
        let base = if active { cfg.active_ms } else { cfg.quiet_ms };
        reasons.push(format!(
            "{}开批 {base:.0} 毫秒",
            if active { "活跃" } else { "安静" }
        ));
        base
    } else if arrival.author == previous_author {
        reasons.push(format!("同人续发 {0:.0} 毫秒", cfg.same_author_ms));
        cfg.same_author_ms
    } else {
        reasons.push(format!("换人 {0:.0} 毫秒", cfg.other_author_ms));
        cfg.other_author_ms
    };

    if new_batch && arrival.shape == Shape::BareImage && wait < cfg.bare_image_min_ms {
        reasons.push(format!("裸图开批至少 {0:.0} 毫秒", cfg.bare_image_min_ms));
        wait = cfg.bare_image_min_ms;
    }

    let mut candidate = at + wait;
    if !new_batch && arrival.shape == Shape::PureEmoji {
        reasons.push("纯表情包不延长等待".to_string());
        candidate = candidate.min(state.deadline);
    }

    let batch_limit = state.first_at + cfg.batch_max_ms;
    if candidate > batch_limit {
        reasons.push(format!("整批上限 {0:.0} 毫秒", cfg.batch_max_ms));
    }
    candidate = candidate.min(batch_limit);
    if state.urgent_at > 0.0 && candidate > state.urgent_at {
        reasons.push(format!("@/提及上限 {0:.0} 毫秒", cfg.mention_cap_ms));
        candidate = candidate.min(state.urgent_at);
    }

    state.deadline = candidate;
    state.last_at = at;
    state.last_author = arrival.author.to_string();
    Observation {
        deadline: candidate,
        reason: reasons.join("；"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_793_000_000_000.0;

    fn arrival<'a>(author: &'a str, shape: Shape, at_bot: bool, now: f64) -> Arrival<'a> {
        Arrival {
            author,
            shape,
            at_bot,
            received_at: now,
            now,
        }
    }

    #[test]
    fn quiet_batch_waits_two_seconds_and_same_author_extends() {
        let cfg = DebounceConfig::natural(8000.0);
        let mut state = DebounceState::default();
        let first = observe(&mut state, &cfg, arrival("甲", Shape::Text, false, NOW));
        assert!((first.deadline - (NOW + 2000.0)).abs() < 0.001);
        let second = observe(
            &mut state,
            &cfg,
            arrival("甲", Shape::Text, false, NOW + 1000.0),
        );
        assert!((second.deadline - (NOW + 3000.0)).abs() < 0.001);
        assert!(second.reason.contains("同人续发"));
    }

    #[test]
    fn different_author_shortens_to_half_a_second() {
        let cfg = DebounceConfig::natural(8000.0);
        let mut state = DebounceState::default();
        let _ = observe(&mut state, &cfg, arrival("甲", Shape::Text, false, NOW));
        let other = observe(
            &mut state,
            &cfg,
            arrival("乙", Shape::Text, false, NOW + 500.0),
        );
        assert!((other.deadline - (NOW + 1000.0)).abs() < 0.001);
        assert!(other.reason.contains("换人"));
    }

    #[test]
    fn at_mention_caps_the_batch_at_one_second() {
        let cfg = DebounceConfig::natural(8000.0);
        let mut state = DebounceState::default();
        let _ = observe(&mut state, &cfg, arrival("甲", Shape::Text, false, NOW));
        let at = observe(
            &mut state,
            &cfg,
            arrival("甲", Shape::Text, true, NOW + 100.0),
        );
        assert!((at.deadline - (NOW + 1100.0)).abs() < 0.001);
        assert!(at.reason.contains("@/提及上限"));
    }

    #[test]
    fn bare_image_new_batch_waits_four_seconds() {
        let cfg = DebounceConfig::natural(8000.0);
        let mut state = DebounceState::default();
        let out = observe(
            &mut state,
            &cfg,
            arrival("甲", Shape::BareImage, false, NOW),
        );
        assert!((out.deadline - (NOW + 4000.0)).abs() < 0.001);
        assert!(out.reason.contains("裸图"));
    }

    #[test]
    fn pure_emoji_cannot_extend_but_can_pull_earlier() {
        let cfg = DebounceConfig::natural(8000.0);
        let mut state = DebounceState::default();
        let first = observe(&mut state, &cfg, arrival("甲", Shape::Text, false, NOW));
        let emoji = observe(
            &mut state,
            &cfg,
            arrival("甲", Shape::PureEmoji, false, NOW + 100.0),
        );
        assert_eq!(emoji.deadline, first.deadline);
        assert!(emoji.reason.contains("不延长"));
    }

    #[test]
    fn whole_batch_cannot_exceed_eight_seconds() {
        let cfg = DebounceConfig::natural(3000.0);
        let mut state = DebounceState::default();
        let _ = observe(&mut state, &cfg, arrival("甲", Shape::Text, false, NOW));
        let late = observe(
            &mut state,
            &cfg,
            arrival("甲", Shape::Text, false, NOW + 1500.0),
        );
        assert!((late.deadline - (NOW + 3000.0)).abs() < 0.001);
    }

    #[test]
    fn expired_batch_is_not_extended() {
        let cfg = DebounceConfig::natural(8000.0);
        let mut state = DebounceState::default();
        let first = observe(&mut state, &cfg, arrival("甲", Shape::Text, false, NOW));
        let late = observe(
            &mut state,
            &cfg,
            arrival("乙", Shape::Text, false, NOW + 9000.0),
        );
        assert_eq!(late.deadline, first.deadline);
        assert!(late.reason.contains("已到期"));
    }

    #[test]
    fn consume_resets_batch_but_keeps_last_arrival() {
        let cfg = DebounceConfig::natural(8000.0);
        let mut state = DebounceState::default();
        let _ = observe(&mut state, &cfg, arrival("甲", Shape::Text, false, NOW));
        state.consume();
        assert_eq!(state.deadline, 0.0);
        assert_eq!(state.first_at, 0.0);
        assert_eq!(state.last_at, NOW);
        assert_eq!(state.last_author, "甲");
    }

    #[test]
    fn state_round_trips_through_val() {
        let state = DebounceState {
            first_at: 1.0,
            last_at: 2.0,
            last_author: "甲".into(),
            deadline: 3.0,
            urgent_at: 4.0,
        };
        assert_eq!(DebounceState::from_val(&state.to_val()), state);
    }
}
