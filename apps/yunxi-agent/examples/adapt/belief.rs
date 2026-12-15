// SPDX-License-Identifier: GPL-3.0-only
//! Exact filtering under a fixed transition model. Once the emitted relay is
//! known, the pass/fail bit informs only the target, so the factors stay separate.
use std::array::from_fn;
use yunxi_lab::study::adaptation::{Outcome, Probe, Receipt, SENSE_QUALITY, Signal};

const SWITCH: f64 = 0.08;
const REWIRE: f64 = 0.04;

// Enumerate 4! bijections by choosing among the remaining 4, 3 and 2 relays.
const WIRINGS: [[usize; 4]; 24] = {
    let mut maps = [[0, 1, 2, 3]; 24];
    let mut i = 0;
    while i < maps.len() {
        maps[i].swap(0, i / 6);
        maps[i].swap(1, 1 + (i / 2) % 3);
        maps[i].swap(2, 2 + i % 2);
        i += 1;
    }
    maps
};

// Two bijections differ by a single swap iff they disagree at two positions.
const NEIGHBORS: [[usize; 6]; 24] = {
    let mut indices = [[0; 6]; 24];
    let mut i = 0;
    while i < WIRINGS.len() {
        let (mut j, mut count) = (0, 0);
        while j < WIRINGS.len() {
            let (mut k, mut diff) = (0, 0);
            while k < 4 {
                diff += (WIRINGS[i][k] != WIRINGS[j][k]) as usize;
                k += 1;
            }
            if diff == 2 {
                indices[i][count] = j;
                count += 1;
            }
            j += 1;
        }
        assert!(count == 6);
        i += 1;
    }
    indices
};

fn likelihood(actual: usize, seen: usize, quality: f64) -> f64 {
    if actual == seen {
        quality
    } else {
        (1. - quality) / 3.
    }
}

fn condition<const N: usize>(prior: &mut [f64; N], likelihood: impl Fn(usize) -> f64) {
    let joint = from_fn::<_, N, _>(|i| prior[i] * likelihood(i));
    let total = joint.iter().sum::<f64>();
    assert!(total.is_finite() && total > 0., "impossible observation");
    *prior = joint.map(|x| x / total);
}

#[derive(Clone)]
pub(super) struct Belief {
    target: [f64; 4],
    wiring: [f64; 24],
}

impl Belief {
    pub(super) fn new(archive: &[Receipt]) -> Self {
        let mut b = Self {
            target: [0.25; 4],
            wiring: [1. / 24.; 24],
        };
        // The archive predates the first possible change. Its measurements
        // are independent conditional on the same original wiring.
        for r in archive {
            b.measure(r.action, r.relay, r.quality);
        }
        b
    }

    fn measure(&mut self, action: u8, relay: u8, quality: f64) {
        condition(&mut self.wiring, |i| {
            likelihood(WIRINGS[i][usize::from(action)], usize::from(relay), quality)
        });
    }

    pub(super) fn observe(&mut self, signal: Signal) {
        condition(&mut self.target, |t| {
            likelihood(t, usize::from(signal.value), signal.quality)
        });
    }

    pub(super) fn advance(&mut self) {
        self.target = self
            .target
            .map(|p| (1. - SWITCH) * p + (1. - p) * SWITCH / 3.);
        self.wiring = from_fn(|i| {
            let incoming = NEIGHBORS[i].iter().map(|&j| self.wiring[j]).sum::<f64>();
            (1. - REWIRE) * self.wiring[i] + REWIRE * incoming / 6.
        });
    }

    pub(super) fn feedback(&mut self, action: u8, out: Outcome) {
        self.measure(action, out.relay, 1.);
        condition(&mut self.target, |t| {
            f64::from((t == usize::from(out.relay)) == out.passed)
        });
    }

    pub(super) fn review(&mut self, probe: Probe, value: u8) {
        match probe {
            Probe::Sense => self.observe(Signal {
                value,
                quality: SENSE_QUALITY,
            }),
            Probe::Test(a) => self.measure(a, value, 1.),
        }
    }

    pub(super) fn state(&self) -> [f64; 4] {
        self.target
    }

    pub(super) fn set_state(&mut self, state: [f64; 4]) {
        assert!(state.iter().all(|&p| p >= 0.) && (state.iter().sum::<f64>() - 1.).abs() < 1e-9);
        self.target = state;
    }

    pub(super) fn actions(&self) -> [f64; 4] {
        let mut success = [0.; 4];
        for (w, p) in WIRINGS.iter().zip(self.wiring) {
            for a in 0..4 {
                success[a] += p * self.target[w[a]];
            }
        }
        success
    }

