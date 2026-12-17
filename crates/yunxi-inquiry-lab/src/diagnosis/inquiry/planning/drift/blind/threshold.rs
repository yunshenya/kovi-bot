// SPDX-License-Identifier: GPL-3.0-only
//! The learned hurdle changes the choice of evidence, never the billed price.
use super::super::super::super::network::checksum;
use super::{Budget, PRICES, Prices, Result, budget::Terms, plastic::Plastic};
use crate::inference::Linear;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Correction {
    hidden: Linear<7, 12>,
    output: Linear<12, 3>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    scale: u16,
    repeat: u16,
}

impl Schedule {
    fn valid(&self) -> bool {
        matches!(self.scale, 0 | 25 | 50 | 75 | 100 | 125 | 150 | 175 | 200)
            && matches!(self.repeat, 0 | 10 | 20 | 35)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Calibration {
    format: String,
    domain: String,
    source: String,
    dataset: String,
    pub(super) plastic: Plastic,
    correction: Correction,
    budget: Budget,
    costly: Schedule,
    standard: Schedule,
}

impl Calibration {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/balance/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/balance/model.sha256"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/blind/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str, source: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid balance checksum".into());
        }
        let m: Self = serde_json::from_slice(raw)?;
        let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if m.format != "yunxi-balance/1"
            || m.domain != "synthetic"
            || !hash(&m.source)
            || m.source != source.trim()
            || !hash(&m.dataset)
            || !m.plastic.valid()
            || !m.correction.hidden.finite()
            || !m.correction.output.finite()
            || !m.budget.valid()
            || !m.costly.valid()
            || !m.standard.valid()
        {
            return Err("invalid balance calibration".into());
        }
        Ok(m)
    }

    pub(super) fn terms(
        &self,
        p: [f64; 3],
        prices: Prices,
        left: u32,
        cash: u16,
        recent: [bool; 3],
    ) -> Terms {
        let schedule = if prices == PRICES[0] {
            &self.standard
        } else {
            &self.costly
        };
        let certainty = p.iter().map(|v| v * v).sum::<f64>();
        let [a, b, c] = prices.map(|v| f64::from(v) / 100.);
        let input = [p[0], p[1], p[2], 1. - certainty, a, b, c];
        let hidden = self.correction.hidden.eval(&input).map(f64::tanh);
        let fee = self.correction.output.eval(&hidden);
        let repeat = (f64::from(schedule.repeat) * certainty).round() as u16;
        let surcharge = std::array::from_fn(|i| {
            let correction = (fee[i].clamp(0., 1.) * 100.).round() as u16;
            correction + if recent[i] { repeat } else { 0 }
        });
        let rate = self.budget.premium(prices, left, cash);
        let premium = (u32::from(rate) * u32::from(schedule.scale) / 100) as u16;
        Terms { premium, surcharge }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn model_requires_the_trained_filter_prices_and_source_network() {
        let base: Value = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/balance/model.json"
        )))
        .unwrap();
        let source = base["source"].as_str().unwrap();
        let decode = |v: &Value, expected: &str| {
            let bytes = serde_json::to_vec(v).unwrap();
            Calibration::decode(&bytes, &checksum(&bytes), expected)
        };
        assert!(decode(&base, source).is_ok());
        assert!(decode(&base, &"3".repeat(64)).is_err());
        let bytes = serde_json::to_vec(&base).unwrap();
        assert!(Calibration::decode(&bytes, "bad", source).is_err());
        let mut invalid = base.clone();
        invalid["source"] = json!("bad");
        assert!(decode(&invalid, "bad").is_err());
        for (key, bad) in [
            ("/format", json!("yunxi-balance/2")),
            ("/domain", json!("real")),
            ("/dataset", json!("g".repeat(64))),
            ("/plastic/hazard", json!(0.22)),
            ("/budget/events", json!(95 * 180)),
            ("/costly/scale", json!(126)),
            ("/standard/repeat", json!(4)),
        ] {
            let mut value = base.clone();
            *value.pointer_mut(key).unwrap() = bad;
            assert!(decode(&value, source).is_err(), "{key}");
        }
    }

    #[test]
    fn uncertainty_quote_and_liquidity_change_different_parts_of_the_hurdle() {
        // Reference values from the independent scalar evaluation of the frozen head.
        let m = Calibration::load().unwrap();
        let p = [0.4, 0.5, 0.1];
        let repeated = [true, false, true];
        let high = |p, left, cash| m.terms(p, PRICES[2], left, cash, repeated);
        let base = high(p, 179, 600);
        assert_eq!(base.surcharge, [28, 0, 30]);
        assert_eq!(base.premium, 81);
        assert_eq!(high(p, 179, 1200).premium, 37);
        assert_eq!(high(p, 179, 70).premium, 125);
        assert_eq!(high(p, 0, 0).premium, 0);
        assert_eq!(high([1. / 3.; 3], 179, 600).surcharge, [17, 10, 9]);
        assert_eq!(high([0., 1., 0.], 179, 600).surcharge, [78, 0, 86]);
        assert_eq!(
            m.terms(p, PRICES[2], 179, 600, [false; 3]).surcharge,
            [20, 0, 22]
        );
        let standard = m.terms(p, PRICES[0], 179, 600, repeated);
        assert_eq!(standard.premium, 400);
        assert_eq!(standard.surcharge, [50, 0, 49]);
    }
}
