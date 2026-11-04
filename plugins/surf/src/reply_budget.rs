// SPDX-License-Identifier: GPL-3.0-only
//! 软唤醒预算：让“她最近说得太多”这件事反过来压住普通消息的唤醒概率。
//!
//! 只作用于软唤醒（`probability`）。@、私聊、管理员、引用她自己的消息都是
//! 硬触发，永远不受预算影响。
//!
//! 判据只有一个：最近一小时实际发出多少条。超过目标就线性收紧，最低压到
//! 原概率的四分之一；低于目标不放大——模型自己设的概率仍然是上限。

/// 统计窗口。
pub const WINDOW_MS: f64 = 60.0 * 60.0 * 1000.0;
/// 目标发言数按每小时唤醒上限的一半取值：上限是“别刷屏”，目标是“别太爱说”。
pub const TARGET_SENDS_PER_HOUR: f64 = 6.0;
/// 最紧时保留的比例。
pub const MIN_FACTOR: f64 = 0.25;

/// 返回乘在 `probability` 上的系数，范围 `[MIN_FACTOR, 1.0]`。
#[must_use]
pub fn factor(send_times: &[f64], now: f64, target: f64) -> f64 {
    if !target.is_finite() || target <= 0.0 {
        return 1.0;
    }
    let since = now - WINDOW_MS;
    let sent = send_times
        .iter()
        .filter(|at| at.is_finite() && **at > since && **at <= now)
        .count() as f64;
    if sent <= target {
        return 1.0;
    }
    let over = (sent - target) / target;
    (1.0 - 0.75 * over.clamp(0.0, 1.0)).max(MIN_FACTOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_793_000_000_000.0;

    fn sends(count: usize) -> Vec<f64> {
        (0..count)
            .map(|index| NOW - index as f64 * 1000.0)
            .collect()
    }

    #[test]
    fn under_target_keeps_the_model_probability() {
        assert_eq!(factor(&sends(3), NOW, 6.0), 1.0);
    }

    #[test]
    fn at_target_still_one() {
        assert_eq!(factor(&sends(6), NOW, 6.0), 1.0);
    }

    #[test]
    fn double_target_tightens_to_the_floor() {
        assert_eq!(MIN_FACTOR, 0.25);
        assert!((factor(&sends(12), NOW, 6.0) - 0.25).abs() < 0.001);
    }

    #[test]
    fn old_sends_leave_the_window() {
        let old = vec![NOW - WINDOW_MS - 1.0; 12];
        assert_eq!(factor(&old, NOW, 6.0), 1.0);
    }

    #[test]
    fn zero_target_never_blocks() {
        assert_eq!(factor(&sends(12), NOW, 0.0), 1.0);
    }
}
