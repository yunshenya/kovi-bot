// SPDX-License-Identifier: GPL-3.0-only
//! Price-independent marginal gains conditioned on the current cause posterior.
use crate::{inference::Linear, policy::best};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Linear<32, O>: Deserialize<'de>")
)]
pub(super) struct Head<const O: usize> {
    hidden: Linear<32, 32>,
    output: Linear<32, O>,
}

impl<const O: usize> Head<O> {
    pub(super) fn eval(&self, x: &[f64; 32]) -> [f64; O] {
        self.output.eval(&self.hidden.eval(x).map(f64::tanh))
    }

    pub(super) fn finite(&self) -> bool {
        self.hidden.finite() && self.output.finite()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Network {
    format: String,
    domain: String,
    dataset: String,
    temperature: f64,
    threshold: f64,
    gain: Head<3>,
    cause: Head<15>,
}

pub(super) fn checksum(raw: &[u8]) -> String {
    Sha256::digest(raw)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Network {
    pub(super) fn decode(raw: &[u8], expected: &str) -> Result<Self, Box<dyn std::error::Error>> {
        if checksum(raw) != expected.trim() {
            return Err("invalid inquiry checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if model.format != "yunxi-inquiry/1"
            || model.domain != "synthetic"
            || model.dataset.len() != 64
            || !model
                .dataset
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || !(0.5..=3.).contains(&model.temperature)
            || !(0.5..=1.).contains(&model.threshold)
            || !model.gain.finite()
            || !model.cause.finite()
        {
            return Err("invalid inquiry weights".into());
        }
        Ok(model)
    }

    pub(super) fn infer(&self, x: &[f64; 32]) -> ([f64; 3], [f64; 15]) {
        // A class is a complete nonempty set of causes, including joint ones.
        let logits = self.cause.eval(x);
        let peak = logits.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let mass = logits.map(|v| ((v - peak) / self.temperature).exp());
        let sum = mass.iter().sum::<f64>();
        let posterior = mass.map(|p| p / sum);
        (self.values(*x, posterior), posterior)
    }

    fn values(&self, mut x: [f64; 32], posterior: [f64; 15]) -> [f64; 3] {
        x[17..].copy_from_slice(&posterior);
        self.gain.eval(&x)
    }

    pub(super) fn blind(&self, x: &[f64; 32]) -> [f64; 3] {
        self.values(*x, [1. / 15.; 15])
    }

    pub(super) fn decide(&self, gains: [f64; 3], prices: [u16; 3], mask: u8) -> Option<u8> {
        if mask.count_ones() >= 2 {
            return None;
        }
        // Stop first so a zero net value (or a numerical tie) never buys a probe.
        let mut net = [0.; 4];
        for i in 0..3 {
            if mask & (1 << i) == 0 {
                net[i + 1] = gains[i] - f64::from(prices[i]) / 100.;
            }
        }
        (best(&net) as u8).checked_sub(1)
    }

    pub(super) fn cause(&self, posterior: [f64; 15]) -> Option<u8> {
        let i = (1..15).fold(0, |k, i| if posterior[i] > posterior[k] { i } else { k });
        (posterior[i] >= self.threshold).then_some(i as u8 + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let layer =
            |outputs: usize| json!({"weight":vec![[0.;32];outputs], "bias":vec![0.;outputs]});
        json!({
            "format": "yunxi-inquiry/1", "domain": "synthetic", "dataset": "a0".repeat(32),
            "temperature": 2., "threshold": 0.75,
            "gain": {"hidden": layer(32), "output": layer(3)},
            "cause": {"hidden": layer(32), "output": layer(15)}
        })
    }

    fn decode(value: &Value) -> Result<Network, Box<dyn std::error::Error>> {
        let raw = serde_json::to_vec(value)?;
        Network::decode(&raw, &checksum(&raw))
    }

    #[test]
    fn rejects_bad_digest_schema_shapes_or_calibration() {
        let mut m = fixture();
        assert!(Network::decode(&serde_json::to_vec(&m).unwrap(), "wrong").is_err());
        for (path, bad) in [
            ("/format", json!("yunxi-inquiry/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("f".repeat(63))),
            ("/dataset", json!("F".repeat(64))),
            ("/temperature", json!(0.49)),
            ("/temperature", json!(3.01)),
            ("/threshold", json!(0.49)),
            ("/threshold", json!(1.01)),
            ("/gain/hidden/weight/31", json!([1.])),
            ("/cause/output/bias", json!(vec![0.; 14])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(path).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{path}");
        }
        m["gain"]["extra"] = json!(1);
        assert!(decode(&m).is_err());
    }

    #[test]
    fn cause_uses_raw_evidence_and_stable_temperature_scaling() {
        let mut m = fixture();
        m["cause"]["hidden"]["weight"][31][31] = json!(2.);
        m["cause"]["hidden"]["bias"][31] = json!(-0.5);
        m["cause"]["output"]["weight"][0][31] = json!(2.);
        m["cause"]["output"]["bias"] = json!(vec![1500.; 15]);
        m["cause"]["output"]["bias"][14] = json!(1504.);
        let model = decode(&m).unwrap();
        let mut x = [0.; 32];
        x[31] = 0.5;
        let (_, p) = model.infer(&x);
        let mut mass = [1.; 15];
        mass[0] = 0.5_f64.tanh().exp();
        mass[14] = 2_f64.exp();
        let sum = mass.iter().sum::<f64>();
        for (actual, expected) in p.into_iter().zip(mass) {
            assert!((actual - expected / sum).abs() < 1e-12);
        }
    }

    #[test]
    fn gains_preserve_prefix_and_replace_tail_with_posterior_or_uniform() {
        let mut m = fixture();
        m["cause"]["output"]["bias"][14] = json!(4.);
        for (i, j) in [16, 17, 31].into_iter().enumerate() {
            m["gain"]["hidden"]["weight"][i][j] = json!(1.);
            m["gain"]["output"]["weight"][i][i] = json!(2.);
            m["gain"]["output"]["bias"][i] = json!(-1.);
        }
        let model = decode(&m).unwrap();
        let mut x = [0.9; 32];
        x[16] = 0.25;
        let (gain, p) = model.infer(&x);
        let blind = model.blind(&x);
        let signed = |v: f64| 2. * v.tanh() - 1.;
        assert_eq!(gain, [signed(x[16]), signed(p[0]), signed(p[14])]);
        assert_eq!(blind, [signed(x[16]), signed(1. / 15.), signed(1. / 15.)]);
        assert_ne!(gain, blind);
        x[17..].fill(0.);
        assert_eq!(model.infer(&x).0, gain);
        assert_eq!(model.blind(&x), blind);
    }

    #[test]
    fn chooses_only_positive_net_unseen_probes_within_budget() {
        let model = decode(&fixture()).unwrap();
        let gains = [0.11, 0.2, 0.32];
        let prices = [1, 10, 11];
        assert_eq!(model.decide(gains, prices, 0), Some(2));
        assert_eq!(model.decide(gains, prices, 4), Some(0));
        assert_eq!(model.decide(gains, [5, 2, 35], 0), Some(1));
        assert_eq!(model.decide(gains, [11, 20, 32], 0), None);
        assert_eq!(model.decide([1e-13, -1., 0.], [0; 3], 0), None);
        assert_eq!(model.decide(gains, [0; 3], 3), None);
        assert_eq!(model.decide(gains, [0, 21, 33], 1), None);
    }

    #[test]
    fn unknown_below_threshold_and_joint_mask_at_threshold() {
        let model = decode(&fixture()).unwrap();
        let mut p = [0.; 15];
        p[0] = 0.26;
        p[14] = 0.74;
        assert_eq!(model.cause(p), None);
        p[0] = 0.25;
        p[14] = 0.75;
        assert_eq!(model.cause(p), Some(15));
        p.swap(0, 14);
        assert_eq!(model.cause(p), Some(1));
    }
}
