// SPDX-License-Identifier: GPL-3.0-only
//! Predict a regime before the device appears. Only purchased evidence can
//! update the mixture of action values within the device.
use super::super::super::super::network::{Head, checksum};
use super::{Context, Decision, Prices, Result, budget, revise};
use serde::{Deserialize, Serialize};
use std::array::from_fn;

type Triple = [f64; 3];

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) now: Triple,
    pub(super) later: Triple,
    pub(super) detached: Triple,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pair {
    observer: Box<Head<6>>,
    action: Box<Head<21>>,
    pub(super) cutoffs: [f64; 6],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    balance: String,
    pub(super) joint: Pair,
    pub(super) detached: Pair,
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/joint/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/joint/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid joint checksum".into());
        }
        let m: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revert/model.sha256"
        ));
        let balance = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revert/balance.sha256"
        ));
        if m.format != "yunxi-joint/1"
            || m.domain != "synthetic"
            || m.dataset.len() != 64
            || !m.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || m.source != source.trim()
            || m.balance != balance.trim()
            || !m.joint.valid()
            || !m.detached.valid()
        {
            return Err("invalid joint model".into());
        }
        Ok(m)
    }

    pub(super) fn predict(&self, x: &[f64; 32], candidate: Triple) -> Forecast {
        let mut z = *x;
        z[3..6].copy_from_slice(&candidate);
        let [p, now, later] = self.joint.predict(&z);
        Forecast {
            p,
            now,
            later,
            detached: self.detached.predict(&z)[0],
        }
    }
}

impl Pair {
    fn valid(&self) -> bool {
        self.observer.finite()
            && self.action.finite()
            && self.cutoffs.iter().all(|v| v.is_finite())
            && self.cutoffs.is_sorted()
    }

    fn predict(&self, z: &[f64; 32]) -> [Triple; 3] {
        let residuals = self.observer.eval(z);
        let at =
            |offset: usize| revise::softmax(from_fn(|i| z[i].ln() + residuals[offset + i]), 1.);
        let now = at(0);
        let later = at(3);
        let p = from_fn(|i| 0.8 * now[i] + 0.2 * later[i]);
        [p, now, later]
    }

    pub(super) fn values(&self, x: &[f64; 32], p: Triple) -> Triple {
        self.scores::<3>(x, p)
    }

    // Keep the learned deltas, posterior and posted prices identical when
    // testing equal credit for each hit after the initial failure.
    fn scores<const FUTURE: u8>(&self, x: &[f64; 32], p: Triple) -> Triple {
        let out = self.action.eval(x);
        let posterior = revise::softmax(from_fn(|i| p[i].ln() + out[i]), 1.);
        // Each regime has three retry increments followed by three
        // increments in total hits on the following four steps.
        from_fn(|channel| {
            posterior
                .iter()
                .enumerate()
                .map(|(i, mass)| {
                    let offset = 3 + 6 * i + channel;
                    mass * (out[offset] + f64::from(FUTURE) * out[offset + 3])
                })
                .sum()
        })
    }

