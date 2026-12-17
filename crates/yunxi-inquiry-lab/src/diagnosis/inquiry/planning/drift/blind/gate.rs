// SPDX-License-Identifier: GPL-3.0-only
//! Infer switches before the next device from completed receipts only.
use super::super::super::super::network::{Head, checksum};
use super::{Result, speed};
use serde::{Deserialize, Serialize};
use std::array::from_fn;

type Triple = [f64; 3];

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) instant: Triple,
    pub(super) confirm: Triple,
    pub(super) future: Triple,
    #[serde(skip)]
    horizon: Triple,
}

pub(super) struct State {
    last: Option<(usize, Forecast)>,
    history: [Triple; 2],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Gate {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    net: Box<Head<6>>,
    threshold: f64,
    weight: f64,
    bias: f64,
}

impl Gate {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/switch/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/switch/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid switch checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/horizon/model.sha256"
        ));
        if model.format != "yunxi-switch/1"
            || model.domain != "synthetic"
            || model.source != source.trim()
            || model.dataset.len() != 64
            || !model.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !model.net.finite()
            || ![0.03, 0.06, 0.1, 0.14, 0.2, 0.28, 0.36, 0.45].contains(&model.threshold)
            || ![0., 0.25, 0.5, 0.75].contains(&model.weight)
            || ![0., 0.5, 1.].contains(&model.bias)
        {
            return Err("invalid switch model".into());
        }
        Ok(model)
    }

    pub(super) fn initial(&self) -> State {
        State {
            last: None,
            history: [[1. / 3.; 3]; 2],
        }
    }

    pub(super) fn predict(
        &self,
        state: &State,
        tempo: speed::Forecast,
        horizon: speed::Forecast,
    ) -> Forecast {
        let mut x = [0.; 32];
        x[..3].copy_from_slice(&tempo.p);
        x[3..6].copy_from_slice(&horizon.p);
        x[6..9].copy_from_slice(&horizon.mode);
        x[9..12].copy_from_slice(&tempo.mode);
        x[12] = horizon.rate;
        x[13] = 1. - horizon.p.iter().map(|v| v * v).sum::<f64>();
        if let Some((symbol, _)) = state.last {
            x[14 + symbol] = 1.;
        }
        x[26..].copy_from_slice(state.history.as_flattened());

        let logits = self.net.eval(&x);
        let posterior = |start: usize| {
            let v: Triple = from_fn(|i| tempo.p[i].ln() + logits[start + i]);
            let peak = v[argmax(v)];
            normalize(v.map(|a| (a - peak).exp()))
        };
        let instant = posterior(0);
        let future = posterior(3);
        let q = from_fn(|i| (1. - self.weight) * instant[i] + self.weight * future[i]);
        let now = argmax(instant);
        let active = state.last.map_or(now, |(_, f)| argmax(f.p));
        let winner = self.choose(active, q, horizon.mode[1]);

        // The control changes its mind only after the same estimate twice.
        let confirmed = match state.last {
            Some((_, f)) if argmax(f.instant) != now => argmax(f.confirm),
            _ => now,
        };
        Forecast {
            p: prefer(instant, winner),
            instant,
            confirm: prefer(instant, confirmed),
            future,
            horizon: horizon.p,
        }
    }

    fn choose(&self, active: usize, q: Triple, jump: f64) -> usize {
        let challenger = argmax(q);
        let margin = self.threshold * (1. - self.bias * jump);
        if challenger != active && q[challenger] - q[active] > margin {
            challenger
        } else {
            active
        }
    }

    pub(super) fn advance(&self, state: &mut State, forecast: Forecast, symbol: usize) {
        assert!(symbol < 12, "bad switch receipt");
        for (average, rate) in state.history.iter_mut().zip([0.4, 0.1]) {
            for (v, p) in average.iter_mut().zip(forecast.horizon) {
                *v += rate * (p - *v);
            }
        }
        state.last = Some((symbol, forecast));
    }
}

pub(super) fn argmax(v: Triple) -> usize {
    (1..3).fold(0, |a, b| if v[b] > v[a] { b } else { a })
}

pub(super) fn normalize(v: Triple) -> Triple {
    let sum = v.iter().sum::<f64>();
    v.map(|x| x / sum)
}