    // Sum max_a P(probe result, a succeeds) over the four possible results.
    // Impossible branches contribute zero without conditioning on zero mass.
    pub(super) fn values(&self) -> [f64; 6] {
        fn best(row: [f64; 4]) -> f64 {
            row.into_iter().fold(0., f64::max)
        }
        let mut sense = [[0.; 4]; 4];
        let mut tests = [[[0.; 4]; 4]; 4];
        for (w, p) in WIRINGS.iter().zip(self.wiring) {
            for a in 0..4 {
                let joint = p * self.target[w[a]];
                for r in 0..4 {
                    sense[r][a] += joint * likelihood(w[a], r, SENSE_QUALITY);
                    tests[r][w[r]][a] += joint;
                }
            }
        }
        let mut values = [0.; 6];
        values[0] = best(self.actions());
        values[1] = sense.into_iter().map(best).sum();
        for (v, branches) in values[2..].iter_mut().zip(tests) {
            *v = branches.into_iter().map(best).sum();
        }
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close<const N: usize>(actual: [f64; N], expected: [f64; N]) {
        for (a, b) in actual.into_iter().zip(expected) {
            assert!((a - b).abs() < 1e-12, "got {a}, expected {b}");
        }
    }

    #[test]
    fn noisy_receipts_and_signals_multiply_likelihoods() {
        let r = Receipt {
            action: 2,
            relay: 1,
            quality: 0.7,
            age: 4,
        };
        let mut b = Belief::new(&[
            r,
            Receipt {
                quality: 0.9,
                age: 5,
                ..r
            },
        ]);
        b.observe(Signal {
            value: 1,
            quality: 0.7,
        });
        b.observe(Signal {
            value: 1,
            quality: 0.9,
        });
        // Each factor has odds 7 * 27 to 1 against every other label.
        let p = 189. / 192.;
        let q = 1. / 192.;
        close(b.state(), [q, p, q, q]);
        let x = p * p + 3. * q * q;
        let y = (1. - x) / 3.;
        close(b.actions(), [y, y, x, y]);
    }

    #[test]
    fn failed_command_still_reveals_its_relay() {
        let mut b = Belief::new(&[]);
        let other = 1. / 3.;
        b.feedback(
            2,
            Outcome {
                relay: 1,
                passed: false,
            },
        );
        close(b.state(), [other, 0., other, other]);
        close(b.actions(), [other, other, 0., other]);
        b.feedback(
            3,
            Outcome {
                relay: 0,
                passed: true,
            },
        );
        close(b.state(), [1., 0., 0., 0.]);
        close(b.actions(), [0., 0., 0., 1.]);
    }

    #[test]
    fn transition_reopens_exactly_one_swap_and_each_alternative_target() {
        for (i, map) in WIRINGS.iter().enumerate() {
            let mut b = Belief::new(&[]);
            b.wiring = from_fn(|j| f64::from(i == j));
            b.set_state([0., 0., 1., 0.]);
            b.advance();
            let q = 0.08 / 3.;
            close(b.state(), [q, q, 0.92, q]);
            let mut expected = [0.; 24];
            expected[i] = 0.96;
            for a in 0..4 {
                for other in 0..a {
                    let mut swapped = *map;
                    swapped.swap(a, other);
                    let j = WIRINGS.iter().position(|m| *m == swapped).unwrap();
                    expected[j] = 0.04 / 6.;
                }
            }
            close(b.wiring, expected);
        }
    }

    #[test]
    fn review_value_weights_results_before_selecting_a_probe() {
        let mut b = Belief::new(&[]);
        b.set_state([0., 0., 1., 0.]);
        b.review(Probe::Test(1), 3);
        // Three candidate commands remain. Retesting the known command
        // is useless. Testing any other succeeds with 1/3 + 2/3 * 1/2.
        let p = 1. / 3.;
        close(b.values(), [p, p, 2. * p, p, 2. * p, 2. * p]);

        // With known wiring and uniform target only a sensor can help.
        b.wiring = from_fn(|i| f64::from(i == 0));
        b.set_state([0.25; 4]);
        close(b.values(), [0.25, 0.94, 0.25, 0.25, 0.25, 0.25]);
        b.review(Probe::Sense, 2);
        close(b.state(), [0.02, 0.02, 0.94, 0.02]);

        // With uneven priors, switch to 1 only when the sensor reports 1.
        b.set_state([0.88, 0.10, 0.01, 0.01]);
        let reviewed = 0.88 * 0.98 + 0.10 * 0.94;
        close(b.values(), [0.88, reviewed, 0.88, 0.88, 0.88, 0.88]);
    }
}
