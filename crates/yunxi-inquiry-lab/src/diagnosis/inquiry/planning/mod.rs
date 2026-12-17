// SPDX-License-Identifier: GPL-3.0-only
//! A fitted two-stage decision. Counterfactual trajectories are recorded only
//! after all live policies have finished their evidence purchases.
pub(crate) mod drift;
mod guard;
mod network;
use super::{
    Context, Evidence, Incident, Model, Result, Row, World,
    evaluate::{PRICES, diverse_net},
    network::Network,
    policy::{Mode, choose},
    record, trials,
};
use guard::Guard;
use network::Planner;
use serde::Serialize;
use std::io::Write;

type Prices = [u16; 3];

struct Policy {
    frozen: Network,
    planner: Planner,
}

#[derive(Serialize)]
struct Estimate {
    posterior: [f64; 15],
    legacy: [f64; 3],
    trust: f64,
    gain: [f64; 3],
}

#[derive(Serialize)]
struct Decision {
    path: Vec<u8>,
    evidence: Evidence,
    cause: Option<u8>,
}

#[derive(Clone, Copy, PartialEq)]
enum Strategy {
    Planned,
    Myopic,
    Unguarded,
    Frozen,
}

impl Policy {
    fn load() -> Result<Self> {
        Ok(Self {
            frozen: diverse_net()?,
            planner: Planner::decode(
                include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/planning/model.json"
                )),
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/planning/model.sha256"
                )),
            )?,
        })
    }

    fn estimate(&self, x: &[f64; 32]) -> Estimate {
        let (legacy, posterior) = self.frozen.infer(x);
        Estimate {
            posterior,
            legacy,
            trust: self.planner.trust(x, posterior),
            gain: self.planner.gain(x),
        }
    }

    fn decide(
        &self,
        c: &Context,
        prices: Prices,
        strategy: Strategy,
        read: impl FnMut(usize) -> u8,
    ) -> Decision {
        self.decide_with_guard(c, prices, strategy, None, read)
    }

    fn decide_with_guard(
        &self,
        c: &Context,
        prices: Prices,
        strategy: Strategy,
        guard: Option<&Guard>,
        mut read: impl FnMut(usize) -> u8,
    ) -> Decision {
        let mut evidence = [None; 3];
        let mut path = Vec::new();
        let x = c.features(evidence);
        let initial = self.estimate(&x);
        let extra = if strategy == Strategy::Myopic {
            [0.; 3]
        } else {
            self.planner.option(&x, prices)
        };
        let reserve = if strategy == Strategy::Unguarded {
            0.
        } else {
            self.planner.reserve() * (1. - initial.trust)
        };
        // The option target already pays for the contingent second probe.
        // Charge the first price only here. No possible reading is visible.
        let first = std::array::from_fn(|i| initial.gain[i] + extra[i].max(0.) - reserve);
        if let Some(i) = self.frozen.decide(first, prices, 0)
            && guard.is_none_or(|g| {
                let j = usize::from(i);
                g.allows(i, first[j] - f64::from(prices[j]) / 100.)
            })
        {
            evidence[i as usize] = Some(read(i as usize));
            path.push(i);
            let next = if strategy == Strategy::Frozen {
                initial.gain
            } else {
                self.planner.gain(&c.features(evidence))
            };
            if let Some(j) = self.frozen.decide(next, prices, 1 << i) {
                evidence[j as usize] = Some(read(j as usize));
                path.push(j);
            }
        }
        let after = self.estimate(&c.features(evidence));
        let threshold = self.planner.threshold();
        let accepted = guard.map_or_else(
            || threshold < 1. && after.trust >= threshold,
            |g| g.accepts(x[3] != 0., after.trust),
        );
        let cause = accepted.then(|| {
            let p = after.posterior;
            (1..p.len()).fold(0, |a, b| if p[b] > p[a] { b } else { a }) as u8 + 1
        });
        Decision {
            path,
            evidence,
            cause,
        }
    }
}

#[derive(Serialize)]
struct Cautious {
    decision: Decision,
    actions: [u8; 5],
}

#[derive(Serialize)]
struct Run {
    #[serde(skip_serializing_if = "Option::is_none")]
    cautious: Option<Cautious>,
    prices: Prices,
    option: [f64; 3],
    decision: Decision,
    actions: [u8; 5],
    myopic: Vec<u8>,
    unguarded: Vec<u8>,
    frozen: Vec<u8>,
    legacy: Vec<u8>,
}

#[derive(Serialize)]
struct Study {
    runs: Vec<Run>,
    free: Vec<u8>,
    free_option: [f64; 3],
    scores: [Estimate; 7],
}

#[derive(Serialize)]
struct Scored {
    #[serde(flatten)]
    row: Row,
    #[serde(flatten)]
    study: Option<Study>,
}

fn execute(
    w: &World,
    event: &Incident,
    c: &Context,
    p: &Policy,
    model: &Model,
    prices: Prices,
) -> Run {
    let read = |i| c.read(w, i);
    let decision = p.decide(c, prices, Strategy::Planned, read);
    let [obs, cross, test] = decision.evidence;
    let actions = event.continuation(w, model, obs, cross, test.map(|r| (c.test, r)));
    Run {
        cautious: None,
        prices,
        option: p.planner.option(&c.features([None; 3]), prices),
        decision,
        actions,
        myopic: p.decide(c, prices, Strategy::Myopic, read).path,
        unguarded: p.decide(c, prices, Strategy::Unguarded, read).path,
        frozen: p.decide(c, prices, Strategy::Frozen, read).path,
        legacy: choose(&p.frozen, c, prices, Mode::Adaptive, read).path,
    }
}

fn load_guard() -> Result<Guard> {
    Guard::decode(
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/planning/guard.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/planning/guard.sha256"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/planning/model.sha256"
        )),
    )
}

pub(crate) fn evaluate(
    out: &mut impl Write,
    seed: u32,
    blocks: u32,
    practice: bool,
    guarded: bool,
) -> Result<()> {
    let guard = guarded.then(load_guard).transpose()?;
    let model = Model::load()?;
    let p = Policy::load()?;
    for (world, split, w) in trials(seed, blocks, !practice) {
        let w = if practice { World::practice(world) } else { w };
        let event = Incident::begin(&w, &model);
        let passed = event.passed();
        let (record, study) = if passed {
            (None, None)
        } else {
            let c = event.context(w.original());
            let runs = PRICES
                .into_iter()
                .chain([[3, 55, 24]])
                .map(|prices| {
                    let mut run = execute(&w, &event, &c, &p, &model, prices);
                    if let Some(g) = &guard {
                        let decision =
                            p.decide_with_guard(&c, prices, Strategy::Planned, Some(g), |i| {
                                c.read(&w, i)
                            });
                        let [obs, cross, test] = decision.evidence;
                        let actions =
                            event.continuation(&w, &model, obs, cross, test.map(|r| (c.test, r)));
                        run.cautious = Some(Cautious { decision, actions });
                    }
                    run
                })
                .collect();
            let free = p
                .decide(&c, [0; 3], Strategy::Planned, |i| c.read(&w, i))
                .path;
            let free_option = p.planner.option(&c.features([None; 3]), [0; 3]);
            let record = record(&w, &model, &event, c);
            let scores = std::array::from_fn(|i| p.estimate(&record.x[i]));
            (
                Some(record),
                Some(Study {
                    runs,
                    free,
                    free_option,
                    scores,
                }),
            )
        };
        let row = Row {
            world,
            split,
            family: w.family(),
            passed,
            record,
        };
        serde_json::to_writer(&mut *out, &Scored { row, study })?;
        writeln!(out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
