// SPDX-License-Identifier: GPL-3.0-only
//! Split one linear transformation across the current evidence and history.
use super::super::super::network::checksum;
use super::history::Filter;
use crate::inference::Linear;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Linear<32, O>: Deserialize<'de>, [[f64; H]; 32]: Deserialize<'de>")
)]
pub(super) struct Head<const O: usize, const H: usize = 6> {
    hidden: Linear<32, 32>,
    history: [[f64; H]; 32],
    output: Linear<32, O>,
}

impl<const O: usize, const H: usize> Head<O, H> {
    pub(super) fn eval(&self, x: &[f64; 32], state: &[f64; H]) -> [f64; O] {
        let mut hidden = self.hidden.eval(x);
        for (unit, weights) in hidden.iter_mut().zip(&self.history) {
            let extra = state.iter().zip(weights).map(|(v, w)| v * w).sum::<f64>();
            *unit = (*unit + extra).tanh();
        }
        self.output.eval(&hidden)
    }

    pub(super) fn finite(&self) -> bool {
        self.hidden.finite()
            && self.output.finite()
            && self.history.iter().flatten().all(|x| x.is_finite())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Adaptive<O = Filter> {
    format: String,
    domain: String,
    dataset: String,
    pub(super) observer: O,
    gain: Box<Head<3>>,
    option: Box<Head<3>>,
    cause: Box<Head<15>>,
    temperature: f64,
    reserve: f64,
    pub(super) threshold: f64,
}

impl Adaptive {
    pub(super) fn decode(raw: &[u8], expected: &str) -> super::Result<Self> {
        Self::decode_as(raw, expected, "yunxi-drift/1", Filter::valid)
    }
}

impl<O> Adaptive<O> {
    pub(super) fn decode_as(
        raw: &[u8],
        expected: &str,
        format: &str,
        valid: fn(&O) -> bool,
    ) -> super::Result<Self>
    where
        O: serde::de::DeserializeOwned,
    {
        if checksum(raw) != expected.trim() {
            return Err("invalid sequential model checksum".into());
        }
        let net: Self = serde_json::from_slice(raw)?;
        if net.format != format
            || net.domain != "synthetic"
            || net.dataset.len() != 64
            || !net.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !valid(&net.observer)
            || !(0.5..=3.).contains(&net.temperature)
            || !(0.5..=1.).contains(&net.threshold)
            || !(0.0..=0.24).contains(&net.reserve)
            || !net.gain.finite()
            || !net.option.finite()
            || !net.cause.finite()
        {
            return Err("invalid sequential model".into());
        }
        Ok(net)
    }

    pub(super) fn values(
        &self,
        x: &[f64; 32],
        state: &[f64; 6],
        first: Option<super::Prices>,
    ) -> [f64; 3] {
        let mut result = self.gain.eval(x, state);
        if let Some(prices) = first {
            let mut quoted = *x;
            quoted[..3].copy_from_slice(&prices.map(|p| f64::from(p) / 100.));
            let bonus = self.option.eval(&quoted, state);
            for (v, b) in result.iter_mut().zip(bonus) {
                *v += b.max(0.) - self.reserve;
            }
        }
        result
    }

    pub(super) fn diagnosis(&self, x: &[f64; 32], state: &[f64; 6]) -> (u8, f64) {
        let logits = self.cause.eval(x, state);
        let i = (1..15).fold(0, |k, i| if logits[i] > logits[k] { i } else { k });
        let sum = logits
            .iter()
            .map(|v| ((v - logits[i]) / self.temperature).exp())
            .sum::<f64>();
        (i as u8 + 1, 1. / sum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const STATE: [f64; 6] = [0.5, 0.25, 0.125, 0.125, 0.625, 0.375];

    fn fixture() -> Value {
        let layer = |n: usize| json!({"weight": vec![[0.;32];n], "bias": vec![0.;n]});
        let head = |n| json!({"hidden": layer(32), "history": vec![[0.;6];32], "output": layer(n)});
        let uniform = [0.25; 4];
        json!({
            "format": "yunxi-drift/1", "domain": "synthetic", "dataset": "fe".repeat(32),
            "observer": {"initial": uniform, "transition": vec![uniform;4], "emission": vec![uniform;4]},
            "gain": head(3), "option": head(3), "cause": head(15),
            "temperature": 0.75, "threshold": 0.6, "reserve": 0.125
        })
    }

    fn decode(value: &Value) -> Result<Adaptive, Box<dyn std::error::Error>> {
        let raw = serde_json::to_vec(value)?;
        Adaptive::decode(&raw, &format!("{}\n", checksum(&raw)))
    }

    #[test]
    fn validates_fitted_filter_history_shape_and_calibration() {
        let mut m = fixture();
        let mut net = decode(&m).unwrap();
        net.gain.history[31][5] = f64::NAN;
        assert!(!net.gain.finite());
        assert!(Adaptive::decode(&serde_json::to_vec(&m).unwrap(), "bad").is_err());
        for (path, value) in [
            ("/format", json!("yunxi-drift/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("a".repeat(63))),
            ("/dataset", json!("g".repeat(64))),
            ("/observer/initial/0", json!(0.24)),
            ("/observer/transition/3", json!([0.25, 0.25, 0.5])),
            ("/temperature", json!(0.49)),
            ("/temperature", json!(3.01)),
            ("/threshold", json!(0.49)),
            ("/threshold", json!(1.01)),
            ("/reserve", json!(-0.01)),
            ("/reserve", json!(0.25)),
            ("/gain/history/31", json!([0., 0., 0., 0., 0.])),
            ("/option/history", json!([])),
            ("/cause/output/bias", json!(vec![0.; 14])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            assert!(decode(&invalid).is_err(), "{path}");
        }
        m["option"]["extra"] = json!(true);
        assert!(decode(&m).is_err());
        let mut m = fixture();
        m["extra"] = json!(true);
        assert!(decode(&m).is_err());
    }

    #[test]
    fn only_first_purchase_gets_positive_continuation_and_reserve() {
        let mut m = fixture();
        m["gain"]["hidden"]["weight"][0][31] = json!(-0.5);
        m["gain"]["history"][0] = json!([1., -2., 2., -1., 2., -2.]);
        m["gain"]["hidden"]["weight"][1][1] = json!(1.);
        m["gain"]["hidden"]["bias"][1] = json!(-0.25);
        m["gain"]["output"]["weight"][0][0] = json!(2.);
        m["gain"]["output"]["weight"][1][1] = json!(1.);
        m["gain"]["output"]["bias"][2] = json!(-0.45);
        for i in 0..3 {
            m["option"]["hidden"]["weight"][i][i] = json!(1.);
            m["option"]["hidden"]["weight"][i][31] = json!(0.25);
            m["option"]["history"][i][i] = json!(-1.);
            m["option"]["output"]["weight"][i][i] = json!(1.);
        }
        let net = decode(&m).unwrap();
        let mut x = [0.; 32];
        x[31] = 0.5;
        // History contributes 0.625 before tanh, evidence subtracts 0.25.
        let gain = [2. * 0.375_f64.tanh(), (-0.25_f64).tanh(), -0.45];
        for (prices, bonus) in [
            ([4, 12, 10], [0., 0., 0.10_f64.tanh()]),
            (
                [50, 75, 100],
                [0.125_f64.tanh(), 0.625_f64.tanh(), 1_f64.tanh()],
            ),
        ] {
            let first = net.values(&x, &STATE, Some(prices));
            for i in 0..3 {
                assert!((first[i] - (gain[i] + bonus[i] - 0.125)).abs() < 1e-12);
            }
        }
        x[1] = 1.;
        assert_eq!(
            net.values(&x, &STATE, None),
            [gain[0], 0.75_f64.tanh(), -0.45]
        );
    }

    #[test]
    fn diagnosis_uses_history_stable_temperature_and_first_tie() {
        let mut m = fixture();
        m["cause"]["hidden"]["weight"][31][17] = json!(1.);
        m["cause"]["history"][31][0] = json!(-1.);
        m["cause"]["history"][31][5] = json!(1.);
        m["cause"]["output"]["weight"][14][31] = json!(2.);
        m["cause"]["output"]["bias"] = json!(vec![1000.; 15]);
        let net = decode(&m).unwrap();
        let mut x = [0.; 32];
        x[17] = 0.5;
        let (id, probability) = net.diagnosis(&x, &STATE);
        let expected = 1. / (1. + 14. * (-2. * 0.375_f64.tanh() / 0.75).exp());
        assert_eq!(id, 15);
        assert!((probability - expected).abs() < 1e-12);
        x[17] = 0.125;
        assert_eq!(net.diagnosis(&x, &STATE), (1, 1. / 15.));
    }
}
