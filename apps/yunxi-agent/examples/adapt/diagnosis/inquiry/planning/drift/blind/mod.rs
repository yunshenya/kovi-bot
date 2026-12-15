// SPDX-License-Identifier: GPL-3.0-only
//! The lab keeps the change schedule on the recording side of the boundary.
use super::{Incident, Model, Record, Result, World, record};
use serde::Serialize;
use std::io::Write;

#[derive(Serialize)]
struct Event {
    stream: u32,
    tick: u32,
    world: u64,
    from_id: u8,
    to_id: u8,
    mix: f64,
    family: &'static str,
    expected: u8,
    emitted: u8,
    passed: bool,
    #[serde(flatten)]
    record: Option<Record>,
}

pub(crate) fn generate(out: &mut impl Write, seed: u32, streams: u32, compact: bool) -> Result<()> {
    let model = Model::load()?;
    for stream in 0..streams {
        for tick in 0..180 {
            let (world, from_id, to_id, mix, w) = World::hidden(seed, stream, tick, false);
            let event = Incident::begin(&w, &model);
            let (expected, emitted) = event.receipt();
            let passed = event.passed();
            let record = (!compact && !passed)
                .then(|| record(&w, &model, &event, event.context(w.original())));
            serde_json::to_writer(
                &mut *out,
                &Event {
                    stream,
                    tick,
                    world,
                    from_id,
                    to_id,
                    mix,
                    family: w.family(),
                    expected,
                    emitted,
                    passed,
                    record,
                },
            )?;
            writeln!(out)?;
        }
    }
    Ok(())
}

mod budget;
mod observer;

use super::{Adaptive, Choice, Context, Decision, History as Drift, PRICES, Policies, Prices};
use budget::Budget;
use observer::{History, Observer, Snapshot};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Learned {
    context: Observer,
    budget: Budget,
}

#[derive(Serialize)]
struct Paid {
    before: u16,
    after: u16,
    premium: u16,
    #[serde(flatten)]
    choice: Choice,
}

#[derive(Serialize)]
struct Run {
    prices: Prices,
    adaptive: Paid,
    local: Paid,
    slow: Paid,
    reset: Paid,
    greedy: Paid,
    drift: Paid,
}

#[derive(Serialize)]
struct Scored {
    #[serde(flatten)]
    event: Event,
    snapshot: Snapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    runs: Option<[Run; 3]>,
}

struct Accounts {
    prices: Prices,
    cash: [u16; 6],
}

impl Accounts {
    fn new(prices: Prices, limit: u16) -> Self {
        Self {
            prices,
            cash: [limit; 6],
        }
    }
}

struct Study {
    controller: Model,
    net: Adaptive<Learned>,
    old: Policies,
}

struct Failure<'a> {
    world: &'a World,
    incident: &'a Incident,
    context: &'a Context,
    snapshot: Snapshot,
    drift: [f64; 6],
    future_devices: u32,
}

impl Study {
    fn load() -> Result<Self> {
        Ok(Self {
            controller: Model::load()?,
            old: Policies::load()?,
            net: Adaptive::decode_as(
                include_bytes!("../../../../../../../../../training/inquiry/blind/model.json"),
                include_str!("../../../../../../../../../training/inquiry/blind/model.sha256"),
                "yunxi-blind/1",
                |m: &Learned| m.context.valid() && m.budget.valid(),
            )?,
        })
    }

    fn run(&self, accounts: &mut Accounts, failure: &Failure<'_>) -> Run {
        let prices = accounts.prices;
        let c = failure.context;
        let w = failure.world;
        let read = |i| c.read(w, i);
        let mut choose = |i: usize, [a, b, d]: [f64; 3]| {
            let cash = &mut accounts.cash[i];
            let before = *cash;
            let premium = if i == 4 {
                0
            } else {
                self.net
                    .observer
                    .budget
                    .premium(prices, failure.future_devices, before)
            };
            let (decision, prediction, confidence) = if i == 5 {
                budget::decide(&self.old.net, c, failure.drift, prices, premium, cash, read)
            } else {
                let history = [a, b, d, a * a, b * b, d * d];
                budget::decide(&self.net, c, history, prices, premium, cash, read)
            };
            let [obs, cross, test] = decision.evidence;
            let actions = failure.incident.continuation(
                w,
                &self.controller,
                obs,
                cross,
                test.map(|r| (c.test, r)),
            );
            Paid {
                before,
                after: *cash,
                premium,
                choice: Choice {
                    decision,
                    prediction,
                    confidence,
                    actions,
                },
            }
        };
        let s = failure.snapshot;
        Run {
            prices,
            adaptive: choose(0, s.adaptive),
            local: choose(1, s.local),
            slow: choose(2, s.slow),
            reset: choose(3, s.reset),
            greedy: choose(4, s.adaptive),
            drift: choose(5, s.reset),
        }
    }
}

pub(crate) fn evaluate(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    let study = Study::load()?;
    let filter = &study.old.net.observer;
    for stream in 0..streams {
        let mut history = History::default();
        let mut previous = Drift::new(filter);
        let mut accounts = [
            Accounts::new(PRICES[2], 600),
            Accounts::new(PRICES[2], 1200),
            Accounts::new(PRICES[0], 600),
        ];
        for tick in 0..180 {
            let snapshot = history.snapshot(&study.net.observer.context);
            let drift = previous.snapshot(filter).features();
            let (world, from_id, to_id, mix, w) = World::hidden(seed, stream, tick, true);
            let e = Incident::begin(&w, &study.controller);
            let (expected, emitted) = e.receipt();
            let passed = e.passed();
            let (runs, record) = if passed {
                (None, None)
            } else {
                let c = e.context(w.original());
                let failure = Failure {
                    world: &w,
                    incident: &e,
                    context: &c,
                    snapshot,
                    drift,
                    future_devices: 179 - tick,
                };
                let runs = accounts.each_mut().map(|a| study.run(a, &failure));
                (Some(runs), Some(record(&w, &study.controller, &e, c)))
            };
            serde_json::to_writer(
                &mut *out,
                &Scored {
                    event: Event {
                        stream,
                        tick,
                        world,
                        from_id,
                        to_id,
                        mix,
                        family: w.family(),
                        expected,
                        emitted,
                        passed,
                        record,
                    },
                    snapshot,
                    runs,
                },
            )?;
            writeln!(out)?;
            history.advance(2 * usize::from(expected != emitted) + usize::from(passed));
            previous.advance(filter, passed, expected != emitted);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
