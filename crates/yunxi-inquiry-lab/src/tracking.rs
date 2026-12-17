//! After the initial experiment, compare fixed and feedback-dependent trust
//! in past experience. A second hypothesis only trusts the primary sensor.
use super::{Agent, Belief, Experience, Memory, Step};
use yunxi_lab::study::adaptation::{SENSE_QUALITY, STEPS, World};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Online,
    Fixed,
    Sensor,
}

#[derive(Default)]
pub(super) struct Diagnostics {
    pub(super) trust: Vec<f64>,
    pub(super) state: Vec<[f64; 4]>,
    pub(super) history: Vec<Experience>,
}

// Given the lamp that actually lit, a failed action only excludes one target.
// Do not treat the other three as individually observed. A hardware test
// informs the common wiring model and cancels from this likelihood ratio.
fn likelihood(state: [f64; 4], e: Experience) -> f64 {
    state
        .into_iter()
        .enumerate()
        .filter(|(i, _)| (*i == usize::from(e.outcome.relay)) == e.outcome.passed)
        .map(|(i, p)| {
            p * e.sense.map_or(1., |r| {
                if i == usize::from(r) {
                    SENSE_QUALITY
                } else {
                    (1. - SENSE_QUALITY) / 3.
                }
            })
        })
        .sum()
}

fn next(weight: f64, learned: [f64; 4], sensor: [f64; 4], e: Experience) -> f64 {
    let a = weight * likelihood(learned, e);
    let b = (1. - weight) * likelihood(sensor, e);
    (0.95 * a + 0.05 * b) / (a + b)
}

pub(super) fn compare(w: &World, agent: &Agent<'_>, mode: Mode) -> (Vec<Step>, Diagnostics) {
    let mut memory = Memory::new(Belief::new(w.archive()));
    let mut weight = if mode == Mode::Sensor { 0. } else { 0.5 };
    let mut steps = Vec::with_capacity(STEPS);
    let mut log = Diagnostics::default();
    for i in 0..STEPS {
        let signal = w.observe(i);
        let (mut b, _) = memory.start(signal, agent);
        let learned = b.state();
        let mut sensor = [(1. - signal.quality) / 3.; 4];
        sensor[usize::from(signal.value)] = signal.quality;
        log.trust.push(weight);
        log.state.push(learned);
        b.set_state(std::array::from_fn(|k| {
            weight * learned[k] + (1. - weight) * sensor[k]
        }));
        let (step, experience) =
            memory.finish(b, signal, agent, |p| w.probe(i, p), |a| w.execute(i, a));
        if mode == Mode::Online {
            weight = next(weight, learned, sensor, experience);
        }
        log.history.push(experience);
        steps.push(step);
    }
    (steps, log)
}

#[cfg(test)]
mod tests;
