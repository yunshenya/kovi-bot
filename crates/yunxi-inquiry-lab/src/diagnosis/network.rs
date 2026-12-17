// SPDX-License-Identifier: GPL-3.0-only
//! Independent cause probabilities and two estimates of intervention value.
use super::super::inference::Linear;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::array::from_fn;

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Linear<32, O>: Deserialize<'de>")
)]
struct Head<const O: usize> {
    hidden: Linear<20, 32>,
    output: Linear<32, O>,
}

impl<const O: usize> Head<O> {
    fn eval(&self, x: &[f64; 20]) -> [f64; O] {
        self.output.eval(&self.hidden.eval(x).map(f64::tanh))
    }

    fn finite(&self) -> bool {
        self.hidden.finite() && self.output.finite()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Network {
    format: String,
    domain: String,
    dataset: String,
    #[serde(rename = "seed")]
    _seed: u32,
    diagnosis: Head<4>,
    direct: Head<5>,
    policy: Linear<4, 5>,
    temperature: [f64; 4],
    thresholds: [f64; 4],
    constant: u8,
}

fn checksum(raw: &[u8]) -> String {
    Sha256::digest(raw)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Network {
    pub(super) fn load() -> Result<Self, Box<dyn std::error::Error>> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/diagnosis/v1/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/diagnosis/v1/model.sha256"
            )),
        )
    }

    pub(super) fn retry() -> Result<Self, Box<dyn std::error::Error>> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/diagnosis/v1/retry.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/diagnosis/v1/retry.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], expected: &str) -> Result<Self, Box<dyn std::error::Error>> {
        if checksum(raw) != expected.trim() {
            return Err("invalid diagnosis checksum".into());
        }
        let m: Self = serde_json::from_slice(raw)?;
        if m.format != "yunxi-diagnosis/1"
            || m.domain != "synthetic"
            || m.dataset.len() != 64
            || !m
                .dataset
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || m.constant >= 5
            || !m.temperature.iter().all(|t| (0.5..=3.).contains(t))
            || !m.thresholds.iter().all(|t| (0.05..=0.95).contains(t))
            || !m.diagnosis.finite()
            || !m.direct.finite()
            || !m.policy.finite()
        {
            return Err("invalid diagnosis weights".into());
        }
        Ok(m)
    }

    pub(super) fn infer(&self, x: &[f64; 20]) -> ([f64; 4], [f64; 5]) {
        let logits = self.diagnosis.eval(x);
        // Causes can overlap. Only the diagnostic head is probabilistic.
        let p = from_fn(|i| 1. / (1. + (-logits[i] / self.temperature[i]).exp()));
        (p, self.direct.eval(x))
    }

    pub(super) fn values(&self, p: [f64; 4]) -> [f64; 5] {
        self.policy.eval(&p)
    }

    pub(super) fn mask(&self, p: [f64; 4]) -> u8 {
        p.into_iter().enumerate().fold(0, |mask, (i, x)| {
            mask | (u8::from(x >= self.thresholds[i]) << i)
        })
    }

    pub(super) fn constant(&self) -> u8 {
        self.constant
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let layer = |inputs: usize, outputs: usize| {
            json!({
                "weight": vec![vec![0.; inputs]; outputs],
                "bias": vec![0.; outputs],
            })
        };
        json!({
            "format": "yunxi-diagnosis/1", "domain": "synthetic",
            "dataset": "a1".repeat(32), "seed": 17,
            "diagnosis": {"hidden": layer(20, 32), "output": layer(32, 4)},
            "direct": {"hidden": layer(20, 32), "output": layer(32, 5)},
            "policy": layer(4, 5),
            "temperature": [0.5, 1., 2., 3.],
            "thresholds": [0.05, 0.25, 0.75, 0.95],
            "constant": 4
        })
    }

    fn decode(m: &Value) -> Result<Network, Box<dyn std::error::Error>> {
        let bytes = serde_json::to_vec(m)?;
        Network::decode(&bytes, &checksum(&bytes))
    }

    #[test]
    fn rejects_mixed_weights_or_invalid_calibration() {
        let original = fixture();
        assert!(Network::decode(&serde_json::to_vec(&original).unwrap(), "wrong").is_err());
        for (path, bad) in [
            ("/format", json!("yunxi-diagnosis/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("a".repeat(63))),
            ("/dataset", json!("A".repeat(64))),
            ("/seed", json!(-1)),
            ("/constant", json!(5)),
            ("/temperature/1", json!(0.49)),
            ("/temperature/3", json!(3.01)),
            ("/thresholds/0", json!(0.04)),
            ("/thresholds/2", json!(0.96)),
            ("/diagnosis/hidden/weight/31", json!([])),
            ("/direct/output/bias", json!(vec![0.; 4])),
            ("/policy/weight/4", json!(vec![0.; 5])),
        ] {
            let mut changed = original.clone();
            *changed.pointer_mut(path).unwrap() = bad;
            assert!(decode(&changed).is_err(), "{path}");
        }
        let mut extra = original;
        extra["diagnosis"]["unknown"] = json!(0);
        assert!(decode(&extra).is_err());
    }

    #[test]
    fn calibrated_causes_and_signed_values_keep_distinct_scales() {
        let mut m = fixture();
        m["diagnosis"]["hidden"]["weight"][31][19] = json!(2.);
        m["diagnosis"]["hidden"]["bias"][31] = json!(-0.5);
        m["diagnosis"]["output"]["weight"][0][31] = json!(1.);
        m["diagnosis"]["output"]["bias"] = json!([0., 0., -2., 3.]);
        m["direct"]["hidden"]["weight"][0][0] = json!(-1.);
        m["direct"]["output"]["weight"][4][0] = json!(2.);
        m["direct"]["output"]["bias"] = json!([2., 1., 0., -1., -2.]);
        m["policy"]["weight"][3] = json!([1., 0., -2., 0.]);
        m["policy"]["bias"][3] = json!(-1.);
        let net = decode(&m).unwrap();
        let mut x = [0.; 20];
        x[19] = 0.5;
        x[0] = 1.;
        let (p, direct) = net.infer(&x);
        let sigmoid = |z: f64| z.exp() / (1. + z.exp());
        let expected = [sigmoid(2. * 0.5_f64.tanh()), 0.5, sigmoid(-1.), sigmoid(1.)];
        for (a, b) in p.into_iter().zip(expected) {
            assert!((a - b).abs() < 1e-12);
        }
        assert_eq!(direct[..4], [2., 1., 0., -1.]);
        assert!((direct[4] + 2. + 2. * 1_f64.tanh()).abs() < 1e-12);
        assert!((net.values(p)[3] - (expected[0] - 2. * expected[2] - 1.)).abs() < 1e-12);
    }

    #[test]
    fn mask_accepts_coexisting_causes_including_threshold_ties() {
        let net = decode(&fixture()).unwrap();
        assert_eq!(net.constant(), 4);
        assert_eq!(net.mask([0.; 4]), 0);
        assert_eq!(net.mask([0.05, 0.25, 0.75, 0.95]), 15);
        assert_eq!(net.mask([0.05, 0.2, 0.8, 0.9]), 0b0101);
        assert_eq!(net.mask([0., 0.25, 0.74, 0.95]), 0b1010);
    }
}