    pub(super) fn acquire<const FUTURE: u8>(
        &self,
        context: &Context,
        p: Triple,
        prices: Prices,
        premium: u16,
        cash: &mut u16,
        mut read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let mut evidence = [None; 3];
        let mut path = vec![];
        for _ in 0..2 {
            let bids = self.scores::<FUTURE>(&context.features(evidence), p);
            let Some(k) = budget::best(bids, prices, premium, *cash, evidence) else {
                break;
            };
            *cash -= prices[k];
            evidence[k] = Some(read(k));
            path.push(k as u8);
        }
        (
            Decision {
                path,
                evidence,
                cause: None,
            },
            premium,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn head(width: usize) -> Value {
        let identity: [[f64; 32]; 32] = from_fn(|i| from_fn(|j| f64::from(i == j)));
        json!({
            "hidden": {"weight": identity, "bias": vec![0.; 32]},
            "output": {"weight": vec![[0.; 32]; width], "bias": vec![0.; width]}
        })
    }

    fn fixture() -> Value {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revert/model.sha256"
        ));
        let balance = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/revert/balance.sha256"
        ));
        let pair = json!({
            "observer": head(6), "action": head(21), "cutoffs": [-0.2, 0., 0., 0.1, 0.2, 0.6]
        });
        json!({
            "format": "yunxi-joint/1", "domain": "synthetic", "dataset": "ab".repeat(32),
            "source": source.trim(), "balance": balance.trim(), "joint": pair, "detached": pair,
        })
    }

    fn decode(value: &Value) -> Result<Model> {
        let raw = serde_json::to_vec(value)?;
        Model::decode(&raw, &checksum(&raw))
    }

    fn close(actual: Triple, expected: Triple) {
        for (a, b) in actual.into_iter().zip(expected) {
            assert!((a - b).abs() < 1e-12, "{actual:?} != {expected:?}");
        }
    }

    #[test]
    fn checks_both_parents_shapes_and_wait_values() {
        Model::load().unwrap();
        let mut m = fixture();
        assert!(Model::decode(&serde_json::to_vec(&m).unwrap(), "bad").is_err());
        for (key, bad) in [
            ("/format", json!("yunxi-joint/2")),
            ("/domain", json!("live")),
            ("/dataset", json!("b".repeat(63))),
            ("/dataset", json!("z".repeat(64))),
            ("/source", json!("b".repeat(64))),
            ("/balance", json!("a".repeat(64))),
            ("/joint/observer/output/bias", json!(vec![0.; 5])),
            ("/detached/action/output/weight/0", json!(vec![0.; 31])),
            ("/joint/cutoffs/0", json!(0.01)),
            ("/detached/cutoffs/5", json!(0.19)),
            ("/detached/cutoffs", json!(vec![0.; 7])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(key).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{key}");
        }
        m["detached"]["cutoffs"] = json!([0., 1., 2., 3., 4., 5.]);
        let mut decoded = decode(&m).unwrap();
        assert_eq!(decoded.detached.cutoffs[3], 3.);
        decoded.detached.cutoffs[5] = f64::INFINITY;
        assert!(!decoded.detached.valid());
        m["unused"] = json!(1);
        assert!(decode(&m).is_err());
        m.as_object_mut().unwrap().remove("unused");
        m["joint"]["unused"] = json!(1);
        assert!(decode(&m).is_err());
    }

    #[test]
    fn corrects_two_horizons_and_preserves_the_control() {
        let mut m = fixture();
        let mut x = [0.; 32];
        let prior = [0.2, 0.5, 0.3];
        let candidate = [0.4, 0.25, 0.35];
        x[..3].copy_from_slice(&prior);
        x[3..6].copy_from_slice(&[0.1, 0.2, 0.7]);
        x[17] = 0.5;
        x[31] = -0.3;
        let weights = &mut m["joint"]["observer"]["output"]["weight"];
        for i in 0..3 {
            weights[i][3 + i] = json!(1.);
        }
        weights[3][17] = json!(1.);
        weights[4][31] = json!(1.);
        m["detached"]["observer"]["output"]["weight"][3][4] = json!(1.);
        let f = decode(&m).unwrap().predict(&x, candidate);
        let expected = |v: Triple| {
            let masses: Triple = from_fn(|i| prior[i] * v[i].tanh().exp());
            let sum: f64 = masses.iter().sum();
            masses.map(|n| n / sum)
        };
        let now = expected(candidate);
        let later = expected([0.5, -0.3, 0.]);
        let control = expected([0.25, 0., 0.]);
        close(f.now, now);
        close(f.later, later);
        close(f.p, from_fn(|i| (4. * now[i] + later[i]) / 5.));
        close(f.detached, from_fn(|i| (4. * prior[i] + control[i]) / 5.));
    }

    #[test]
    fn uses_signed_action_values_weighted_by_the_updated_regime() {
        let mut m = fixture();
        // Observation: [1 + 3*2, 0 + 3*(-1), -2 + 3*0] across regimes.
        // Cross-check: [-5, 1, 0]. Experiment: [10, -4, 3].
        m["joint"]["action"]["output"]["bias"] = json!([
            4_f64.ln(),
            2_f64.ln(),
            0.,
            1.,
            -2.,
            1.,
            2.,
            -1.,
            3.,
            0.,
            1.,
            -1.,
            -1.,
            0.,
            -1.,
            -2.,
            0.,
            0.,
            0.,
            0.,
            1.
        ]);
        m["joint"]["action"]["output"]["weight"][0][15] = json!(2_f64.ln() / 1_f64.tanh());
        let model = decode(&m).unwrap();
        let prior = [0.2, 0.3, 0.5];
        let mut x = [0.; 32];
        // posterior is proportional to [8, 6, 5], then [16, 6, 5].
        close(
            model.joint.values(&x, prior),
            [28. / 19., -34. / 19., 71. / 19.],
        );
        close(
            model.joint.scores::<1>(&x, prior),
            [8. / 19., -18. / 19., 25. / 19.],
        );
        x[15] = 1.;
        close(
            model.joint.values(&x, prior),
            [84. / 27., -74. / 27., 151. / 27.],
        );
        close(model.detached.values(&x, prior), [0.; 3]);
    }

    fn context() -> Context {
        Context {
            original: [0, 1, 2, 3],
            test: 2,
            initial: 1,
            emitted: 0,
            raw: 1,
            quality: 0.3,
            confidence: 0.1,
            state: [0.25; 4],
            expired: false,
            last: 2,
            last_raw: 3,
            last_pass: true,
            successes: 1,
        }
    }

    #[test]
    fn recomputes_after_payment_and_stops_on_cash_or_price() {
        let context = context();
        let mut m = fixture();
        let out = &mut m["joint"]["action"]["output"];
        // Rereading first makes cross-checking valuable only if it agrees
        // with the original reading. A repeat test remains affordable.
        for i in [3, 9, 15] {
            out["bias"][i] = json!(0.55);
            out["weight"][i + 1][11] = json!(1.);
            out["bias"][i + 2] = json!(0.35);
        }
        let model = decode(&m).unwrap();
        for (obs, premium, initial, path) in [
            (1, 50, 75, vec![0, 1]),
            (0, 50, 75, vec![0, 2]),
            (0, 50, 42, vec![0]),
            (1, 200, 75, vec![]),
        ] {
            let mut cash = initial;
            let mut reads = vec![];
            let mut evidence = [None; 3];
            let prices = [21, 20, 22];
            let (decision, paid) = model.joint.acquire::<3>(
                &context,
                [0.6, 0.3, 0.1],
                prices,
                premium,
                &mut cash,
                |i| {
                    reads.push(i as u8);
                    let value = [obs, 2, 3][i];
                    evidence[i] = Some(value);
                    value
                },
            );
            assert_eq!(decision.path, path);
            assert_eq!(reads, path);
            assert_eq!(decision.evidence, evidence);
            assert_eq!(decision.cause, None);
            assert_eq!(paid, premium);
            assert_eq!(
                cash,
                initial - path.iter().map(|&i| prices[i as usize]).sum::<u16>()
            );
        }
    }

    #[test]
    fn equal_credit_changes_the_first_or_second_bid_without_changing_prices() {
        let mut m = fixture();
        let gains = [0.40, 0.20, 0.52, -0.10, 0.08, 0.01];
        let bias = [[0.; 3].as_slice(), &gains, &gains, &gains].concat();
        m["joint"]["action"]["output"]["bias"] = json!(bias);
        let pair = decode(&m).unwrap().joint;
        let context = context();
        let p = [0.6, 0.3, 0.1];
        // At a 25% premium only the first bid clears its price with unit
        // credit, and only the second does at triple credit. A cheaper
        // experiment wins the first purchase in both arms.
        for (price, prefix) in [(50, vec![]), (30, vec![2])] {
            let prices = [20, 25, price];
            let mut a = 75;
            let mut b = 75;
            let (unit, ua) = pair.acquire::<1>(&context, p, prices, 25, &mut a, |_| 0);
            let (triple, ub) = pair.acquire::<3>(&context, p, prices, 25, &mut b, |_| 0);
            assert_eq!(unit.path, [prefix.as_slice(), &[0]].concat());
            assert_eq!(triple.path, [prefix.as_slice(), &[1]].concat());
            let remaining = if prefix.is_empty() { 75 } else { 45 };
            assert_eq!((a, b), (remaining - 20, remaining - 25));
            assert_eq!((ua, ub), (25, 25));
        }
    }
}
