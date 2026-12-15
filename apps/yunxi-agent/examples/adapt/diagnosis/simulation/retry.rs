// SPDX-License-Identifier: GPL-3.0-only
//! Mutually exclusive retries before the clock advances. Each uses the same
//! failed command and receipt. Only the backup and audit obtain a new reading.
use super::{Incident, PAST, Probe, SENSE_QUALITY, Signal, World, best, sensor};

impl Incident {
    pub(in crate::diagnosis) fn retry(&self, w: &World) -> [u8; 5] {
        let initial = self.proposal.initial;
        if self.passed() {
            return [initial; 5];
        }
        let posterior = |state| {
            let mut b = self.prior.belief.clone();
            b.set_state(state);
            b.feedback(initial, self.outcome);
            b
        };
        let mut audit = posterior(self.proposal.state);
        let keep = best(&audit.actions()) as u8;
        let reset = posterior(sensor(self.signal));
        let mut reread = reset.clone();
        for value in self.repeats.expect("failed incident") {
            reread.observe(Signal {
                value,
                ..self.signal
            });
        }
        let backup = posterior(sensor(Signal {
            value: w.secondary(PAST),
            quality: SENSE_QUALITY,
        }));

        // Under a single swap the original owner of the emitted lamp is the
        // other affected command. If the mapping held, test the next choice.
        let owner = w
            .original()
            .iter()
            .position(|&r| r == self.outcome.relay)
            .expect("original wiring is a permutation") as u8;
        let probe = if owner == initial { keep } else { owner };
        audit.review(Probe::Test(probe), w.test(PAST, probe));
        [
            keep,
            best(&reread.actions()) as u8,
            best(&backup.actions()) as u8,
            best(&audit.actions()) as u8,
            best(&reset.actions()) as u8,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Model;

    #[test]
    fn retries_use_only_their_own_readings_and_exclude_the_failed_lamp() {
        let model = Model::load().unwrap();
        let mut changed = [false; 5];
        let mut success = false;
        for id in 0..96 {
            let w = World::new(id, id % 2 == 1);
            let event = Incident::new(&w, &model);
            let initial = event.proposal.initial;
            let actions = event.retry(&w);
            if event.passed() {
                success = true;
                assert_eq!(actions, [initial; 5]);
                continue;
            }
            assert!(!actions.contains(&initial));
            for k in [0, 1, 2, 4] {
                // Combine the readings from a uniform prior *before* applying
                // the negative feedback, independently of the order in retry.
                let mut b = event.prior.belief.clone();
                b.set_state([0.25; 4]);
                match k {
                    0 => b.set_state(event.proposal.state),
                    2 => b.review(Probe::Sense, w.secondary(PAST)),
                    _ => {
                        b.observe(event.signal);
                        if k == 1 {
                            for value in event.repeats.unwrap() {
                                b.observe(Signal {
                                    value,
                                    ..event.signal
                                });
                            }
                        }
                    }
                }
                b.feedback(initial, event.outcome);
                assert_eq!(usize::from(actions[k]), best(&b.actions()));
                changed[k] |= actions[k] != actions[0];
            }
        }
        assert!(success && changed[1] && changed[2] && changed[4]);
    }

    #[test]
    fn audit_tests_the_swap_partner_or_the_next_choice() {
        let model = Model::load().unwrap();
        let mut changed = [false; 2];
        // In 6725, testing the ordinary retry instead of the swap partner
        // changes the final command. Most mismatches yield the same choice.
        for id in (0..256).chain([6725]) {
            let w = World::new(id, true);
            let event = Incident::new(&w, &model);
            if event.passed() {
                continue;
            }
            let actions = event.retry(&w);
            let first = event.proposal.initial;
            let mut b = event.prior.belief.clone();
            b.set_state(event.proposal.state);
            b.feedback(first, event.outcome);
            let owner = (0..4)
                .find(|&a| w.original()[a] == event.outcome.relay)
                .unwrap();
            let unchanged = owner == usize::from(first);
            let key = if unchanged { best(&b.actions()) } else { owner } as u8;
            b.review(Probe::Test(key), w.test(PAST, key));
            assert_eq!(usize::from(actions[3]), best(&b.actions()));
            changed[usize::from(unchanged)] |= actions[3] != actions[0];
        }
        assert_eq!(changed, [true; 2]);
    }
}
