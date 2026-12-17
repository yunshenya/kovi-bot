// SPDX-License-Identifier: GPL-3.0-only
//! Sequential synthetic encounters. Only the receipt from a completed encounter
//! can change the prior used at the next device.
pub(crate) mod blind;
mod history;
mod network;
pub(crate) mod recall;
mod review;
use super::super::Record;
use super::{
    Context, Decision, Guard, Incident, Model, PRICES, Policy, Prices, Result, Strategy, World,
    load_guard, record,
};
use history::{History, Snapshot};
use network::Adaptive;
use review::Review;
use serde::Serialize;
use std::io::Write;

#[derive(Serialize)]
struct Encounter {
    stream: u32,
    tick: u32,
    world: u64,
    phase: &'static str,
    family: &'static str,
    passed: bool,
    expected: u8,
    emitted: u8,
    #[serde(flatten)]
    record: Option<Record>,
}

pub(crate) fn generate(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    let model = Model::load()?;
    for stream in 0..streams {
        for tick in 0..96 {
            let (world, phase, w) = World::sequence(seed, stream, tick, false);
            let event = Incident::begin(&w, &model);
            let passed = event.passed();
            let (expected, emitted) = event.receipt();
            let record = (!passed).then(|| record(&w, &model, &event, event.context(w.original())));
            let row = Encounter {
                stream,
                tick,
                world,
                phase,
                family: w.family(),
                passed,
                expected,
                emitted,
                record,
            };
            serde_json::to_writer(&mut *out, &row)?;
            writeln!(out)?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct Choice {
    #[serde(flatten)]
    decision: Decision,
    prediction: u8,
    confidence: f64,
    actions: [u8; 5],
}

#[derive(Serialize)]
struct Reviewed {
    cause: Option<u8>,
}

#[derive(Serialize)]
struct Run {
    prices: Prices,
    dynamic: Choice,
    reset: Choice,
    no_local: Choice,
    planned: Choice,
    guarded: Choice,
    #[serde(skip_serializing_if = "Option::is_none")]
    second_opinion: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewed: Option<Reviewed>,
}

#[derive(Serialize)]
struct Scored {
    #[serde(flatten)]
    encounter: Encounter,
    prior: Snapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    runs: Option<[Run; 3]>,
}

struct Policies {
    net: Adaptive,
    previous: Box<Policy>,
    guard: Guard,
}

impl Policies {
    fn load() -> Result<Self> {
        Ok(Self {
            net: Adaptive::decode(
                include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/drift/model.json"
                )),
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/drift/model.sha256"
                )),
            )?,
            previous: Box::new(Policy::load()?),
            guard: load_guard()?,
        })
    }

    fn decide(
        &self,
        c: &Context,
        prices: Prices,
        state: Snapshot,
        read: impl FnMut(usize) -> u8,
    ) -> (Decision, u8, f64) {
        self.select(&self.net, c, prices, state.features(), read)
    }

    fn select<O>(
        &self,
        net: &Adaptive<O>,
        c: &Context,
        prices: Prices,
        state: [f64; 6],
        mut read: impl FnMut(usize) -> u8,
    ) -> (Decision, u8, f64) {
        let mut evidence = [None; 3];
        let mut path = Vec::new();
        let mut mask = 0;
        for step in 0..2 {
            let gains = net.values(&c.features(evidence), &state, (step == 0).then_some(prices));
            let Some(channel) = self.previous.frozen.decide(gains, prices, mask) else {
                break;
            };
            evidence[channel as usize] = Some(read(channel as usize));
            path.push(channel);
            mask |= 1 << channel;
        }
        let (prediction, confidence) = net.diagnosis(&c.features(evidence), &state);
        let cause = (net.threshold < 1. && confidence >= net.threshold).then_some(prediction);
        (
            Decision {
                path,
                evidence,
                cause,
            },
            prediction,
            confidence,
        )
    }

    fn run(
        &self,
        w: &World,
        event: &Incident,
        model: &Model,
        c: &Context,
        prior: Snapshot,
    ) -> [Run; 3] {
        let reset = History::new(&self.net.observer).snapshot(&self.net.observer);
        let no_local = Snapshot {
            local: reset.local,
            ..prior
        };
        let read = |i| c.read(w, i);
        let finish = |(decision, prediction, confidence): (Decision, u8, f64)| {
            let [obs, cross, test] = decision.evidence;
            let actions = event.continuation(w, model, obs, cross, test.map(|r| (c.test, r)));
            Choice {
                decision,
                prediction,
                confidence,
                actions,
            }
        };
        [PRICES[0], PRICES[2], [3, 55, 24]].map(|prices| {
            let old = |guard| {
                let d = self
                    .previous
                    .decide_with_guard(c, prices, Strategy::Planned, guard, read);
                let estimate = self.previous.estimate(&c.features(d.evidence));
                let p = estimate.posterior;
                let k = (1..15).fold(0, |a, b| if p[b] > p[a] { b } else { a });
                finish((d, k as u8 + 1, estimate.trust))
            };
            Run {
                prices,
                dynamic: finish(self.decide(c, prices, prior, read)),
                reset: finish(self.decide(c, prices, reset, read)),
                no_local: finish(self.decide(c, prices, no_local, read)),
                planned: old(None),
                guarded: old(Some(&self.guard)),
                second_opinion: None,
                reviewed: None,
            }
        })
    }
}

