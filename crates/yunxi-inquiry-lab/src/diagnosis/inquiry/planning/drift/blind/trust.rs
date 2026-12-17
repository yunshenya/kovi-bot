// SPDX-License-Identifier: GPL-3.0-only
//! Calibrate the current prediction using the reliability of completed forecasts.
use super::super::super::super::network::{Head, checksum};
use super::{PRICES, Prices, Result, gate, revise, speed};
use serde::{Deserialize, Serialize};
use std::array::from_fn;

type Triple = [f64; 3];
type History = [[f64; 10]; 2];

const PRIOR: History = [[0., 0., 0., 1. / 3., 1. / 3., 1. / 3., 0., 0., 0., 0.]; 2];
const SCALES: [f64; 10] = [0.85, 0.9, 0.95, 1., 1.05, 1.1, 1.15, 1.2, 1.3, 1.4];

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) cold: Triple,
    pub(super) flat: Triple,
    pub(super) temperature: f64,
    #[serde(skip)]
    raw: Triple,
}

pub(super) struct State(History);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    net: Box<Head<4>>,
    emission: [[f64; 12]; 3],
    scale: f64,
    flat: f64,
    costly: [u16; 3],
    standard: [u16; 3],
}

impl Model {
    pub(super) fn load(parent: &revise::Model) -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/trust/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/trust/model.sha256"
            )),
            &parent.emission,
        )
    }

    fn decode(raw: &[u8], digest: &str, emission: &[[f64; 12]; 3]) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid trust checksum".into());
        }
        let m: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revise/model.sha256"
        ));
        let valid = |[first, late, floor]: [u16; 3]| {
            [first, late]
                .iter()
                .all(|v| [70, 85, 95, 98, 100, 102, 105, 110, 125].contains(v))
                && matches!(floor, 0 | 100 | 105 | 110 | 125 | 150)
        };
        if m.format != "yunxi-trust/1"
            || m.domain != "synthetic"
            || m.source != source.trim()
            || m.dataset.len() != 64
            || !m.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !m.net.finite()
            || &m.emission != emission
            || !m.emission.iter().all(|row| {
                row.iter().all(|&v| v > 0. && v < 1.)
                    && (row.iter().sum::<f64>() - 1.).abs() < 1e-10
            })
            || !SCALES.contains(&m.scale)
            || !SCALES.contains(&m.flat)
            || !valid(m.costly)
            || !valid(m.standard)
        {
            return Err("invalid trust model".into());
        }
        Ok(m)
    }

    pub(super) fn initial(&self) -> State {
        State(PRIOR)
    }

    pub(super) fn predict(
        &self,
        state: &State,
        revised: revise::Forecast,
        prior: gate::Forecast,
        horizon: speed::Forecast,
    ) -> Forecast {
        let raw = revised.raw;
        let mut x = [0.; 32];
        x[..12].copy_from_slice([raw, prior.p, prior.future, horizon.mode].as_flattened());
        let mut read = |history: &History| {
            x[12..].copy_from_slice(history.as_flattened());
            let delta = self.net.eval(&x);
            let logits = from_fn(|i| raw[i].ln() + delta[i]);
            let temperature = self.scale * (0.5 * delta[3].tanh()).exp();
            (logits, temperature)
        };
        let (logits, temperature) = read(&state.0);
        // Clear both histories before computing the cold arm's own temperature.
        let (cold, cold_temperature) = read(&PRIOR);
        Forecast {
            p: revise::softmax(logits, temperature),
            cold: revise::softmax(cold, cold_temperature),
            flat: revise::softmax(logits, self.flat),
            temperature,
            raw,
        }
    }

    pub(super) fn advance(&self, state: &mut State, forecast: Forecast, symbol: usize) {
        assert!(symbol < 12, "bad trust receipt");
        let q = forecast.raw;
        let evidence = self.emission.map(|row| row[symbol]);
        let uniform = evidence.iter().sum::<f64>() / 3.;
        let mass = evidence.iter().zip(q).map(|(e, p)| e * p).sum::<f64>();
        let [a, b, c] = evidence.map(|e| (e / uniform).ln());
        let observation = [
            a,
            b,
            c,
            q[0],
            q[1],
            q[2],
            -mass.ln(),
            (mass / uniform).ln(),
            q[gate::argmax(q)],
            q.iter().map(|v| v * v).sum(),
        ];
        for (avg, rate) in state.0.iter_mut().zip([0.4, 0.06]) {
            for (v, signal) in avg.iter_mut().zip(observation) {
                *v += rate * (signal - *v);
            }
        }
    }

    pub(super) fn percent(&self, prices: Prices, limit: u16, cash: u16, left: u32) -> u16 {
        let [first, late, floor] = if prices == PRICES[0] {
            self.standard
        } else {
            self.costly
        };
        let scheduled = if left >= 90 { first } else { late };
        // Include the current device in the number of remaining opportunities.
        if u32::from(cash) * 180 < u32::from(limit) * (left + 1) {
            scheduled.max(floor)
        } else {
            scheduled
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revise/model.sha256"
        ));
        let identity: [[f64; 32]; 32] = from_fn(|i| from_fn(|j| f64::from(i == j)));
        let weight: [[f64; 32]; 4] =
            from_fn(|i| from_fn(|j| (f64::from(((i * 13 + j * 7) % 37) as u8) - 18.) / 25.));
        let emission: [[f64; 12]; 3] = from_fn(|i| from_fn(|j| if i == j { 0.45 } else { 0.05 }));
        json!({
            "format": "yunxi-trust/1", "domain": "synthetic",
            "dataset": "ab".repeat(32), "source": source.trim(),
            "net": {
                "hidden": {"weight":identity,"bias":vec![0.;32]},
                "output": {"weight":weight,"bias":vec![0.;4]}
            },
            "emission": emission, "scale": 0.95, "flat": 1.15,
            "standard": [70, 125, 100], "costly": [85, 110, 150],
        })
    }

    fn decode(value: &Value) -> Result<Model> {
        let raw = serde_json::to_vec(value)?;
        Model::decode(
            &raw,
            &checksum(&raw),
            &serde_json::from_value(value["emission"].clone())?,
        )
    }

    #[test]
    fn requires_linked_weights_positive_distributions_and_fitted_calibration() {
        let m = fixture();
        let mut parent = decode(&m).unwrap().emission;
        let raw = serde_json::to_vec(&m).unwrap();
        assert!(Model::decode(&raw, "wrong", &parent).is_err());
        parent[0].swap(0, 1);
        assert!(Model::decode(&raw, &checksum(&raw), &parent).is_err());
        for (key, bad) in [
            ("/format", json!("yunxi-trust/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("a".repeat(63))),
            ("/dataset", json!("z".repeat(64))),
            ("/source", json!("a".repeat(64))),
            ("/scale", json!(1.12)),
            ("/flat", json!(1.12)),
            ("/standard/2", json!(70)),
            ("/standard/1", json!(145)),
            ("/costly/2", json!(200)),
            ("/costly/0", json!(55)),
            ("/emission/2/3", json!(0.07)),
            ("/net/output/bias", json!(vec![0.; 3])),
            ("/net/hidden/weight/31", json!([])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(key).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{key}");
        }
        let mut invalid = m;
        invalid["emission"][0][0] = json!(0.5);
        invalid["emission"][0][1] = json!(0.);
        assert!(decode(&invalid).is_err());
    }

    #[test]
    fn pacing_includes_the_current_device_and_keeps_the_higher_reserve() {
        let m = decode(&fixture()).unwrap();
        let cost = |cash, left| m.percent(PRICES[2], 1200, cash, left);
        assert_eq!(cost(1200, 179), 85);
        assert_eq!(cost(1200, 90), 85);
        assert_eq!(cost(600, 89), 110);
        assert_eq!(cost(599, 89), 150);
        assert_eq!(cost(0, 0), 150);
        let regular = |cash, left| m.percent(PRICES[0], 600, cash, left);
        assert_eq!(regular(600, 90), 70);
        assert_eq!(regular(300, 90), 100);
        assert_eq!(regular(200, 89), 125);
    }

    #[test]
    fn forecast_matches_lag_weighted_receipts_and_independent_temperatures() {
        let m = decode(&fixture()).unwrap();
        let mut state = m.initial();
        let horizon = speed::Forecast {
            p: [0.51, 0.28, 0.21],
            mode: [0.5, 0.22, 0.28],
            fixed: [1. / 3.; 3],
            rate: 0.6,
        };
        let gate = gate::Gate::load().unwrap();
        let revision = revise::Model::load().unwrap();
        let mut prior = gate.predict(&gate.initial(), horizon, horizon);
        let mut revised = revision.predict(&revision.initial(), horizon, horizon, prior);
        prior.p = [0.19, 0.7, 0.11];
        prior.future = [0.17, 0.49, 0.34];
        revised.raw = [0.2, 0.45, 0.35];
        let first = m.predict(&state, revised, prior, horizon);
        assert_eq!(first.p, first.cold);
        for symbol in [0, 11, 2, 1, 1] {
            let f = m.predict(&state, revised, prior, horizon);
            m.advance(&mut state, f, symbol);
            revised.raw.rotate_left(1);
        }
        let f = m.predict(&state, revised, prior, horizon);
        // Reference uses direct sums of rate * (1-rate)^lag * observation
        // plus the decayed initial history. Each arm normalizes (raw * exp(delta))^(1/t).
        let check = |v: Triple, w: Triple| {
            for (a, b) in v.into_iter().zip(w) {
                assert!((a - b).abs() < 1e-12);
            }
        };
        assert!((f.temperature - 1.0271860530459724).abs() < 1e-12);
        check(
            f.p,
            [0.5997047424821218, 0.2158852543842315, 0.18441000313364678],
        );
        check(
            f.cold,
            [0.31404566254555255, 0.10692328109694858, 0.579031056357499],
        );
        check(
            f.flat,
            [0.5713437330874135, 0.22938728333661174, 0.19926898357597472],
        );
        assert_eq!(
            serde_json::to_value(f).unwrap(),
            json!({"p":f.p,"cold":f.cold,"flat":f.flat,"temperature":f.temperature})
        );
    }
}
