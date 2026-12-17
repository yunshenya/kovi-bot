// SPDX-License-Identifier: GPL-3.0-only
//! Select how much to revise the previous observer's prior before the next device.
use super::super::super::super::network::{Head, checksum};
use super::{Result, gate, reserve, revise, speed, trust};
use serde::{Deserialize, Serialize};
use std::array::from_fn;

type Triple = [f64; 3];

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) fast: Triple,
    risk: f64,
    blend: f64,
}

// Newest completed receipt first. Zero log ratios represent missing history.
pub(super) struct State([Triple; 5]);

impl State {
    pub(super) fn inputs(
        &self,
        trusted: trust::Forecast,
        revised: revise::Forecast,
        prior: gate::Forecast,
        horizon: speed::Forecast,
    ) -> [f64; 32] {
        let mut x = [0.; 32];
        x[..15].copy_from_slice(
            [trusted.p, revised.raw, prior.p, prior.future, horizon.mode].as_flattened(),
        );
        x[15] = trusted.temperature;
        x[16] = horizon.rate;
        x[17..].copy_from_slice(self.0.as_flattened());
        x
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    net: Box<Head<4>>,
    threshold: f64,
    temperature: f64,
    pub(super) policy: reserve::Policy,
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/pivot/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/pivot/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid pivot checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/trust/model.sha256"
        ));
        if model.format != "yunxi-pivot/1"
            || model.domain != "synthetic"
            || model.source != source.trim()
            || model.dataset.len() != 64
            || !model.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !model.net.finite()
            || !(1..=19).any(|i| model.threshold == f64::from(i) / 20.)
            || !(17..=24).any(|i| model.temperature == f64::from(i) / 20.)
            || !model.policy.valid()
        {
            return Err("invalid pivot model".into());
        }
        Ok(model)
    }

    pub(super) fn initial(&self) -> State {
        State([[0.; 3]; 5])
    }

    pub(super) fn predict(
        &self,
        state: &State,
        trusted: trust::Forecast,
        revised: revise::Forecast,
        prior: gate::Forecast,
        horizon: speed::Forecast,
    ) -> Forecast {
        let x = state.inputs(trusted, revised, prior, horizon);
        let delta = self.net.eval(&x);
        let sigmoid = |x: f64| 1. / (1. + (-x).exp());
        let risk = sigmoid(delta[3]);
        let blend = sigmoid(12. * (risk - self.threshold));
        // Apply a fraction of the log-odds correction. The full correction
        // is also scored independently, without the gate or temperature.
        let logits = |weight: f64| from_fn(|i| trusted.p[i].ln() + weight * delta[i]);
        Forecast {
            p: revise::softmax(logits(blend), self.temperature),
            fast: revise::softmax(logits(1.), 1.),
            risk,
            blend,
        }
    }

    pub(super) fn advance(&self, state: &mut State, revision: &revise::Model, symbol: usize) {
        let likelihood = revision.emission.map(|row| row[symbol]);
        let neutral = likelihood.iter().sum::<f64>() / 3.;
        state.0.rotate_right(1);
        state.0[0] = likelihood.map(|p| (p / neutral).ln());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn verifies_observer_link_policy_and_fitted_gate() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pivot/model.json"
        ));
        assert!(Model::decode(raw, "wrong").is_err());
        let mut m: Value = serde_json::from_slice(raw).unwrap();
        for (key, bad) in [
            ("/format", json!("yunxi-pivot/2")),
            ("/domain", json!("live")),
            ("/source", json!("a".repeat(64))),
            ("/dataset", json!("b".repeat(63))),
            ("/dataset", json!("z".repeat(64))),
            ("/threshold", json!(0.)),
            ("/threshold", json!(0.52)),
            ("/threshold", json!(1.)),
            ("/temperature", json!(0.8)),
            ("/temperature", json!(0.99)),
            ("/temperature", json!(1.25)),
            ("/policy/standard/scale", json!(99)),
            ("/policy/costly/table/0/1", json!(1)),
            ("/net/output/bias", json!([0., 0., 0.])),
        ] {
            let original = std::mem::replace(m.pointer_mut(key).unwrap(), bad);
            let bytes = serde_json::to_vec(&m).unwrap();
            assert!(Model::decode(&bytes, &checksum(&bytes)).is_err(), "{key}");
            *m.pointer_mut(key).unwrap() = original;
        }
        for (threshold, temp) in [(0.05, 0.85), (0.95, 1.2)] {
            m["threshold"] = json!(threshold);
            m["temperature"] = json!(temp);
            let bytes = serde_json::to_vec(&m).unwrap();
            Model::decode(&bytes, &checksum(&bytes)).unwrap();
        }
    }

    #[test]
    fn keeps_exactly_five_likelihood_ratios_newest_first() {
        let model = Model::load().unwrap();
        let revision = revise::Model::load().unwrap();
        let mut state = model.initial();
        let receipts = [0, 11, 4, 2, 9, 3, 1];
        assert_eq!(state.0, [[0.; 3]; 5]);
        for (j, &symbol) in receipts.iter().enumerate() {
            model.advance(&mut state, &revision, symbol);
            for (lag, evidence) in state.0.iter().enumerate() {
                if lag > j {
                    assert_eq!(evidence, &[0.; 3]);
                    continue;
                }
                let k = receipts[j - lag];
                let total: f64 = revision.emission.iter().map(|row| row[k]).sum();
                for (&value, row) in evidence.iter().zip(&revision.emission) {
                    assert!((value.exp() - 3. * row[k] / total).abs() < 1e-12);
                }
            }
        }
    }

    #[test]
    fn scales_only_the_selective_log_odds_correction() {
        let mut model = Model::load().unwrap();
        let identity: [[f64; 32]; 32] = from_fn(|i| from_fn(|j| f64::from(i == j)));
        let weight: [[f64; 32]; 4] =
            from_fn(|i| from_fn(|j| (f64::from(((i * 13 + j * 7) % 37) as u8) - 18.) / 25.));
        *model.net = serde_json::from_value(json!({
            "hidden": {"weight": identity, "bias": vec![0.; 32]},
            "output": {"weight": weight, "bias": vec![0.; 4]}
        }))
        .unwrap();
        model.threshold = 0.45;
        model.temperature = 1.1;
        let horizon = speed::Forecast {
            p: [0.51, 0.28, 0.21],
            mode: [0.72, 0.13, 0.15],
            fixed: [1. / 3.; 3],
            rate: 0.32,
        };
        let gate = gate::Gate::load().unwrap();
        let revision = revise::Model::load().unwrap();
        let trust = trust::Model::load(&revision).unwrap();
        let mut prior = gate.predict(&gate.initial(), horizon, horizon);
        let mut revised = revision.predict(&revision.initial(), horizon, horizon, prior);
        let mut trusted = trust.predict(&trust.initial(), revised, prior, horizon);
        prior.p = [0.22, 0.55, 0.23];
        prior.future = [0.82, 0.1, 0.08];
        revised.raw = [0.04, 0.11, 0.85];
        trusted.p = [0.21, 0.36, 0.43];
        trusted.temperature = 1.28;
        let mut state = model.initial();
        for (i, x) in state.0.as_flattened_mut().iter_mut().enumerate() {
            *x = (i as f64 - 7.) * 0.023;
        }
        let f = model.predict(&state, trusted, revised, prior, horizon);
        // Independent calculation using (prior * exp(blend * delta))^(1/T).
        let check = |v: Triple, expected: Triple| {
            for (a, b) in v.into_iter().zip(expected) {
                assert!((a - b).abs() < 1e-12);
            }
        };
        assert!((f.risk - 0.4642399272665807).abs() < 1e-12);
        assert!((f.blend - 0.542616134121078).abs() < 1e-12);
        check(
            f.p,
            [0.26526247918515006, 0.24175099543004544, 0.4929865253848046],
        );
        check(
            f.fast,
            [0.29019894338688085, 0.15264039930433662, 0.5571606573087825],
        );
    }
}
