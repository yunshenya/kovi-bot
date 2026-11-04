// SPDX-License-Identifier: GPL-3.0-only
//! 发送前的“打字时间”。
//!
//! 不是固定延迟：中文按字、英文按字符估算，再加一点抖动。只作用于本轮第一条
//! 文本；图片/表情不延迟，分条之间的间隔仍由 `send::compute_gaps_v2` 负责。
//!
//! 纯函数：随机数由调用方传入，测试可以用固定序列。

use crate::rng::Rng;

/// 中文字符的基准输入时间。
pub const CHINESE_MS: f64 = 120.0;
/// 其他可见字符的基准输入时间。
pub const OTHER_MS: f64 = 60.0;
/// 单条消息最多模拟多久；再长就像“正在输入”卡住了。
pub const MAX_MS: f64 = 3000.0;
/// 最短延迟：让“秒回”也有一点点间隙。
pub const MIN_MS: f64 = 120.0;

/// 估算一条文本的打字延迟（毫秒）。
#[must_use]
pub fn delay_ms(text: &str, rng: &mut dyn Rng) -> f64 {
    let mut chinese = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            chinese += 1;
        } else {
            other += 1;
        }
    }
    if chinese == 0 && other == 0 {
        return 0.0;
    }
    let base = chinese as f64 * CHINESE_MS + other as f64 * OTHER_MS;
    // 0.85 ~ 1.15 的抖动；不用高斯，避免极端值。
    let jitter = 0.85 + rng.random().clamp(0.0, 1.0) * 0.3;
    (base * jitter).clamp(MIN_MS, MAX_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SplitMix64;

    fn rng() -> SplitMix64 {
        SplitMix64::new(7)
    }

    #[test]
    fn empty_text_is_instant() {
        assert_eq!(delay_ms("   ", &mut rng()), 0.0);
    }

    #[test]
    fn chinese_is_slower_than_ascii() {
        let chinese = delay_ms("你好世界", &mut rng());
        let ascii = delay_ms("abcd", &mut rng());
        assert!(chinese > ascii);
    }

    #[test]
    fn long_text_is_capped() {
        let text = "好".repeat(500);
        assert_eq!(MAX_MS, 3000.0);
        assert_eq!(delay_ms(&text, &mut rng()), 3000.0);
    }

    #[test]
    fn jitter_stays_in_range() {
        for seed in 0..32 {
            let mut rng = SplitMix64::new(seed);
            let delay = delay_ms("你好", &mut rng);
            assert!((MIN_MS..=MAX_MS).contains(&delay));
        }
    }
}
