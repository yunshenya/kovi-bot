// SPDX-License-Identifier: GPL-3.0-only
//! Compare paid evidence under one fixed retry and follow-up controller.
use super::{
    Controller, Experience, FUTURE, Incident, Model, PAST, Probe, SENSE_QUALITY, Signal, World,
    best, sensor,
};

impl Incident {
    // Only the evidence actually acquired is available at this point.
    fn informed(
        &self,
        observation: Option<u8>,
        cross: Option<u8>,
        experiment: Option<(u8, u8)>,
    ) -> Controller {
        let mut c = self.prior.clone();
        let b = &mut c.belief;
        // An independent reading replaces the potentially stale target prior.
        // Retain the negative feedback even if that reading is itself wrong.
        b.set_state(cross.map_or(self.proposal.state, |value| {
            sensor(Signal {
                value,
                quality: SENSE_QUALITY,
            })
        }));
        b.feedback(self.initial(), self.outcome);
        if let Some(value) = observation {
            b.observe(Signal {
                value,
                ..self.signal
            });
        }
        if let Some((action, relay)) = experiment {
            b.review(Probe::Test(action), relay);
        }
        c
    }

    pub(in crate::diagnosis) fn continuation(
        &self,
        w: &World,
        model: &Model,
        observation: Option<u8>,
        cross: Option<u8>,
        experiment: Option<(u8, u8)>,
    ) -> [u8; FUTURE + 1] {
        assert!(!self.passed());
        let mut c = self.informed(observation, cross, experiment);
        let mut actions = [0; FUTURE + 1];
        actions[0] = best(&c.belief.actions()) as u8;
        let outcome = w.execute(PAST, actions[0], 0);
        // One history entry per tick. Both receipts condition the belief,
        // but no time elapses and the initial signal is not counted twice.
        c.belief.feedback(actions[0], outcome);
        c.belief.advance();
        c.history.push(Experience {
            signal: self.signal,
            sense: cross,
            outcome,
        });

        for (i, action) in actions.iter_mut().enumerate().skip(1) {
            let t = PAST + i;
            let signal = w.observe(t, 0);
            let mut b = c.estimate(model, signal, false);
            let raw = sensor(signal);
            let learned = b.state();
            b.set_state(std::array::from_fn(|j| 0.5 * (raw[j] + learned[j])));
            *action = best(&b.actions()) as u8;
            c.finish(signal, None, *action, w.execute(t, *action, 0));
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::WINDOW;

    #[test]
    fn paid_evidence_updates_the_failed_snapshot_once() {
        let model = Model::load().unwrap();
        let mut failures = 0;
        for id in 0..16 {
            let w = World::new(id, id % 2 == 1);
            let event = Incident::begin(&w, &model);
            if event.passed() {
                continue;
            }
            failures += 1;
            assert!(event.repeats.is_none());
            let probe = (event.initial() + 1) % 4;
            for mask in 0..7 {
                let read = (mask & 1 != 0).then_some((event.signal.value + 1) % 4);
                let cross = (mask & 2 != 0).then_some((event.outcome.relay + (mask & 1)) % 4);
                let test = (mask & 4 != 0).then(|| (probe, w.test(PAST, probe)));
                let c = event.informed(read, cross, test);
                // Reconstruct by conditioning on the failure last, including
                // the case in which the independent reading contradicts it.
                let mut b = event.prior.belief.clone();
                b.set_state(event.proposal.state);
                if let Some(backup) = cross {
                    b.set_state([0.25; 4]);
                    b.review(Probe::Sense, backup);
                }
                if let Some(value) = read {
                    b.observe(Signal {
                        value,
                        ..event.signal
                    });
                }
                if let Some((a, r)) = test {
                    b.review(Probe::Test(a), r);
                }
                b.feedback(event.initial(), event.outcome);
                assert_eq!(c.history.len(), event.prior.history.len());
                for (x, y) in c
                    .belief
                    .state()
                    .into_iter()
                    .zip(b.state())
                    .chain(c.belief.actions().into_iter().zip(b.actions()))
                {
                    assert!((x - y).abs() < 1e-12, "world {id}, evidence {mask}");
                }
            }
        }
        assert!(failures > 0);
    }

    #[test]
    fn retry_and_future_actions_track_received_evidence_and_executed_commands() {
        let model = Model::load().unwrap();
        let mut changed = [[false; 2]; 3];
        for id in 0..64 {
            let w = World::new(id, id % 2 == 1);
            let event = Incident::begin(&w, &model);
            if event.passed() {
                continue;
            }
            let stop = event.continuation(&w, &model, None, None, None);
            let probe = (event.initial() + 1) % 4;
            for mask in 0..7u8 {
                let read = (mask & 1 != 0).then(|| w.reread(PAST));
                let cross = (mask & 2 != 0).then(|| w.secondary(PAST));
                let test = (mask & 4 != 0).then(|| (probe, w.test(PAST, probe)));
                let actions = event.continuation(&w, &model, read, cross, test);
                if mask.is_power_of_two() {
                    let delta = &mut changed[mask.trailing_zeros() as usize];
                    delta[0] |= actions[0] != stop[0];
                    delta[1] |= actions[1..] != stop[1..];
                }

                let Controller {
                    mut belief,
                    mut history,
                } = event.informed(read, cross, test);
                assert_eq!(actions[0] as usize, best(&belief.actions()));
                assert_ne!(actions[0], event.initial());
                for i in 0..FUTURE {
                    let t = PAST + i;
                    let outcome = w.execute(t, actions[i], 0);
                    history.push(Experience {
                        signal: w.observe(t, 0),
                        sense: if i == 0 { cross } else { None },
                        outcome,
                    });
                    belief.feedback(actions[i], outcome);
                    belief.advance();
                    let next = w.observe(t + 1, 0);
                    belief.observe(next);
                    let recent = &history[history.len().saturating_sub(WINDOW)..];
                    let estimate = model.estimate(belief.state(), next, recent, 0);
                    let mut choice = belief.clone();
                    let raw = sensor(next);
                    choice.set_state(std::array::from_fn(|k| (estimate[k] + raw[k]) / 2.));
                    assert_eq!(
                        actions[i + 1] as usize,
                        best(&choice.actions()),
                        "world {id}, evidence {mask}, tick {t}"
                    );
                }
            }
        }
        assert_eq!(changed, [[true; 2]; 3]);
    }
}