pub(crate) fn evaluate(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    score(out, seed, streams, true, None)
}

pub(crate) fn practice(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    score(out, seed, streams, false, None)
}

pub(crate) fn reviewed(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    let table = Review::decode(
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/drift/review.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/drift/review.sha256"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/drift/model.sha256"
        )),
    )?;
    score(out, seed, streams, true, Some(&table))
}

fn score(
    out: &mut impl Write,
    seed: u32,
    streams: u32,
    held: bool,
    review: Option<&Review>,
) -> Result<()> {
    let model = Model::load()?;
    let p = Policies::load()?;
    let filter = &p.net.observer;
    for stream in 0..streams {
        let mut memory = History::new(filter);
        for tick in 0..96 {
            let prior = memory.snapshot(filter);
            let (world, phase, w) = World::sequence(seed, stream, tick, held);
            let event = Incident::begin(&w, &model);
            let passed = event.passed();
            let (expected, emitted) = event.receipt();
            let (runs, record) = if passed {
                (None, None)
            } else {
                let c = event.context(w.original());
                let mut runs = p.run(&w, &event, &model, &c, prior);
                if !held || review.is_some() {
                    for run in &mut runs {
                        let x = c.features(run.dynamic.decision.evidence);
                        let (_, posterior) = p.previous.frozen.infer(&x);
                        let best =
                            (1..15).fold(0, |a, b| if posterior[b] > posterior[a] { b } else { a });
                        let second = best as u8 + 1;
                        run.second_opinion = Some(second);
                        run.reviewed = review.map(|table| Reviewed {
                            cause: run.dynamic.decision.cause.filter(|&label| {
                                table.accepts(
                                    prior.learning,
                                    label == second,
                                    run.dynamic.confidence,
                                )
                            }),
                        });
                    }
                }
                (Some(runs), Some(record(&w, &model, &event, c)))
            };
            let encounter = Encounter {
                stream,
                tick,
                world,
                phase,
                family: w.family(),
                passed,
                expected,
                emitted,
                record,
            };
            serde_json::to_writer(
                &mut *out,
                &Scored {
                    encounter,
                    prior,
                    runs,
                },
            )?;
            writeln!(out)?;
            // Initial receipts are common to all policies, including abstention.
            // No branch labels, later actions or change points feed this learner.
            memory.advance(filter, passed, expected != emitted);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
