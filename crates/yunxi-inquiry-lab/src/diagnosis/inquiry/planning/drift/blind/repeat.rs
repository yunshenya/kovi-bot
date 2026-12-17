// SPDX-License-Identifier: GPL-3.0-only
//! Recent purchases are indexed by observable failure bits within one wallet.
use super::super::super::super::network::checksum;
use serde::Deserialize;

#[derive(Clone, Copy, Default)]
pub(super) struct Purchases {
    last: [[Option<u32>; 3]; 8],
}

impl Purchases {
    fn signature(features: &[f64; 32]) -> usize {
        features[3..6]
            .iter()
            .fold(0, |bits, &v| 2 * bits + usize::from(v == 1.))
    }

    pub(super) fn recent(&self, tick: u32, features: &[f64; 32]) -> [bool; 3] {
        self.last[Self::signature(features)]
            .map(|last| matches!(last.and_then(|t| tick.checked_sub(t)), Some(1..=5)))
    }

    pub(super) fn record(&mut self, tick: u32, features: &[f64; 32], path: &[u8]) {
        let last = &mut self.last[Self::signature(features)];
        for &channel in path {
            last[usize::from(channel)] = Some(tick);
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    format: String,
    model: String,
    dataset: String,
    pub(super) scale: u16,
    pub(super) fee: u16,
}

impl Rule {
    pub(super) fn load() -> super::Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/blind/repeat.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/blind/repeat.sha256"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/blind/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str, network: &str) -> super::Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid repeat checksum".into());
        }
        let rule: Self = serde_json::from_slice(raw)?;
        let sha256 = |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit());
        if rule.format != "yunxi-repeat/1"
            || !sha256(&rule.model)
            || rule.model != network.trim()
            || !sha256(&rule.dataset)
            || !matches!(rule.scale, 0 | 25 | 50 | 75 | 100)
            || !matches!(rule.fee, 0 | 5 | 10 | 20 | 35 | 50 | 75 | 100 | 150)
        {
            return Err("invalid repeat calibration".into());
        }
        Ok(rule)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn matches_only_the_same_three_bits_and_wallet() {
        let blank = [0.; 32];
        let a = Purchases::default();
        let mut b = a;
        b.record(0, &blank, &[2, 0]);
        assert_eq!(a.recent(1, &blank), [false; 3]);
        for i in 0..32 {
            let mut x = blank;
            x[i] = 1.;
            if (3..6).contains(&i) {
                assert_eq!(b.recent(1, &x), [false; 3]);
            } else {
                assert_eq!(b.recent(1, &x), [true, false, true]);
            }
        }
        let keys: [[f64; 32]; 8] = std::array::from_fn(|k| {
            let mut x = blank;
            for (j, bit) in x[3..6].iter_mut().enumerate() {
                *bit = ((k >> j) & 1) as f64;
            }
            x
        });
        for x in &keys {
            let mut wallet = a;
            wallet.record(7, x, &[1]);
            for y in &keys {
                assert_eq!(wallet.recent(9, y), [false, x == y, false]);
            }
        }
        let mut other = blank;
        other[3..6].fill(1.);
        b.record(1, &other, &[1]);
        assert_eq!(b.recent(2, &blank), [true, false, true]);
        assert_eq!(b.recent(2, &other), [false, true, false]);
    }

    #[test]
    fn uses_the_last_paid_tick_for_each_channel_with_inclusive_expiry() {
        let x = [0.; 32];
        let mut p = Purchases::default();
        p.record(0, &x, &[1, 2]);
        assert_eq!(p.recent(0, &x), [false; 3]);
        assert_eq!(p.recent(1, &x), [false, true, true]);
        p.record(3, &x, &[2]);
        p.record(4, &x, &[]);
        assert_eq!(p.recent(5, &x), [false, true, true]);
        assert_eq!(p.recent(6, &x), [false, false, true]);
        assert_eq!(p.recent(8, &x), [false, false, true]);
        assert_eq!(p.recent(9, &x), [false; 3]);
        assert_eq!(p.recent(2, &x), [false, true, false]);
    }

    #[test]
    fn calibration_requires_the_frozen_model_and_the_exact_search_grid() {
        Rule::load().unwrap();
        let model = "a".repeat(64);
        let fixture = json!({"format":"yunxi-repeat/1","model":model,
            "dataset":"b".repeat(64),"scale":25,"fee":35});
        let decode = |v: &Value, network: &str| {
            let raw = serde_json::to_vec(v).unwrap();
            Rule::decode(&raw, &checksum(&raw), network)
        };
        for scale in [0, 25, 50, 75, 100] {
            for fee in [0, 5, 10, 20, 35, 50, 75, 100, 150] {
                let mut v = fixture.clone();
                v["scale"] = json!(scale);
                v["fee"] = json!(fee);
                let rule = decode(&v, &model).unwrap();
                assert_eq!((rule.scale, rule.fee), (scale, fee));
            }
        }
        let raw = serde_json::to_vec(&fixture).unwrap();
        assert!(Rule::decode(&raw, &model, &model).is_err());
        assert!(decode(&fixture, &"c".repeat(64)).is_err());
        for (key, bad) in [
            ("format", json!("yunxi-repeat/2")),
            ("dataset", json!("a".repeat(63))),
            ("dataset", json!("x".repeat(64))),
            ("scale", json!(10)),
            ("fee", json!(25)),
            ("extra", json!(0)),
        ] {
            let mut v = fixture.clone();
            v[key] = bad;
            assert!(decode(&v, &model).is_err(), "{key}");
        }
        let mut v = fixture;
        v["model"] = json!("invalid");
        assert!(decode(&v, "invalid").is_err());
    }
}
