//! Reuse the frozen primary estimator. Only the recorder can choose a repair
//! mask for a counterfactual replay of the failed command.
mod continuation;
mod retry;
use super::super::{
    belief::Belief,
    inference::Model,
    policy::{Experience, Initial, Review, WINDOW, best},
};
use serde::Serialize;
use yunxi_lab::study::{
    adaptation::{Outcome, Probe, Receipt, SENSE_QUALITY, Signal},
    diagnosis::{FUTURE, PAST, World},
};

#[derive(Clone)]
struct Controller {
    belief: Belief,
    history: Vec<Experience>,
}

#[derive(Clone, Copy, PartialEq)]
enum Strategy {
    Keep,
    Reread,
    Backup,
    Audit,
    Rethink,
}

impl Controller {
    fn new(original: [u8; 4]) -> Self {
        let archive = std::array::from_fn::<_, 4, _>(|i| Receipt {
            action: i as u8,
            relay: original[i],
            quality: 1.,
            age: 1,
        });
        Self {
            belief: Belief::new(&archive),
            history: vec![],
        }
    }

    fn estimate(&self, model: &Model, signal: Signal, reset: bool) -> Belief {
        let mut b = self.belief.clone();
        b.observe(signal);
        if reset {
            b.set_state(sensor(signal));
        } else {
            let start = self.history.len().saturating_sub(WINDOW);
            b.set_state(model.estimate(b.state(), signal, &self.history[start..], 0));
        }
        b
    }

    fn finish(&mut self, signal: Signal, probe: Option<(Probe, u8)>, action: u8, outcome: Outcome) {
        self.belief.observe(signal);
        if let Some((p, r)) = probe {
            self.belief.review(p, r);
        }
        self.belief.feedback(action, outcome);
        self.belief.advance();
        let sense = probe.and_then(|(p, v)| (p == Probe::Sense).then_some(v));
        self.history.push(Experience {
            signal,
            sense,
            outcome,
        });
    }

    fn step(&mut self, w: &World, t: usize, model: &Model, mode: Strategy) -> (u8, bool, u8) {
        let signal = w.observe(t, 0);
        let mut b = self.estimate(model, signal, false);
        if mode == Strategy::Rethink {
            let raw = sensor(signal);
            let learned = b.state();
            b.set_state(std::array::from_fn(|i| 0.5 * (raw[i] + learned[i])));
        }
        let initial = Initial::commit(&b, Review::Value);
        let mut extra = None;
        let mut used = signal;
        let cost = match mode {
            Strategy::Backup => {
                // Replace the distrusted channel entirely, including the input
                // retained for future inference. Never read it a second time.
                used = Signal {
                    value: w.secondary(t),
                    quality: SENSE_QUALITY,
                };
                b = self.estimate(model, used, true);
                8
            }
            Strategy::Reread => {
                let second = Signal {
                    value: w.reread(t),
                    ..signal
                };
                b.observe(second);
                self.belief.observe(second);
                8
            }
            _ if initial.review != 0 => {
                let p = initial.probe().expect("nonzero review");
                let v = match p {
                    Probe::Sense => w.secondary(t),
                    Probe::Test(a) => w.test(t, a),
                };
                b.review(p, v);
                extra = Some((p, v));
                8
            }
            _ => 0,
        };
        let action = best(&b.actions()) as u8;
        let outcome = w.execute(t, action, 0);
        self.finish(used, extra, action, outcome);
        (action, outcome.passed, cost)
    }
}

fn sensor(s: Signal) -> [f64; 4] {
    let mut p = [(1. - s.quality) / 3.; 4];
    p[usize::from(s.value)] = s.quality;
    p
}

pub(super) struct Incident {
    prior_log: Vec<Experience>,
    prior: Controller,
    signal: Signal,
    proposal: Initial,
    predicted: u8,
    outcome: Outcome,
    repeats: Option<[u8; 2]>,
}

#[derive(Default, Serialize)]
pub(super) struct Branch {
    hits: u8,
    cost: u8,
    actions: [u8; FUTURE],
}

impl Incident {
    pub(super) fn new(w: &World, model: &Model) -> Self {
        let mut incident = Self::begin(w, model);
        incident.repeats = (!incident.passed()).then(|| w.repeats());
        incident
    }

    pub(super) fn begin(w: &World, model: &Model) -> Self {
        let original = w.original();
        let mut prior = Controller::new(original);
        for t in 0..PAST {
            prior.step(w, t, model, Strategy::Keep);
        }
        let prior_log = prior.history.clone();
        for _ in 0..w.gap() {
            prior.belief.advance();
        }
        if w.gap() >= WINDOW {
            prior.history.clear();
        }
        let signal = w.observe(PAST, 0);
        let b = prior.estimate(model, signal, false);
        let proposal = Initial::commit(&b, Review::Never);
        let predicted = original[usize::from(proposal.initial)];
        let outcome = w.execute(PAST, proposal.initial, 0);
        Self {
            prior_log,
            prior,
            signal,
            proposal,
            predicted,
            outcome,
            repeats: None,
        }
    }

