//! The policy receives observations and completed transitions, never the world.
use super::belief::Belief;
use serde::Serialize;
use yunxi_lab::study::adaptation::{Outcome, Probe, Signal};

pub(super) const COST: f64 = 0.08;
pub(super) const WINDOW: usize = 6;
pub(super) type Estimate<'a> = dyn Fn([f64; 4], Signal, &[Experience], usize) -> [f64; 4] + 'a;

#[derive(Clone, Copy, Serialize)]
pub(super) struct Experience {
    pub(super) signal: Signal,
    pub(super) sense: Option<u8>,
    pub(super) outcome: Outcome,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Review {
    Value,
    Never,
    Sense,
    Test,
}

#[derive(Serialize)]
pub(super) struct Initial {
    pub(super) initial: u8,
    pub(super) confidence: f64,
    pub(super) state: [f64; 4],
    pub(super) review: u8,
}

pub(super) fn best(values: &[f64]) -> usize {
    // Treat floating-point noise as a tie and prefer the earlier (cheaper) option.
    (1..values.len()).fold(0, |a, b| if values[b] > values[a] + 1e-12 { b } else { a })
}

impl Initial {
    pub(super) fn commit(belief: &Belief, mode: Review) -> Self {
        let scores = belief.actions();
        let initial = best(&scores);
        let review = match mode {
            Review::Never => 0,
            Review::Sense => 1,
            Review::Test => 2 + best(&belief.values()[2..]),
            Review::Value => {
                let mut values = belief.values();
                for v in &mut values[1..] {
                    *v -= COST;
                }
                best(&values)
            }
        };
        Self {
            initial: initial as u8,
            confidence: scores[initial].clamp(0., 1.),
            state: belief.state(),
            review: review as u8,
        }
    }

    pub(super) fn probe(&self) -> Option<Probe> {
        match self.review {
            0 => None,
            1 => Some(Probe::Sense),
            2..=5 => Some(Probe::Test(self.review - 2)),
            _ => unreachable!(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct Step {
    #[serde(flatten)]
    pub(super) initial: Initial,
    pub(super) action: u8,
    pub(super) passed: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Feedback {
    Immediate,
    Delayed,
    Hidden,
}

pub(super) struct Agent<'a> {
    pub(super) estimator: Option<&'a Estimate<'a>>,
    pub(super) mode: Review,
    pub(super) memory: Feedback,
    pub(super) window: usize,
}

impl Agent<'_> {
    pub(super) fn baseline() -> Self {
        Self {
            estimator: None,
            mode: Review::Value,
            memory: Feedback::Immediate,
            window: WINDOW,
        }
    }
}

#[derive(Clone, Copy)]
struct Transition {
    experience: Experience,
    review: Option<(Probe, u8)>,
    action: u8,
}

// Keep the statistical prior independent of neural corrections. All updates,
// including reviews made by this policy, are replayed at their original times.
impl Transition {
    fn update(self, b: &mut Belief, visible: bool) {
        b.observe(self.experience.signal);
        if let Some((probe, answer)) = self.review {
            b.review(probe, answer);
        }
        if visible {
            b.feedback(self.action, self.experience.outcome);
        }
        b.advance();
    }
}

pub(super) struct Memory {
    prior: Belief,
    pending: Vec<Transition>,
    history: Vec<Experience>,
}

impl Memory {
    pub(super) fn new(prior: Belief) -> Self {
        Self {
            prior,
            pending: vec![],
            history: vec![],
        }
    }

    pub(super) fn start(&self, signal: Signal, agent: &Agent<'_>) -> (Belief, [f64; 4]) {
        let mut b = self.prior.clone();
        for old in &self.pending {
            old.update(&mut b, false);
        }
        b.observe(signal);
        let raw = b.state();
        if let Some(estimate) = agent.estimator {
            // The most recent available result can itself be several ticks old.
            let lag = self.pending.len();
            let begin = self
                .history
                .len()
                .saturating_sub(agent.window.saturating_sub(lag));
            b.set_state(estimate(raw, signal, &self.history[begin..], lag));
        }
        (b, raw)
    }

    pub(super) fn act(
        &mut self,
        signal: Signal,
        agent: &Agent<'_>,
        probe: impl FnOnce(Probe) -> u8,
        execute: impl FnOnce(u8) -> Outcome,
    ) -> (Step, [f64; 4], Experience) {
        let (belief, raw) = self.start(signal, agent);
        let (step, experience) = self.finish(belief, signal, agent, probe, execute);
        (step, raw, experience)
    }

    pub(super) fn finish(
        &mut self,
        mut belief: Belief,
        signal: Signal,
        agent: &Agent<'_>,
        probe: impl FnOnce(Probe) -> u8,
        execute: impl FnOnce(u8) -> Outcome,
    ) -> (Step, Experience) {
        let initial = Initial::commit(&belief, agent.mode);
        let review = initial.probe().map(|p| (p, probe(p)));
        if let Some((p, answer)) = review {
            belief.review(p, answer);
        }
        let action = best(&belief.actions()) as u8;
        let outcome = execute(action);
        let sense = review.and_then(|(p, answer)| (p == Probe::Sense).then_some(answer));
        let experience = Experience {
            signal,
            sense,
            outcome,
        };
        let transition = Transition {
            experience,
            review,
            action,
        };
        match agent.memory {
            Feedback::Hidden => transition.update(&mut self.prior, false),
            Feedback::Immediate | Feedback::Delayed => {
                self.pending.push(transition);
                let delay = if matches!(agent.memory, Feedback::Delayed) {
                    2
                } else {
                    0
                };
                if self.pending.len() > delay {
                    let available = self.pending.remove(0);
                    available.update(&mut self.prior, true);
                    self.history.push(available.experience);
                }
            }
        }
        (
            Step {
                initial,
                action,
                passed: outcome.passed,
            },
            experience,
        )
    }
}

#[cfg(test)]
mod tests;
