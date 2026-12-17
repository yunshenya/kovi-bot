// SPDX-License-Identifier: GPL-3.0-only
//! Separate estimates for a single probe, the option to continue, and trust.
use super::super::network::{Head, checksum};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Planner {
    format: String,
    domain: String,
    dataset: String,
    gain: Head<3>,
    option: Head<3>,
    trust: Head<1>,
    slope: f64,
    intercept: f64,
    threshold: f64,
    reserve: f64,
}

impl Planner {
    pub(super) fn decode(raw: &[u8], expected: &str) -> Result<Self, Box<dyn std::error::Error>> {
        if checksum(raw) != expected.trim() {
            return Err("invalid planning checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if model.format != "yunxi-planning/1"
            || model.domain != "synthetic"
            || model.dataset.len() != 64
            || !model
                .dataset
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || !model.gain.finite()
            || !model.option.finite()
            || !model.trust.finite()
            || !(0.0..=4.0).contains(&model.slope)
            || !(-6.0..=6.0).contains(&model.intercept)
            || !(0.5..=1.).contains(&model.threshold)
            || !(0.0..=1.0).contains(&model.reserve)
        {
            return Err("invalid planning weights".into());
        }
        Ok(model)
    }

    pub(super) fn gain(&self, x: &[f64; 32]) -> [f64; 3] {
        self.gain.eval(x)
    }

    pub(super) fn option(&self, x: &[f64; 32], prices: [u16; 3]) -> [f64; 3] {
        // At the root all three acquisition flags are zero. Only at this
        // point may they be replaced with the three prices in reward units.
        assert_eq!(x[..3], [0.; 3], "option requires empty evidence");
        let mut input = *x;
        input[..3].copy_from_slice(&prices.map(|p| f64::from(p) / 100.));
        self.option.eval(&input)
    }

    pub(super) fn trust(&self, x: &[f64; 32], posterior: [f64; 15]) -> f64 {
        let mut input = *x;
        input[17..].copy_from_slice(&posterior);
        let [logit] = self.trust.eval(&input);
        1. / (1. + (-(logit * self.slope + self.intercept)).exp())
    }

    pub(super) fn threshold(&self) -> f64 {
        self.threshold
    }

    pub(super) fn reserve(&self) -> f64 {
        self.reserve
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let layer = |n: usize| json!({"weight": vec![[0.;32];n], "bias": vec![0.;n]});
        let head = |n| json!({"hidden": layer(32), "output": layer(n)});
        json!({
            "format": "yunxi-planning/1", "domain": "synthetic", "dataset": "af".repeat(32),
            "gain": head(3), "option": head(3), "trust": head(1),
            "slope": 1.5, "intercept": -0.75, "threshold": 0.8, "reserve": 0.12
        })
    }

    fn decode(value: &Value) -> Result<Planner, Box<dyn std::error::Error>> {
        let raw = serde_json::to_vec(value)?;
        Planner::decode(&raw, &checksum(&raw))
    }

    #[test]
    fn rejects_bad_provenance_calibration_and_shapes() {
        let mut m = fixture();
        let planner = decode(&m).unwrap();
        assert_eq!((planner.threshold(), planner.reserve()), (0.8, 0.12));
        assert!(Planner::decode(&serde_json::to_vec(&m).unwrap(), "wrong").is_err());
        for (path, value) in [
            ("/format", json!("yunxi-planning/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("a".repeat(63))),
            ("/dataset", json!("F".repeat(64))),
            ("/slope", json!(-0.01)),
            ("/slope", json!(4.01)),
            ("/intercept", json!(-6.01)),
            ("/intercept", json!(6.01)),
            ("/threshold", json!(0.49)),
            ("/threshold", json!(1.01)),
            ("/reserve", json!(-0.01)),
            ("/reserve", json!(1.01)),
            ("/gain/hidden/weight/31", json!([1.])),
            ("/option/output/bias", json!([0., 0.])),
            ("/trust/output/weight", json!([])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            assert!(decode(&invalid).is_err(), "{path}");
        }
        m["extra"] = json!(true);
        assert!(decode(&m).is_err());
    }

    #[test]
    fn gain_uses_raw_evidence_and_only_option_substitutes_prices() {
        let mut m = fixture();
        for i in 0..3 {
            for head in ["gain", "option"] {
                m[head]["hidden"]["weight"][i][i] = json!(1.);
                m[head]["hidden"]["weight"][i][31] = json!(-1.);
                m[head]["output"]["weight"][i][i] = json!(2.);
            }
        }
        m["option"]["output"]["bias"] = json!([-1., 0., 1.]);
        let planner = decode(&m).unwrap();
        let mut x = [0.; 32];
        x[31] = 0.25;
        let value = |z: f64| 2. * (z - 0.25).tanh();
        assert_eq!(
            planner.option(&x, [4, 35, 125]),
            [value(0.04) - 1., value(0.35), value(1.25) + 1.]
        );
        x[1] = 1.;
        assert_eq!(planner.gain(&x), [value(0.), value(1.), value(0.)]);
    }

    #[test]
    #[should_panic(expected = "option requires empty evidence")]
    fn option_rejects_evidence_from_a_completed_experiment() {
        let mut x = [0.; 32];
        x[2] = 1.;
        decode(&fixture()).unwrap().option(&x, [0; 3]);
    }

    #[test]
    fn trust_uses_posterior_then_calibrates_the_logit() {
        let mut m = fixture();
        m["trust"]["hidden"]["weight"][31][16] = json!(1.);
        m["trust"]["hidden"]["weight"][31][17] = json!(-1.);
        m["trust"]["hidden"]["weight"][31][31] = json!(2.);
        m["trust"]["output"]["weight"][0][31] = json!(2.);
        m["trust"]["output"]["bias"][0] = json!(-0.2);
        let planner = decode(&m).unwrap();
        let mut x = [0.; 32];
        x[16] = 0.5;
        let mut p = [0.; 15];
        p[0] = 0.75;
        p[14] = 0.25;
        let logit = 2. * 0.25_f64.tanh() - 0.2;
        let expected = 1. / (1. + (0.75 - logit * 1.5).exp());
        assert!((planner.trust(&x, p) - expected).abs() < 1e-12);
        x[17..].fill(1.);
        assert!((planner.trust(&x, p) - expected).abs() < 1e-12);
    }
}