    pub(super) fn context(&self, original: [u8; 4]) -> super::inquiry::Context {
        assert!(self.repeats.is_none() && !self.passed());
        let last = self.prior_log.last().expect("warm history");
        let mut belief = self.prior.belief.clone();
        belief.set_state(self.proposal.state);
        belief.feedback(self.initial(), self.outcome);
        let owner = original
            .iter()
            .position(|&r| r == self.outcome.relay)
            .unwrap() as u8;
        // Test the other command implicated by a swap. When the old mapping
        // still agrees, test the command we would otherwise try next.
        let test = if owner == self.initial() {
            best(&belief.actions()) as u8
        } else {
            owner
        };
        super::inquiry::Context {
            original,
            test,
            initial: self.initial(),
            emitted: self.outcome.relay,
            raw: self.signal.value,
            quality: self.signal.quality,
            confidence: self.proposal.confidence,
            state: self.proposal.state,
            expired: self.prior.history.is_empty(),
            last: last.outcome.relay,
            last_raw: last.signal.value,
            last_pass: last.outcome.passed,
            successes: self.prior_log.iter().filter(|e| e.outcome.passed).count() as u8,
        }
    }

    pub(super) fn receipt(&self) -> (u8, u8) {
        (self.predicted, self.outcome.relay)
    }

    pub(super) fn passed(&self) -> bool {
        self.outcome.passed
    }

    pub(super) fn initial(&self) -> u8 {
        self.proposal.initial
    }

    pub(super) fn features(&self) -> [f64; 20] {
        let raw = self.signal.value;
        let emitted = self.outcome.relay;
        let top = best(&self.proposal.state) as u8;
        let last = self.prior_log.last().expect("warm history");
        let Some([a, b]) = self.repeats else {
            // Successful decisions have no diagnostic row in either learner.
            return [0.; 20];
        };
        let eq = |x, y| f64::from(x == y);
        let frac = |matches: fn(&Experience) -> bool| {
            self.prior_log.iter().filter(|e| matches(e)).count() as f64 / PAST as f64
        };
        [
            self.proposal.confidence,
            self.signal.quality,
            self.proposal.state[usize::from(raw)],
            self.proposal.state[usize::from(emitted)],
            eq(raw, top),
            eq(self.predicted, emitted),
            eq(raw, emitted),
            eq(top, emitted),
            eq(last.outcome.relay, emitted),
            eq(last.outcome.relay, raw),
            f64::from(last.outcome.passed),
            eq(last.signal.value, raw),
            eq(a, b),
            (eq(a, raw) + eq(b, raw)) / 2.,
            (eq(a, top) + eq(b, top)) / 2.,
            (eq(a, emitted) + eq(b, emitted)) / 2.,
            (eq(a, last.outcome.relay) + eq(b, last.outcome.relay)) / 2.,
            frac(|e| e.outcome.passed),
            f64::from(self.prior.history.is_empty()),
            frac(|e| e.outcome.relay == e.signal.value),
        ]
    }

    pub(super) fn fixes(&self, w: &World, model: &Model) -> u16 {
        let mut mask = 0;
        for edit in 0..16 {
            let s = w.observe(PAST, edit);
            let b = self.prior.estimate(model, s, edit & 8 != 0);
            if w.execute(PAST, best(&b.actions()) as u8, edit).passed {
                mask |= 1 << edit;
            }
        }
        mask
    }

    pub(super) fn follow(&self, w: &World, model: &Model, k: usize) -> Branch {
        let mode = [
            Strategy::Keep,
            Strategy::Reread,
            Strategy::Backup,
            Strategy::Audit,
            Strategy::Rethink,
        ][k];
        let mut controller = self.prior.clone();
        if mode == Strategy::Audit {
            // Clear the old wiring prior but retain the target distribution.
            let target = controller.belief.state();
            controller.belief = Belief::new(&[]);
            controller.belief.set_state(target);
        }
        controller.finish(self.signal, None, self.proposal.initial, self.outcome);
        let mut branch = Branch::default();
        for (i, item) in branch.actions.iter_mut().enumerate() {
            let (a, passed, cost) = controller.step(w, PAST + 1 + i, model, mode);
            *item = a;
            branch.hits += u8::from(passed);
            branch.cost += cost;
        }
        branch
    }
}

#[cfg(test)]
mod tests;
