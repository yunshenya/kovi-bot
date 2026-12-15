// SPDX-License-Identifier: GPL-3.0-only
//! Causal context estimates from completed receipts, without a site key.
use crate::inference::Linear;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observer {
    hidden: Linear<22, 24>,
    output: Linear<24, 3>,
}

impl Observer {
    pub(super) fn valid(&self) -> bool {
        self.hidden.finite() && self.output.finite()
    }

    fn predict(&self, x: &[f64; 22]) -> [f64; 3] {
        let logits = self.output.eval(&self.hidden.eval(x).map(f64::tanh));
        let peak = logits.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let mass = logits.map(|v| (v - peak).exp());
        let total = mass.iter().sum::<f64>();
        mass.map(|v| v / total)
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Snapshot {
    pub(super) x: [f64; 22],
    pub(super) adaptive: [f64; 3],
    pub(super) local: [f64; 3],
    pub(super) slow: [f64; 3],
    pub(super) reset: [f64; 3],
}

#[derive(Default)]
pub(super) struct History {
    past: Vec<usize>,
}

fn frequencies(values: &[usize]) -> [f64; 4] {
    let mut counts = [0.; 4];
    for &symbol in values {
        counts[symbol] += 1.;
    }
    counts.map(|n| n / values.len().max(1) as f64)
}

impl History {
    pub(super) fn advance(&mut self, symbol: usize) {
        assert!(symbol < 4);
        self.past.push(symbol);
    }

    fn recall(&self) -> [f64; 5] {
        // Keys use five symbols before t, values the five starting at t.
        // Leave a gap between the newest value and the current query.
        let n = self.past.len();
        if n < 17 {
            return [0.; 5];
        }
        let query = &self.past[n - 5..];
        let matches = (5..=n - 12).map(|t| {
            let key = &self.past[t - 5..t];
            let count = key.iter().zip(query).filter(|(a, b)| a == b).count();
            (t, count as f64 / 5.)
        });
        let peak = matches.clone().map(|(_, score)| score).fold(0., f64::max);
        let mut total = 0.;
        let mut recall = [0.; 5];
        for (t, score) in matches {
            let weight = (6. * (score - peak)).exp();
            total += weight;
            let value = frequencies(&self.past[t..t + 5]);
            for (out, v) in recall.iter_mut().zip(value) {
                *out += weight * v;
            }
        }
        for v in &mut recall[..4] {
            *v /= total;
        }
        recall[4] = peak;
        recall
    }

    pub(super) fn snapshot(&self, observer: &Observer) -> Snapshot {
        let n = self.past.len();
        let mut x = [0.; 22];
        for (out, width) in x[..16].chunks_exact_mut(4).zip([2, 5, 12, 32]) {
            out.copy_from_slice(&frequencies(&self.past[n.saturating_sub(width)..]));
        }
        x[16] = n.min(32) as f64 / 32.;
        let mut slow = x;
        for window in slow[..16].chunks_exact_mut(4) {
            window.copy_from_slice(&x[12..16]);
        }
        let local = observer.predict(&x);
        x[17..].copy_from_slice(&self.recall());
        Snapshot {
            x,
            adaptive: observer.predict(&x),
            local,
            slow: observer.predict(&slow),
            reset: observer.predict(&[0.; 22]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const RECEIPTS: [usize; 19] = [0, 1, 2, 3, 1, 2, 3, 2, 3, 2, 0, 2, 1, 0, 1, 2, 3, 1, 0];

    fn fixture() -> Value {
        let layer = |i, o| json!({"weight": vec![vec![0.; i]; o], "bias": vec![0.; o]});
        let mut m = json!({"hidden": layer(22, 24), "output": layer(24, 3)});
        for j in [0, 4, 8, 12, 16, 19] {
            m["hidden"]["weight"][0][j] = json!(1.);
        }
        m["output"]["weight"][0][0] = json!(2.);
        m["output"]["bias"] = json!(vec![1000.; 3]);
        m
    }

    fn close(a: &[f64], b: &[f64]) {
        assert_eq!(a.len(), b.len());
        for (v, w) in a.iter().zip(b) {
            assert!((v - w).abs() < 1e-12, "{v} != {w}");
        }
    }

    #[test]
    fn each_window_uses_its_own_completed_suffix() {
        let net = serde_json::from_value(fixture()).unwrap();
        let mut h = History::default();
        assert_eq!(h.snapshot(&net).x, [0.; 22]);
        h.advance(3);
        let x = h.snapshot(&net).x;
        for row in x[..16].chunks_exact(4) {
            assert_eq!(row, &[0., 0., 0., 1.]);
        }
        assert_eq!(x[16], 1. / 32.);
        for k in [0; 20]
            .into_iter()
            .chain([1; 7])
            .chain([2; 3])
            .chain([3, 0])
        {
            h.advance(k);
        }
        let x = h.snapshot(&net).x;
        close(&x[..4], &[0.5, 0., 0., 0.5]);
        close(&x[4..8], &[0.2, 0., 0.6, 0.2]);
        close(&x[8..12], &[1. / 12., 7. / 12., 0.25, 1. / 12.]);
        close(&x[12..16], &[21. / 32., 7. / 32., 3. / 32., 1. / 32.]);
        assert_eq!(x[16], 1.);
    }

    #[test]
    fn attention_respects_the_gap_and_matches_symbols_in_order() {
        let mut h = History::default();
        for &k in &RECEIPTS[..16] {
            h.advance(k);
        }
        assert_eq!(h.recall(), [0.; 5]);
        h.advance(RECEIPTS[16]);
        close(&h.recall(), &[0., 0., 0.6, 0.4, 0.]);
        h.advance(RECEIPTS[17]);
        // The first key matches all five positions. The second matches none.
        let p = 1. / (1. + (-6_f64).exp());
        close(&h.recall(), &[(1. - p) / 5., 0., 0.4 + p / 5., 0.4, 1.]);
        h.advance(RECEIPTS[18]);
        // Three keys now match 0, 4 and 0 positions respectively.
        let q = 1. / (2. + 4.8_f64.exp());
        close(
            &h.recall(),
            &[(1. - q) / 5., 0., 0.4 + 0.4 * q, 0.4 - q / 5., 0.8],
        );
    }

    #[test]
    fn controls_remove_only_the_intended_history_before_scoring() {
        let mut spec = fixture();
        let net: Observer = serde_json::from_value(spec.clone()).unwrap();
        assert!(net.valid());
        spec["site"] = json!(1);
        assert!(serde_json::from_value::<Observer>(spec).is_err());
        let mut h = History::default();
        for &k in &RECEIPTS[..17] {
            h.advance(k);
        }
        let s = h.snapshot(&net);
        let expected = |v: f64| {
            let a = (2. * v.tanh()).exp();
            [a, 1., 1.].map(|p| p / (a + 2.))
        };
        let windows = 1. / 5. + 2. / 12. + 3. / 17.;
        close(&s.adaptive, &expected(windows + 17. / 32. + 0.6));
        close(&s.local, &expected(windows + 17. / 32.));
        close(&s.slow, &expected(17. / 32. + 4. * 3. / 17.));
        close(&s.reset, &[1. / 3.; 3]);
        assert_eq!(s.x, h.snapshot(&net).x);
    }
}