// Both controls preserve the instantaneous odds between non-selected regimes.
pub(super) fn prefer(mut instant: Triple, target: usize) -> Triple {
    let top = argmax(instant);
    if target == top {
        return instant;
    }
    instant[target] = instant[top] + 0.02;
    normalize(instant)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/horizon/model.sha256"
        ));
        let identity: [[f64; 32]; 32] = from_fn(|i| from_fn(|j| f64::from(i == j)));
        let weight: [[f64; 32]; 6] =
            from_fn(|i| from_fn(|j| (f64::from(((i * 11 + j * 3) % 17) as u8) - 8.) / 13.));
        json!({
            "format": "yunxi-switch/1",
            "domain": "synthetic",
            "dataset": "ab".repeat(32),
            "source": source.trim(),
            "net": {
                "hidden": {"weight":identity,"bias":vec![0.;32]},
                "output": {"weight":weight,"bias":vec![0.;6]}
            },
            "threshold": 0.28, "weight": 0.5, "bias": 0.5,
        })
    }

    fn decode(value: &Value) -> Result<Gate> {
        let raw = serde_json::to_vec(value)?;
        Gate::decode(&raw, &checksum(&raw))
    }

    #[test]
    fn requires_linked_weights_and_fitted_settings() {
        let m = fixture();
        assert!(decode(&m).is_ok());
        assert!(Gate::decode(&serde_json::to_vec(&m).unwrap(), "wrong").is_err());
        for (key, bad) in [
            ("/format", json!("yunxi-switch/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("a".repeat(63))),
            ("/dataset", json!("z".repeat(64))),
            ("/source", json!("a".repeat(64))),
            ("/threshold", json!(0.)),
            ("/weight", json!(0.6)),
            ("/bias", json!(0.7)),
            ("/net/output/bias", json!(vec![0.; 3])),
            ("/net/hidden/weight/31", json!([])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(key).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{key}");
        }
        let mut extra = m;
        extra["unused"] = json!(1.);
        assert!(decode(&extra).is_err());
    }

    #[test]
    fn requires_strict_margin_and_breaks_ties_by_index() {
        let mut model = decode(&fixture()).unwrap();
        model.threshold = 0.2;
        assert_eq!(argmax([0.2, 0.4, 0.4]), 1);
        assert_eq!(model.choose(0, [0.3, 0.5, 0.2], 0.), 0);
        assert_eq!(model.choose(0, [0.3, 0.5, 0.2], 0.5), 1);
    }

    #[test]
    fn mixed_forecast_and_two_receipt_control_keep_separate_histories() {
        let gate = decode(&fixture()).unwrap();
        let mut state = gate.initial();
        // Reference from direct exponential sums over each prefix, and
        // tempo.p * exp(logit) before normalization for each readout.
        let symbols = [2, 2, 9, 11, 4, 8, 9, 1, 7];
        let decisions = [1, 0, 0, 1, 1, 1, 1, 1, 2];
        let confirms = [1, 1, 0, 0, 0, 0, 1, 1, 1];
        let forecast = |p, mode| speed::Forecast {
            p,
            mode,
            rate: 0.42,
            fixed: [1. / 3.; 3],
        };
        let mut output = vec![];
        for (i, symbol) in symbols.into_iter().enumerate() {
            let rotate = |mut v: Triple, shift: usize| {
                v.rotate_left(shift % 3);
                v
            };
            let tempo = forecast(rotate([0.22, 0.52, 0.26], i), rotate([0.67, 0.08, 0.25], i));
            let horizon = forecast(
                rotate([0.56, 0.25, 0.19], 2 * i),
                rotate([0.61, 0.33, 0.06], i),
            );
            let f = gate.predict(&state, tempo, horizon);
            assert_eq!(argmax(f.p), decisions[i], "gate at {i}");
            assert_eq!(argmax(f.confirm), confirms[i], "control at {i}");
            output.push(f);
            gate.advance(&mut state, f, symbol);
        }
        let check = |v: Triple, w: Triple| {
            for (a, b) in v.into_iter().zip(w) {
                assert!((a - b).abs() < 1e-12);
            }
        };
        check(
            output[0].instant,
            [0.09861092579503566, 0.6672210908269177, 0.23416798337804667],
        );
        let f = output[8];
        check(
            f.instant,
            [0.2311957293440076, 0.21401897852140925, 0.5547852921345832],
        );
        check(
            f.future,
            [0.22525435744853978, 0.2792687532539652, 0.4954768892974951],
        );
        check(
            f.confirm,
            [0.16990112632206866, 0.42239823721707576, 0.4077006364608555],
        );
        assert_eq!(f.p, f.instant);
        assert_eq!(
            serde_json::to_value(f).unwrap(),
            json!({"p":f.p, "instant":f.instant,"confirm":f.confirm,"future":f.future})
        );
    }
}
