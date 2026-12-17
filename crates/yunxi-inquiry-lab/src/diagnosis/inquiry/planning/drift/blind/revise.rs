// SPDX-License-Identifier: GPL-3.0-only
//! Predictive errors are computed after each receipt against its original forecast.
use super::super::super::super::network::{Head, checksum};
use super::{PRICES, Prices, Result, gate, speed};
use serde::{Deserialize, Serialize};
use std::array::from_fn;

type Triple = [f64; 3];

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) raw: Triple,
    pub(super) blind: Triple,
    pub(super) hard: Triple,
    #[serde(skip)]
    instant: Triple,
}

#[derive(Default)]
pub(super) struct State {
    last: Triple,
    averages: [Triple; 2],
    surprise: [f64; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    net: Box<Head<3>>,
    pub(super) emission: [[f64; 12]; 3],
    temperature: f64,
    costly: [u16; 2],
    standard: [u16; 2],
}

pub(super) fn softmax(logits: Triple, temperature: f64) -> Triple {
    let peak = logits[gate::argmax(logits)];
    gate::normalize(logits.map(|v| ((v - peak) / temperature).exp()))
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revise/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/revise/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid revision checksum".into());
        }
        let m: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/switch/model.sha256"
        ));
        if m.format != "yunxi-revise/1"
            || m.domain != "synthetic"
            || m.source != source.trim()
            || m.dataset.len() != 64
            || !m.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !m.net.finite()
            || !m.emission.iter().all(|row| {
                row.iter().all(|&v| v > 0. && v < 1.)
                    && (row.iter().sum::<f64>() - 1.).abs() < 1e-10
            })
            || ![0.8, 0.85, 0.9, 0.95, 1., 1.05, 1.1, 1.15, 1.2, 1.3].contains(&m.temperature)
            || !m
                .costly
                .iter()
                .chain(&m.standard)
                .all(|v| [55, 70, 85, 95, 100, 105, 115, 130, 150].contains(v))
        {
            return Err("invalid revision model".into());
        }
        Ok(m)
    }

    pub(super) fn initial(&self) -> State {
        State::default()
    }

    pub(super) fn predict(
        &self,
        state: &State,
        tempo: speed::Forecast,
        horizon: speed::Forecast,
        prior: gate::Forecast,
    ) -> Forecast {
        let mut x = [0.; 32];
        x[..21].copy_from_slice(
            [
                tempo.p,
                horizon.p,
                prior.instant,
                prior.future,
                prior.p,
                horizon.mode,
                tempo.mode,
            ]
            .as_flattened(),
        );
        let logits = |features: &[f64; 32]| {
            let delta = self.net.eval(features);
            from_fn(|i| prior.instant[i].ln() + delta[i])
        };
        // Keep both controls on the same upstream forecasts and fitted weights.
        let blind = softmax(logits(&x), self.temperature);
        x[21..24].copy_from_slice(&state.last);
        x[24..30].copy_from_slice(state.averages.as_flattened());
        x[30..].copy_from_slice(&state.surprise);
        let scores = logits(&x);
        let p = softmax(scores, self.temperature);
        Forecast {
            p,
            raw: softmax(scores, 1.),
            blind,
            hard: gate::prefer(p, gate::argmax(prior.p)),
            instant: prior.instant,
        }
    }

    pub(super) fn advance(&self, state: &mut State, forecast: Forecast, symbol: usize) {
        assert!(symbol < 12, "bad revision receipt");
        let evidence = self.emission.map(|row| row[symbol]);
        let mass = evidence
            .iter()
            .zip(forecast.instant)
            .map(|(e, p)| e * p)
            .sum::<f64>();
        state.last = evidence.map(|v| (v / mass).ln());
        let surprise = -mass.ln();
        for (i, rate) in [0.4, 0.08].into_iter().enumerate() {
            for (avg, v) in state.averages[i].iter_mut().zip(state.last) {
                *avg += rate * (v - *avg);
            }
            state.surprise[i] += rate * (surprise - state.surprise[i]);
        }
    }

    pub(super) fn raw_percent(&self, f: Forecast, prices: Prices) -> u16 {
        self.percent_for(f.raw, prices)
    }

    pub(super) fn percent(&self, f: Forecast, prices: Prices) -> u16 {
        self.percent_for(f.p, prices)
    }

    pub(super) fn percent_for(&self, p: Triple, prices: Prices) -> u16 {
        let pair = if prices == PRICES[0] {
            self.standard
        } else {
            self.costly
        };
        pair[usize::from(p[gate::argmax(p)] >= 0.8)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/switch/model.sha256"
        ));
        let identity: [[f64; 32]; 32] = from_fn(|i| from_fn(|j| f64::from(i == j)));
        let weight: [[f64; 32]; 3] =
            from_fn(|i| from_fn(|j| (f64::from(((i * 13 + j * 7) % 37) as u8) - 18.) / 25.));
        let emission: [[f64; 12]; 3] = from_fn(|i| from_fn(|j| if i == j { 0.45 } else { 0.05 }));
        json!({
            "format": "yunxi-revise/1", "domain": "synthetic",
            "dataset": "ab".repeat(32), "source": source.trim(),
            "net": {
                "hidden": {"weight":identity,"bias":vec![0.;32]},
                "output": {"weight":weight,"bias":vec![0.;3]}
            },
            "emission": emission, "temperature": 1.15,
            "standard": [85, 95], "costly": [70, 115],
        })
    }

    fn decode(value: &Value) -> Result<Model> {
        let raw = serde_json::to_vec(value)?;
        Model::decode(&raw, &checksum(&raw))
    }

    #[test]
    fn requires_linked_weights_positive_distributions_and_fitted_calibration() {
        let m = fixture();
        assert!(decode(&m).is_ok());
        assert!(Model::decode(&serde_json::to_vec(&m).unwrap(), "wrong").is_err());
        for (key, bad) in [
            ("/format", json!("yunxi-revise/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("a".repeat(63))),
            ("/dataset", json!("z".repeat(64))),
            ("/source", json!("a".repeat(64))),
            ("/temperature", json!(1.12)),
            ("/standard/1", json!(96)),
            ("/costly/0", json!(90)),
            ("/emission/2/3", json!(0.07)),
            ("/net/output/bias", json!(vec![0.; 4])),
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
    fn calibrated_confidence_selects_each_quote_at_the_inclusive_boundary() {
        let m = decode(&fixture()).unwrap();
        let quote = |p, raw, prices| {
            let other = [0.9, 0.05, 0.05];
            let f = Forecast {
                p,
                raw,
                blind: other,
                hard: other,
                instant: other,
            };
            (m.percent(f, prices), m.raw_percent(f, prices))
        };
        let below = [0.11, 0.79, 0.1];
        let boundary = [0.1, 0.1, 0.8];
        for (prices, low, high) in [(PRICES[0], 85, 95), (PRICES[2], 70, 115)] {
            assert_eq!(quote(below, boundary, prices), (low, high));
            assert_eq!(quote(boundary, below, prices), (high, low));
        }
    }

    #[test]
    fn predictive_errors_match_directly_weighted_receipts_and_all_controls() {
        let m = decode(&fixture()).unwrap();
        let mut state = m.initial();
        let input = |p, mode| speed::Forecast {
            p,
            mode,
            fixed: [1. / 3.; 3],
            rate: 0.6,
        };
        let tempo = input([0.31, 0.27, 0.42], [0.58, 0.31, 0.11]);
        let horizon = input([0.51, 0.28, 0.21], [0.5, 0.22, 0.28]);
        let gate = gate::Gate::load().unwrap();
        let mut prior = gate.predict(&gate.initial(), tempo, horizon);
        prior.p = [0.19, 0.7, 0.11];
        prior.future = [0.17, 0.49, 0.34];
        prior.instant = [0.2, 0.45, 0.35];
        let first = m.predict(&state, tempo, horizon, prior);
        assert_eq!(first.p, first.blind);
        for symbol in [0, 11, 2, 1, 1] {
            let f = m.predict(&state, tempo, horizon, prior);
            m.advance(&mut state, f, symbol);
            prior.instant.rotate_left(1);
        }
        let f = m.predict(&state, tempo, horizon, prior);
        // Reference uses sum(rate * (1-rate)^lag * log(e/m)) for history
        // and (instant * exp(delta))^(1/temperature) before normalization.
        let check = |v: Triple, w: Triple| {
            for (a, b) in v.into_iter().zip(w) {
                assert!((a - b).abs() < 1e-12);
            }
        };
        check(
            f.raw,
            [0.17849442994417905, 0.09038197059565581, 0.7311235994601651],
        );
        check(
            f.p,
            [0.20156004372399206, 0.11153486622303331, 0.6869050900529746],
        );
        check(
            f.blind,
            [0.29581750440136056, 0.3624941684404495, 0.34168832715819003],
        );
        check(
            f.hard,
            [0.12634060778702197, 0.4430978336526402, 0.4305615585603379],
        );
        assert_eq!(
            serde_json::to_value(f).unwrap(),
            json!({"p":f.p, "raw":f.raw,"blind":f.blind,"hard":f.hard})
        );
    }
}
