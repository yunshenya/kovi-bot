// SPDX-License-Identifier: GPL-3.0-only
//! 常量空间的延迟直方图。每个样本只进入一个桶，分位值是该桶上界，单位微秒。
use serde::{Deserialize, Serialize};

const UPPER_US: [u64; 32] = [
    1,
    5,
    10,
    25,
    50,
    100,
    250,
    500,
    1_000,
    2_000,
    5_000,
    10_000,
    20_000,
    50_000,
    100_000,
    200_000,
    300_000,
    400_000,
    500_000,
    750_000,
    1_000_000,
    1_500_000,
    2_000_000,
    3_000_000,
    5_000_000,
    8_000_000,
    10_000_000,
    15_000_000,
    30_000_000,
    60_000_000,
    120_000_000,
    u64::MAX,
];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencyHistogram {
    counts: [u64; UPPER_US.len()],
    count: u64,
    max_us: u64,
}

impl LatencyHistogram {
    pub fn record_us(&mut self, us: u64) {
        let index = UPPER_US.partition_point(|&limit| limit < us);
        self.counts[index] = self.counts[index].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.max_us = self.max_us.max(us);
    }

    fn percentile_upper_us(&self, p: u8) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let rank = (u128::from(self.count) * u128::from(p)).div_ceil(100) as u64;
        let mut seen = 0_u64;
        for (limit, n) in UPPER_US.iter().zip(self.counts) {
            seen = seen.saturating_add(n);
            if seen >= rank {
                return Some((*limit).min(self.max_us));
            }
        }
        None
    }

    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "count": self.count,
            "p50_upper_us": self.percentile_upper_us(50),
            "p95_upper_us": self.percentile_upper_us(95),
            "p99_upper_us": self.percentile_upper_us(99),
            "max_us": (self.count>0).then_some(self.max_us),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_include_edges_and_report_the_nearest_rank_even_with_a_long_tail() {
        let mut h = LatencyHistogram::default();
        assert!(h.summary()["p95_upper_us"].is_null());
        for _ in 0..95 {
            h.record_us(1_000);
        }
        for _ in 0..4 {
            h.record_us(1_001);
        }
        h.record_us(u64::MAX);
        assert_eq!(h.summary()["p95_upper_us"], 1_000);
        assert_eq!(h.summary()["p99_upper_us"], 2_000);
        assert_eq!(h.summary()["count"], 100);
        assert_eq!(h.summary()["max_us"], u64::MAX);
        h.record_us(9_000_000);
        assert_eq!(h.summary()["p95_upper_us"], 2_000);
        assert_eq!(h.summary()["p99_upper_us"], 10_000_000);
        assert_eq!(h.counts.iter().sum::<u64>(), 101);
    }
}
