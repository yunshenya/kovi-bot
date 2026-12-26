// SPDX-License-Identifier: GPL-3.0-only
//! 时间采样与留出集评分分开。60 条验证转移的最近秩 P99 实际是最大值，
//! 单次线程抢占就可能主导读数。按完整轮次测量至少 1000 次单次推理，
//! 不过滤离群值，不重复计入任何效果指标。CI 同时在 release 产物上重跑相同门限。

use std::{
    hint::black_box,
    time::{Duration, Instant},
};

pub(super) fn p99_us<T, U>(inputs: &[T], infer: impl Fn(&T) -> U) -> u64 {
    measure(inputs, |input| {
        let start = Instant::now();
        black_box(infer(black_box(input)));
        start.elapsed()
    })
}

fn measure<T>(inputs: &[T], mut time: impl FnMut(&T) -> Duration) -> u64 {
    assert!(!inputs.is_empty());
    let mut stream = inputs.iter().cycle();
    for input in stream.by_ref().take(32) {
        time(input);
    }
    let count = 1_000usize.div_ceil(inputs.len()) * inputs.len();
    let mut samples: Vec<_> = stream.take(count).map(time).collect();
    let rank = (count * 99).div_ceil(100);
    let (_, p99, _) = samples.select_nth_unstable(rank - 1);
    p99.as_nanos().div_ceil(1_000) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_uses_full_rounds_and_keeps_the_slow_percentile() {
        let inputs = std::array::from_fn::<_, 60, _>(|i| i);
        for (slow, expected) in [(10, 2), (11, 1_000)] {
            let mut calls = 0usize;
            let mut seen = [0; 60];
            let p99 = measure(&inputs, |&i| {
                calls += 1;
                if calls <= 32 {
                    return Duration::from_secs(1);
                }
                seen[i] += 1;
                if calls <= 32 + slow {
                    Duration::from_micros(1_000)
                } else {
                    Duration::from_nanos(1_001)
                }
            });
            assert_eq!(seen, [17; 60]);
            assert_eq!(p99, expected);
        }
    }
}
