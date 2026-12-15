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
mod repeat;
use repeat::{Purchases, Rule};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    selective: Option<Paid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scaled: Option<Paid>,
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
    cash: [u16; 8],
    purchases: Purchases,
}

impl Accounts {
    fn new(prices: Prices, limit: u16) -> Self {
        Self {
            prices,
            cash: [limit; 8],
            purchases: Purchases::default(),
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

    fn run(&self, accounts: &mut Accounts, failure: &Failure<'_>, rule: Option<&Rule>) -> Run {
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
            // The two extra controls share the same rate adjustment. Only
            // the selective wallet uses its own earlier purchases.
            let tick = 179 - failure.future_devices;
            let mut surcharge = [0; 3];
            let mut premium = premium;
            if let Some(r) = rule.filter(|_| i >= 6) {
                premium = (u32::from(premium) * u32::from(r.scale) / 100) as u16;
                if i == 6 {
                    let features = c.features([None; 3]);
                    surcharge = accounts
                        .purchases
                        .recent(tick, &features)
                        .map(|seen| if seen { r.fee } else { 0 });
                }
            }
            let terms = budget::Terms { premium, surcharge };
            let (decision, prediction, confidence) = if i == 5 {
                budget::decide(&self.old.net, c, failure.drift, prices, terms, cash, read)
            } else {
                let history = [a, b, d, a * a, b * b, d * d];
                budget::decide(&self.net, c, history, prices, terms, cash, read)
            };
            if i == 6 {
                accounts
                    .purchases
                    .record(tick, &c.features([None; 3]), &decision.path);
            }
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
            selective: rule.map(|_| choose(6, s.adaptive)),
            scaled: rule.map(|_| choose(7, s.adaptive)),
        }
    }
}

pub(crate) fn evaluate(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    study(out, seed, streams, None)
}

pub(crate) fn repeat(out: &mut impl Write, seed: u32, streams: u32) -> Result<()> {
    study(out, seed, streams, Some(Rule::load()?))
}

fn study(out: &mut impl Write, seed: u32, streams: u32, rule: Option<Rule>) -> Result<()> {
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
                let runs = accounts
                    .each_mut()
                    .map(|a| study.run(a, &failure, rule.as_ref()));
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
