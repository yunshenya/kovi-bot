// SPDX-License-Identifier: GPL-3.0-only
//! Peak/off-peak CNY rates for provider usage. Port of the pricing half of
//! surfcore `src/model-prices.js` (59ec306). The ledger the wake gate reads is
//! the `cny` column; this module is what turns a provider usage event into
//! that number.

use chrono::{Datelike, TimeZone, Timelike};

use crate::js;

/// CNY per million tokens, off-peak. Peak is `PEAK_MULTIPLIER` times this.
#[derive(Clone, Copy, Debug)]
pub struct OffRates {
    pub cache_hit: f64,
    pub cache_miss: f64,
    pub cache_write: f64,
    pub output: f64,
}

pub const PEAK_MULTIPLIER: f64 = 2.0;
pub const UNIT: f64 = 1_000_000.0;

const FLASH: OffRates = OffRates {
    cache_hit: 0.02,
    cache_miss: 1.0,
    cache_write: 1.0,
    output: 4.0,
};
const PRO: OffRates = OffRates {
    cache_hit: 0.15,
    cache_miss: 4.5,
    cache_write: 4.5,
    output: 13.5,
};

/// 2026–2027 statutory holidays used by the peak-hour check (Beijing dates).
const HOLIDAYS: &[&str] = &[
    "2026-01-01",
    "2026-01-02",
    "2026-01-03",
    "2026-02-15",
    "2026-02-16",
    "2026-02-17",
    "2026-02-18",
    "2026-02-19",
    "2026-02-20",
    "2026-02-21",
    "2026-02-22",
    "2026-02-23",
    "2026-04-04",
    "2026-04-05",
    "2026-04-06",
    "2026-05-01",
    "2026-05-02",
    "2026-05-03",
    "2026-05-04",
    "2026-05-05",
    "2026-06-19",
    "2026-06-20",
    "2026-06-21",
    "2026-09-25",
    "2026-09-26",
    "2026-09-27",
    "2026-10-01",
    "2026-10-02",
    "2026-10-03",
    "2026-10-04",
    "2026-10-05",
    "2026-10-06",
    "2026-10-07",
    "2027-01-01",
    "2027-01-02",
    "2027-01-03",
    "2027-02-05",
    "2027-02-06",
    "2027-02-07",
    "2027-02-08",
    "2027-02-09",
    "2027-02-10",
    "2027-02-11",
    "2027-02-12",
    "2027-02-13",
    "2027-04-04",
    "2027-04-05",
    "2027-04-06",
    "2027-05-01",
    "2027-05-02",
    "2027-05-03",
    "2027-05-04",
    "2027-05-05",
    "2027-06-09",
    "2027-06-10",
    "2027-06-11",
    "2027-09-15",
    "2027-09-16",
    "2027-09-17",
    "2027-10-01",
    "2027-10-02",
    "2027-10-03",
    "2027-10-04",
    "2027-10-05",
    "2027-10-06",
    "2027-10-07",
];

#[derive(Clone, Copy, Debug)]
pub struct UsageBuckets {
    pub cache_miss: f64,
    pub cache_hit: f64,
    pub cache_write: f64,
    pub output: f64,
    pub reasoning: f64,
}

impl UsageBuckets {
    pub fn from_provider(prompt: f64, completion: f64, cached: f64) -> Self {
        let prompt = if prompt.is_finite() && prompt > 0.0 {
            prompt
        } else {
            0.0
        };
        let completion = if completion.is_finite() && completion > 0.0 {
            completion
        } else {
            0.0
        };
        let cached = if cached.is_finite() && cached > 0.0 {
            cached
        } else {
            0.0
        };
        let hit = cached.min(prompt);
        Self {
            cache_miss: (prompt - hit).max(0.0).round(),
            cache_hit: hit.round(),
            cache_write: 0.0,
            output: completion.round(),
            reasoning: 0.0,
        }
    }
}

fn rates_for(model: &str) -> (OffRates, bool) {
    let key = model.trim();
    let (rates, known) = match key {
        "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp" => (FLASH, true),
        "deepseek-v4-pro" | "deepseek-pro" => (PRO, true),
        _ => (FLASH, false),
    };
    (rates, known)
}

fn beijing(at_ms: f64) -> Option<chrono::DateTime<chrono_tz::Tz>> {
    chrono_tz::Asia::Shanghai
        .timestamp_millis_opt(at_ms as i64)
        .single()
}

/// Weekday 09:00–12:00 or 14:00–18:00 Beijing, excluding the holiday table.
pub fn is_peak_at(at_ms: f64) -> bool {
    let Some(dt) = beijing(at_ms) else {
        return false;
    };
    let weekday = dt.weekday().num_days_from_monday() + 1;
    if !(1..=5).contains(&weekday) {
        return false;
    }
    let date = dt.format("%Y-%m-%d").to_string();
    if HOLIDAYS.contains(&date.as_str()) {
        return false;
    }
    let hour = dt.hour();
    (9..12).contains(&hour) || (14..18).contains(&hour)
}

/// CNY for one usage sample. Unknown models use flash rates (`estimated`).
pub fn price_usage(buckets: UsageBuckets, model: &str, at_ms: f64) -> (f64, bool) {
    let (off, known) = rates_for(model);
    let factor = if is_peak_at(at_ms) {
        PEAK_MULTIPLIER
    } else {
        1.0
    };
    let cost = (buckets.cache_hit / UNIT) * off.cache_hit * factor
        + (buckets.cache_miss / UNIT) * off.cache_miss * factor
        + (buckets.cache_write / UNIT) * off.cache_write * factor
        + (buckets.output / UNIT) * off.output * factor;
    let cost = if cost.is_finite() { cost } else { 0.0 };
    (js::round(cost * 1_000_000.0) / 1_000_000.0, !known)
}

/// 粗略 token 估算，只在 provider 不返回 `usage` 时兜底。
///
/// 口径与宿主 `metrics::approx_tokens` 一致：CJK 按 1 token/字，ASCII 按
/// 4 字符/token。这里不复用宿主那份是因为 `surf` 不依赖 `model`；两处都是
/// 粗糙的**兜底**，不是计费真值，偏差只影响预算闸的保守程度。
pub fn estimate_tokens(text: &str) -> f64 {
    let mut wide = 0_u64;
    let mut narrow = 0_u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            narrow += 1;
        } else {
            wide += 1;
        }
    }
    (wide + narrow.div_ceil(4)) as f64
}

/// Provider name recorded next to the model on a ledger line.
pub fn provider_for(model: &str) -> &'static str {
    if model.to_ascii_lowercase().contains("deepseek") {
        "deepseek-official"
    } else {
        "openai-compatible"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_estimate_is_cjk_aware() {
        assert_eq!(estimate_tokens("你好世界"), 4.0);
        assert_eq!(estimate_tokens("abcd"), 1.0);
        assert_eq!(estimate_tokens("你好abcd"), 3.0);
        assert_eq!(estimate_tokens(""), 0.0);
    }

    #[test]
    fn sunday_flash_is_off_peak() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-01T15:00:00+08:00")
            .unwrap()
            .timestamp_millis() as f64;
        assert!(!is_peak_at(at));
        let buckets = UsageBuckets::from_provider(1_000.0, 500.0, 0.0);
        let (cost, estimated) = price_usage(buckets, "deepseek-flash", at);
        assert!(!estimated);
        assert!((cost - 0.003).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn weekday_morning_is_peak() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-02T10:00:00+08:00")
            .unwrap()
            .timestamp_millis() as f64;
        assert!(is_peak_at(at));
    }
}
