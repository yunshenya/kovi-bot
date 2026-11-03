//! 主动开口的"反响"：她主动说的话有没有人接，连续地调制下一次开口的间隔。
//!
//! 每个目标（`group:<群号>` / `private:<QQ号>`）一条连续状态 `level ∈ [-1, 1]`：
//!
//! - 主动开口投递成功 → 开始"等回音"；
//! - 等回音期间对方接住了（私聊：对方回话；群聊：有人点名 / 引用 / 明确对她说，
//!   判据是宿主已有的"这条是冲她来的"信号，不看关键词）→ `level` 往 +1 拉；
//! - 超过 `uptake_window_secs` 还没人接 → `level` 往 -1 拉；
//! - 没有新证据时 `level` 按半衰期回落到 0（"短暂提高"与"慢慢原谅"都靠它）。
//!
//! 输出只有一个数：目标冷却的乘数。`level < 0` 时是 `max_backoff^(-level)`（≥1，
//! 间隔变长），`level > 0` 时是 `min_multiplier^level`（≤1，间隔变短）。没有阈值、
//! 没有规则切换；判定"要不要说、说什么"仍在 Core 的回合里。
//!
//! 状态只在进程内存里：重启等于"没有证据"，乘数回到 1，即原有行为。

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// 每一步证据把 `level` 往目标方向拉的比例（0..1）。
const EVIDENCE_GAIN: f64 = 0.5;
/// 记住的目标数上限；超出时丢掉最接近中性的那条。
const MAX_TARGETS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ReceptionParams {
    pub(crate) uptake_window_secs: u64,
    pub(crate) half_life_secs: u64,
    pub(crate) max_backoff: f64,
    pub(crate) min_multiplier: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TargetReception {
    level: f64,
    updated_at: DateTime<Utc>,
    awaiting_since: Option<DateTime<Utc>>,
}

/// 一组目标的反响状态。纯数据 + 显式时间，便于测试。
#[derive(Debug, Default)]
pub(crate) struct ReceptionBook {
    targets: HashMap<String, TargetReception>,
}

fn decayed(level: f64, elapsed_secs: f64, half_life_secs: u64) -> f64 {
    if elapsed_secs <= 0.0 {
        return level;
    }
    level * 0.5_f64.powf(elapsed_secs / half_life_secs.max(1) as f64)
}

impl ReceptionBook {
    /// 把一个目标推进到 `now`：衰减，并结算已经过期的"等回音"。
    fn advance(&mut self, target: &str, now: DateTime<Utc>, params: ReceptionParams) {
        let Some(entry) = self.targets.get_mut(target) else {
            return;
        };
        if let Some(since) = entry.awaiting_since {
            let deadline = since + chrono::Duration::seconds(params.uptake_window_secs as i64);
            if now >= deadline {
                // 先衰减到期限那一刻，再记一次"没人接"，然后继续衰减到现在。
                let to_deadline = (deadline - entry.updated_at).num_milliseconds() as f64 / 1000.0;
                let level = decayed(entry.level, to_deadline, params.half_life_secs);
                entry.level = level - EVIDENCE_GAIN * (1.0 + level);
                entry.updated_at = deadline;
                entry.awaiting_since = None;
            }
        }
        let elapsed = (now - entry.updated_at).num_milliseconds() as f64 / 1000.0;
        entry.level = decayed(entry.level, elapsed, params.half_life_secs).clamp(-1.0, 1.0);
        if now > entry.updated_at {
            entry.updated_at = now;
        }
    }

    /// 主动开口投递成功：开始等回音。
    pub(crate) fn record_reach_out(
        &mut self,
        target: &str,
        now: DateTime<Utc>,
        params: ReceptionParams,
    ) {
        self.advance(target, now, params);
        if self.targets.len() >= MAX_TARGETS
            && !self.targets.contains_key(target)
            && let Some(key) = self
                .targets
                .iter()
                .filter(|(_, entry)| entry.awaiting_since.is_none())
                .min_by(|a, b| a.1.level.abs().total_cmp(&b.1.level.abs()))
                .map(|(key, _)| key.clone())
        {
            self.targets.remove(&key);
        }
        let entry = self
            .targets
            .entry(target.to_owned())
            .or_insert(TargetReception {
                level: 0.0,
                updated_at: now,
                awaiting_since: None,
            });
        entry.awaiting_since = Some(now);
    }

    /// 目标那边来了一条消息。`engaged` 是宿主已有的"这条是冲她来的"判断。
    pub(crate) fn record_inbound(
        &mut self,
        target: &str,
        now: DateTime<Utc>,
        engaged: bool,
        params: ReceptionParams,
    ) {
        if !engaged {
            return;
        }
        self.advance(target, now, params);
        let Some(entry) = self.targets.get_mut(target) else {
            return;
        };
        if entry.awaiting_since.take().is_some() {
            entry.level += EVIDENCE_GAIN * (1.0 - entry.level);
        }
    }

    /// 目标冷却的乘数（1 = 不调制）。
    pub(crate) fn cooldown_multiplier(
        &mut self,
        target: &str,
        now: DateTime<Utc>,
        params: ReceptionParams,
    ) -> f64 {
        self.advance(target, now, params);
        let level = self.targets.get(target).map_or(0.0, |entry| entry.level);
        multiplier_for(level, params)
    }

    /// 观测用：当前 `level`（不存在即 0）。
    pub(crate) fn level(
        &mut self,
        target: &str,
        now: DateTime<Utc>,
        params: ReceptionParams,
    ) -> f64 {
        self.advance(target, now, params);
        self.targets.get(target).map_or(0.0, |entry| entry.level)
    }
}

fn multiplier_for(level: f64, params: ReceptionParams) -> f64 {
    if level < 0.0 {
        params.max_backoff.max(1.0).powf(-level)
    } else {
        params
            .min_multiplier
            .clamp(f64::MIN_POSITIVE, 1.0)
            .powf(level)
    }
}

static BOOK: LazyLock<Mutex<ReceptionBook>> =
    LazyLock::new(|| Mutex::new(ReceptionBook::default()));

fn params() -> Option<ReceptionParams> {
    crate::config::get().proactive().reception_params()
}

pub(crate) fn group_target(group_id: i64) -> String {
    format!("group:{group_id}")
}

pub(crate) fn private_target(user_id: i64) -> String {
    format!("private:{user_id}")
}

/// 主动开口投递成功之后调用。
pub(crate) fn note_reach_out(target: &str) {
    let Some(params) = params() else {
        return;
    };
    if let Ok(mut book) = BOOK.lock() {
        book.record_reach_out(target, Utc::now(), params);
    }
}

/// 每条被接纳的入站消息调用。
pub(crate) fn note_inbound(target: &str, at: DateTime<Utc>, engaged: bool) {
    let Some(params) = params() else {
        return;
    };
    if let Ok(mut book) = BOOK.lock() {
        book.record_inbound(target, at, engaged, params);
    }
}

/// 把一个冷却时长按反响调制。功能关闭时原样返回。
pub(crate) fn scaled_cooldown_secs(target: &str, base_secs: u64) -> u64 {
    let Some(params) = params() else {
        return base_secs;
    };
    let Ok(mut book) = BOOK.lock() else {
        return base_secs;
    };
    let now = Utc::now();
    let multiplier = book.cooldown_multiplier(target, now, params);
    let scaled = (base_secs as f64 * multiplier).round().max(1.0) as u64;
    if scaled != base_secs {
        kovi::log::debug!(
            "Yunxi proactive reception: target={target} level={:.3} cooldown {base_secs}s -> {scaled}s",
            book.level(target, now, params)
        );
    }
    scaled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> ReceptionParams {
        ReceptionParams {
            uptake_window_secs: 1_800,
            half_life_secs: 21_600,
            max_backoff: 3.0,
            min_multiplier: 0.6,
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + secs, 0).expect("timestamp")
    }

    #[test]
    fn an_unknown_target_is_not_modulated() {
        let mut book = ReceptionBook::default();
        assert_eq!(book.cooldown_multiplier("group:1", at(0), params()), 1.0);
    }

    #[test]
    fn ignored_reach_outs_lengthen_the_next_interval_progressively() {
        let mut book = ReceptionBook::default();
        book.record_reach_out("group:1", at(0), params());
        // 等回音期间不惩罚：还没到期限。
        assert_eq!(book.cooldown_multiplier("group:1", at(600), params()), 1.0);
        let once = book.cooldown_multiplier("group:1", at(1_900), params());
        assert!(once > 1.3, "一次没人接，间隔应明显变长：{once}");
        book.record_reach_out("group:1", at(2_000), params());
        let twice = book.cooldown_multiplier("group:1", at(4_000), params());
        assert!(twice > once, "连着没人接，越退越远：{once} -> {twice}");
        assert!(twice <= 3.0, "有上限：{twice}");
    }

    #[test]
    fn uptake_briefly_shortens_the_interval_then_fades() {
        let mut book = ReceptionBook::default();
        book.record_reach_out("private:7", at(0), params());
        book.record_inbound("private:7", at(120), true, params());
        let soon = book.cooldown_multiplier("private:7", at(200), params());
        assert!((0.6..1.0).contains(&soon), "被接住后短暂变短：{soon}");
        let later = book.cooldown_multiplier("private:7", at(200 + 4 * 21_600), params());
        assert!(
            later > soon && (later - 1.0).abs() < 0.05,
            "随时间回到中性：{later}"
        );
    }

    #[test]
    fn messages_not_aimed_at_her_are_not_uptake() {
        let mut book = ReceptionBook::default();
        book.record_reach_out("group:1", at(0), params());
        book.record_inbound("group:1", at(60), false, params());
        let multiplier = book.cooldown_multiplier("group:1", at(1_900), params());
        assert!(multiplier > 1.0, "群里别人自己聊不算接住她：{multiplier}");
    }

    #[test]
    fn engagement_without_a_pending_reach_out_changes_nothing() {
        let mut book = ReceptionBook::default();
        book.record_inbound("group:1", at(0), true, params());
        assert_eq!(book.cooldown_multiplier("group:1", at(10), params()), 1.0);
    }

    #[test]
    fn a_reply_after_backoff_recovers_toward_normal() {
        let mut book = ReceptionBook::default();
        book.record_reach_out("group:1", at(0), params());
        let cold = book.cooldown_multiplier("group:1", at(1_900), params());
        book.record_reach_out("group:1", at(2_000), params());
        book.record_inbound("group:1", at(2_100), true, params());
        let warm = book.cooldown_multiplier("group:1", at(2_200), params());
        assert!(warm < cold, "被接住后退避应回收：{cold} -> {warm}");
    }
}
