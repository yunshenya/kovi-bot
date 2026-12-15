// SPDX-License-Identifier: GPL-3.0-only
//! Predict the next encounter using only completed first-action receipts.
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filter {
    initial: [f64; 4],
    transition: [[f64; 4]; 4],
    emission: [[f64; 4]; 4],
}

impl Filter {
    pub(super) fn valid(&self) -> bool {
        fn distribution<const N: usize>(row: &[f64; N]) -> bool {
            row.iter().all(|&p| p > 0. && p <= 1.) && (row.iter().sum::<f64>() - 1.).abs() <= 1e-9
        }
        distribution(&self.initial)
            && self.transition.iter().all(distribution)
            && self.emission.iter().all(distribution)
            && self.pass_rates().is_sorted_by(|a, b| a >= b)
    }

    fn pass_rates(&self) -> [f64; 4] {
        self.emission.map(|p| p[1] + p[3])
    }

    fn baseline(&self) -> [f64; 2] {
        let p = self.emission[0];
        [p[1] + p[3], p[2] + p[3]]
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Snapshot {
    pub(super) belief: [f64; 4],
    pub(super) trust: f64,
    pub(super) learning: bool,
    pub(super) local: [f64; 2],
}

impl Snapshot {
    pub(super) fn features(self) -> [f64; 6] {
        let [a, b, c, d] = self.belief;
        let [pass, mismatch] = self.local;
        [a, b, c, d, pass, mismatch]
    }
}

pub(super) struct History {
    belief: [f64; 4],
    learning: bool,
    local: [f64; 2],
}

impl History {
    pub(super) fn new(model: &Filter) -> Self {
        Self {
            belief: model.initial,
            learning: false,
            local: model.baseline(),
        }
    }

    pub(super) fn snapshot(&self, model: &Filter) -> Snapshot {
        let trust = self
            .belief
            .iter()
            .zip(model.pass_rates())
            .map(|(p, rate)| p * rate)
            .sum();
        Snapshot {
            belief: self.belief,
            trust,
            learning: self.learning,
            local: self.local,
        }
    }

    pub(super) fn advance(&mut self, model: &Filter, passed: bool, mismatch: bool) {
        let symbol = 2 * usize::from(mismatch) + usize::from(passed);
        let joint: [f64; 4] = std::array::from_fn(|i| self.belief[i] * model.emission[i][symbol]);
        let mass = joint.iter().sum::<f64>();
        let posterior = joint.map(|p| p / mass);
        self.belief = std::array::from_fn(|j| {
            posterior
                .iter()
                .zip(&model.transition)
                .map(|(p, row)| p * row[j])
                .sum()
        });

        // Require stronger evidence to return to the baseline than to leave it.
        if self.belief[0] < 0.45 {
            self.learning = true;
        } else if self.belief[0] >= 0.85 {
            self.learning = false;
        }
        if self.learning {
            for (rate, result) in self.local.iter_mut().zip([passed, mismatch]) {
                *rate += 0.2 * (f64::from(result) - *rate);
            }
        } else {
            self.local = model.baseline();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Filter {
        Filter {
            initial: [0.5, 0.25, 0.125, 0.125],
            transition: [
                [0.75, 0.125, 0.0625, 0.0625],
                [0.25, 0.5, 0.125, 0.125],
                [0.125, 0.25, 0.5, 0.125],
                [0.125, 0.125, 0.25, 0.5],
            ],
            emission: [
                [0.0625, 0.75, 0.125, 0.0625],
                [0.25, 0.25, 0.375, 0.125],
                [0.3125, 0.125, 0.4375, 0.125],
                [0.25, 0.0625, 0.625, 0.0625],
            ],
        }
    }

    fn close<const N: usize>(actual: [f64; N], expected: [f64; N]) {
        for (a, b) in actual.into_iter().zip(expected) {
            assert!((a - b).abs() < 1e-12, "{a} != {b}");
        }
    }

    #[test]
    fn validates_every_probability_row_and_orders_states_by_pass_rate() {
        let mut model = fixture();
        assert!(model.valid());
        model.initial[1] += 5e-10;
        assert!(model.valid());
        model.initial[1] += 1e-9;
        assert!(!model.valid());
        let mut model = fixture();
        model.transition[3] = [0.5, 0.25, 0.25, 0.];
        assert!(!model.valid());
        let mut model = fixture();
        model.emission[1][0] = f64::NAN;
        assert!(!model.valid());
        let mut model = fixture();
        model.emission[2] = [0.125, 0.0625, 0.0625, 0.75];
        assert!(!model.valid());
        model.emission[2] = model.emission[1];
        assert!(model.valid());
    }

    #[test]
    fn conditions_on_each_receipt_before_predicting_the_next_encounter() {
        let model = fixture();
        let mut h = History::new(&model);
        let start = h.snapshot(&model);
        assert!(!start.learning);
        assert_eq!(start.trust, 0.546875);
        // First posterior is (8,12,7,10)/37. The transition then moves mass back
        // toward state zero, and a successful receipt changes the next prior.
        h.advance(&model, false, true);
        let first = h.snapshot(&model);
        close(
            first.features(),
            [89. / 296., 10. / 37., 8. / 37., 63. / 296., 0.65, 0.35],
        );
        close([first.trust], [0.4263091216216216]);
        h.advance(&model, true, false);
        let second = h.snapshot(&model);
        assert!(second.learning);
        close(second.local, [0.72, 0.28]);
        close([second.trust], [0.5865312302089929]);
        h.advance(&model, false, false);
        h.advance(&model, true, true);
        close([h.snapshot(&model).trust], [0.4399926724443971]);
        close(start.features(), [0.5, 0.25, 0.125, 0.125, 0.8125, 0.1875]);
        close(
            History::new(&model).snapshot(&model).features(),
            start.features(),
        );
    }

    #[test]
    fn hysteresis_uses_next_prior_and_resets_local_estimates_on_recovery() {
        // Identical emissions and transition rows make each next prior explicit.
        let mut model = fixture();
        model.emission = [[0.25; 4]; 4];
        let mut h = History::new(&model);
        for (probability, expected, rates) in [
            (0.45, false, [0.5, 0.5]),
            (0.44, true, [0.4, 0.6]),
            (0.84, true, [0.32, 0.68]),
            (0.85, false, [0.5, 0.5]),
            (0.60, false, [0.5, 0.5]),
        ] {
            // Keep the posterior exactly dyadic so averaging the four rows
            // does not round a boundary value toward its neighbor.
            h.belief = [0.25; 4];
            model.transition = [[probability, 0.05, 0.05, 0.9 - probability]; 4];
            assert!(model.valid());
            h.advance(&model, false, true);
            let s = h.snapshot(&model);
            assert_eq!(s.learning, expected, "probability {probability}");
            close(s.local, rates);
        }
    }
}
