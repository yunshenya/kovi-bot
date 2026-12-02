// SPDX-License-Identifier: GPL-3.0-only
//! 发送前的“打字时间”。
//!
//! 不是固定延迟：中文按字、英文按字符估算，再加一点抖动。只作用于本轮第一条
//! 文本；图片/表情不延迟，分条之间的间隔仍由 `send::compute_gaps_v2` 负责。
//!
//! 这段停顿同时是私聊"对方正在输入…"的窗口：`outbound::drain_texts` 在睡之前先让
//! 端口调一次 NapCat 的 `set_input_status`（群聊没有这个状态，协议端写死了一对一）。
//!
//! 纯函数：随机数由调用方传入，测试可以用固定序列。

use crate::rng::Rng;

/// 中文字符的基准输入时间。
pub const CHINESE_MS: f64 = 300.0;
/// 其他可见字符的基准输入时间。
pub const OTHER_MS: f64 = 130.0;
/// 单条消息最多模拟多久；再长就像“正在输入”卡住了。
pub const MAX_MS: f64 = 8000.0;
/// 最短延迟：短回复（“666”“诶”）也得停一下。
///
/// 2026-12-02 主人反馈“群聊和私聊打字都太快”，下限从 900ms 抬到 2s；整句按
/// 300ms/字估算，最长 8s——那几秒正好让私聊的“对方正在输入…”亮得起来。
pub const MIN_MS: f64 = 2000.0;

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

    /// 比较要取**超过下限**的长度：短句都会落到 MIN_MS，比不出快慢。
    #[test]
    fn chinese_is_slower_than_ascii() {
        let chinese = delay_ms("你好世界你好世界你好世界", &mut rng());
        let ascii = delay_ms("abcdefghijklmnopqrst", &mut rng());
        assert!(chinese > ascii, "chinese={chinese} ascii={ascii}");
    }

    /// 短回复也要停到 MIN_MS：这一格是"打字太快"的直接判据。
    /// 变异：把 MIN_MS 改回 900 → 三条字符只算 900ms，本条红。
    #[test]
    fn short_replies_still_wait_for_the_floor() {
        assert_eq!(MIN_MS, 2000.0);
        assert_eq!(delay_ms("666", &mut rng()), MIN_MS);
        assert_eq!(delay_ms("诶", &mut rng()), MIN_MS);
    }

    #[test]
    fn long_text_is_capped() {
        let text = "好".repeat(500);
        assert_eq!(MAX_MS, 8000.0);
        assert_eq!(delay_ms(&text, &mut rng()), 8000.0);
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
