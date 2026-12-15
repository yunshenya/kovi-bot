// SPDX-License-Identifier: GPL-3.0-only
//! Keep one summary per site, conditioned exclusively on completed receipts.
use crate::inference::Linear;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

type Belief = [f64; 3];

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Linear<I, 24>: Deserialize<'de>, Linear<24, O>: Deserialize<'de>")
)]
struct Head<const I: usize, const O: usize> {
    hidden: Linear<I, 24>,
    output: Linear<24, O>,
}

impl<const I: usize, const O: usize> Head<I, O> {
    fn eval(&self, x: &[f64; I]) -> [f64; O] {
        self.output.eval(&self.hidden.eval(x).map(f64::tanh))
    }

    fn finite(&self) -> bool {
        self.hidden.finite() && self.output.finite()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Memory {
    fresh: Head<13, 3>,
    gate: Head<19, 1>,
    pub(super) drop: f64,
}

impl Memory {
    pub(super) fn valid(&self) -> bool {
        self.fresh.finite() && self.gate.finite() && (0.0..=0.5).contains(&self.drop)
    }

    fn fresh(&self, x: &[f64; 13]) -> Belief {
        let logits = self.fresh.eval(x);
        let peak = logits.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let values = logits.map(|v| (v - peak).exp());
        let sum = values.iter().sum::<f64>();
        values.map(|p| p / sum)
    }

    fn weight(&self, x: &[f64; 13], fresh: Belief, old: Belief) -> f64 {
        let mut input = [0.; 19];
        input[..13].copy_from_slice(x);
        input[13..16].copy_from_slice(&fresh);
        input[16..].copy_from_slice(&old);
        let [logit] = self.gate.eval(&input);
        1. / (1. + (-logit).exp())
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct State {
    pub(super) x: [f64; 13],
    pub(super) old: Option<Belief>,
    pub(super) weight: f64,
    pub(super) active: bool,
    pub(super) erased: bool,
    pub(super) fresh: Belief,
    pub(super) soft: Belief,
    pub(super) selected: Belief,
    pub(super) fixed: Belief,
}

#[derive(Default)]
struct Visit {
    counts: [u32; 4],
    recent: VecDeque<u8>,
    ema: [f64; 4],
}

impl Visit {
    fn features(&self) -> [f64; 13] {
        let mut x = [0.; 13];
        let n = self.counts.iter().sum::<u32>();
        if n > 0 {
            x[..4].copy_from_slice(&self.counts.map(|c| f64::from(c) / f64::from(n)));
            let mut counts = [0; 4];
            for &symbol in &self.recent {
                counts[usize::from(symbol)] += 1;
            }
            x[4..8].copy_from_slice(&counts.map(|c| f64::from(c) / self.recent.len() as f64));
            x[8..12].copy_from_slice(&self.ema);
            x[12] = f64::from(n.min(20)) / 20.;
        }
        x
    }
}

#[derive(Default)]
pub(super) struct Bank {
    site: Option<u8>,
    visit: Visit,
    archive: [Option<Belief>; 3],
    // After erasure this copy is visible only to the two comparison policies.
    shadow: Option<Belief>,
    active: bool,
}

impl Bank {
    pub(super) fn before(&mut self, site: u8, model: &Memory) -> State {
        if self.site != Some(site) {
            if let Some(last) = self.site {
                // Recompute after the final receipt, without folding recalled
                // information back into the next visit's archive.
                self.archive[usize::from(last)] = Some(model.fresh(&self.visit.features()));
            }
            self.site = Some(site);
            self.visit = Visit::default();
            self.shadow = self.archive[usize::from(site)].take();
            self.active = self.shadow.is_some();
        }

        let x = self.visit.features();
        let fresh = model.fresh(&x);
        let old = self.shadow;
        let weight = old.map_or(0., |p| model.weight(&x, fresh, p));
        let erased = self.active && weight < model.drop;
        if erased {
            self.active = false;
        }
        let blend = |w: f64| {
            old.map_or(fresh, |p| {
                std::array::from_fn(|i| w * p[i] + (1. - w) * fresh[i])
            })
        };
        let soft = blend(weight);
        State {
            x,
            old,
            weight,
            active: self.active,
            erased,
            fresh,
            soft,
            selected: if self.active { soft } else { fresh },
            fixed: blend(0.8),
        }
    }

    pub(super) fn observe(&mut self, symbol: u8) {
        assert!(self.site.is_some() && symbol < 4);
        let v = &mut self.visit;
        v.counts[usize::from(symbol)] += 1;
        if v.recent.len() == 6 {
            v.recent.pop_front();
        }
        v.recent.push_back(symbol);
        for (i, value) in v.ema.iter_mut().enumerate() {
            *value = 0.8 * *value + 0.2 * f64::from(i == usize::from(symbol));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let layer = |i, o| json!({"weight": vec![vec![0.; i]; o], "bias": vec![0.; o]});
        let mut model = json!({
            "drop": 0.5,
            "fresh":{"hidden": layer(13,24), "output": layer(24,3)},
            "gate":{"hidden": layer(19,24), "output": layer(24,1)}
        });
        // A common logit offset must not overflow softmax.
        model["fresh"]["output"]["bias"] = json!(vec![1000.; 3]);
        model["fresh"]["hidden"]["weight"][0][0] = json!(1.);
        model["fresh"]["output"]["weight"][0][0] = json!(1.);
        model["gate"]["hidden"]["weight"][0][0] = json!(1.);
        model["gate"]["hidden"]["weight"][0][1] = json!(-1.);
        model["gate"]["output"]["weight"][0][0] = json!(3.);
        model
    }

    fn close<const N: usize>(a: [f64; N], b: [f64; N]) {
        for (x, y) in a.into_iter().zip(b) {
            assert!((x - y).abs() < 1e-12, "{x} != {y}");
        }
    }

    #[test]
    fn weights_use_the_visit_then_fresh_then_archive_and_validate_the_cutoff() {
        let mut spec = fixture();
        spec["gate"]["hidden"]["weight"][0][13] = json!(2.);
        spec["gate"]["hidden"]["weight"][0][16] = json!(-3.);
        let mut m: Memory = serde_json::from_value(spec.clone()).unwrap();
        assert!(m.valid());
        let mut x = [0.; 13];
        x[0] = 0.5;
        let w = m.weight(&x, [0.7, 0.2, 0.1], [0.5, 0.3, 0.2]);
        close([w], [1. / (1. + (-3. * 0.4_f64.tanh()).exp())]);
        m.drop = 0.;
        assert!(m.valid());
        for value in [-0.01, 0.5001, f64::NAN] {
            m.drop = value;
            assert!(!m.valid());
        }
        spec["extra"] = json!(true);
        assert!(serde_json::from_value::<Memory>(spec).is_err());
    }

    #[test]
    fn frequencies_have_separate_windows_and_reset_on_a_site_change() {
        let m = serde_json::from_value(fixture()).unwrap();
        let mut b = Bank::default();
        let first = b.before(2, &m);
        assert_eq!(first.x, [0.; 13]);
        assert_eq!(first.weight, 0.);
        assert!(!first.active && !first.erased && first.old.is_none());
        assert_eq!(first.fixed, first.fresh);
        for symbol in [3, 3, 1, 2, 1, 0, 0, 0] {
            b.observe(symbol);
        }
        let state = b.before(2, &m);
        close(
            state.x,
            [
                0.375,
                0.25,
                0.125,
                0.25,
                0.5,
                2. / 6.,
                1. / 6.,
                0.,
                0.488,
                0.167936,
                0.08192,
                0.09437184,
                0.4,
            ],
        );
        for _ in 0..16 {
            b.observe(1);
        }
        assert_eq!(b.before(2, &m).x[12], 1.);
        let next = b.before(0, &m);
        assert_eq!(next.x, [0.; 13]);
        assert_eq!(next.old, None);
    }

    #[test]
    fn archives_include_the_last_receipt_and_erasure_lasts_until_departure() {
        let m: Memory = serde_json::from_value(fixture()).unwrap();
        let mut b = Bank::default();
        b.before(0, &m);
        b.observe(2);
        b.before(0, &m);
        b.observe(0);
        b.before(1, &m);
        b.observe(1);
        let back = b.before(0, &m);
        let z = 0.5_f64.tanh().exp();
        let old = [z, 1., 1.].map(|v| v / (z + 2.));
        close(back.old.unwrap(), old);
        assert_eq!(back.weight, 0.5);
        assert!(back.active && !back.erased);
        close(back.fresh, [1. / 3.; 3]);
        close(back.selected, old.map(|p| 0.5 * p + 0.5 / 3.));
        close(back.fixed, old.map(|p| 0.8 * p + 0.2 / 3.));

        b.observe(1);
        let lost = b.before(0, &m);
        assert!(lost.erased && !lost.active && lost.weight < 0.5);
        assert!(!b.before(0, &m).erased);
        assert_eq!(lost.selected, lost.fresh);
        assert_ne!(lost.soft, lost.fresh);
        b.observe(0);
        assert!(!b.before(0, &m).erased);
        b.observe(0);
        let rebound = b.before(0, &m);
        assert!(!rebound.active && !rebound.erased && rebound.weight > 0.5);
        assert_eq!(rebound.selected, rebound.fresh);
        assert_ne!(rebound.soft, rebound.fresh);
        close(
            rebound.soft,
            std::array::from_fn(|i| {
                rebound.weight * old[i] + (1. - rebound.weight) * rebound.fresh[i]
            }),
        );
        close(
            rebound.fixed,
            std::array::from_fn(|i| 0.8 * old[i] + 0.2 * rebound.fresh[i]),
        );

        // Replace the erased archive with this visit's final fresh prediction.
        b.observe(0);
        let other = b.before(1, &m);
        close(other.old.unwrap(), [1. / 3.; 3]);
        b.observe(2);
        let again = b.before(0, &m);
        let z = 0.75_f64.tanh().exp();
        close(again.old.unwrap(), [z, 1., 1.].map(|v| v / (z + 2.)));
        assert!(again.active && !again.erased);
    }
}
