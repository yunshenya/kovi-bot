// SPDX-License-Identifier: GPL-3.0-only
//! Repeated visits. The site key indexes a memory, never a regime.
use super::{Incident, Model, Record, Result, World, record};
use serde::Serialize;
use std::io::Write;

#[derive(Serialize)]
struct Event {
    stream: u32,
    tick: u32,
    world: u64,
    site: u8,
    phase: &'static str,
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
            let (world, site, phase, from_id, to_id, mix, w) =
                World::revisit(seed, stream, tick, false);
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
                    site,
                    phase,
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

mod confirm;
mod memory;
use super::{Adaptive, Choice, Context, Decision, History, PRICES, Policies, Prices, Snapshot};
use confirm::{Confirm, Confirmed};
use memory::{Bank, Memory, State};

#[derive(Serialize)]
struct Run {
    prices: Prices,
    selected: Choice,
    fresh: Choice,
    fixed: Choice,
    soft: Choice,
    drift: Choice,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmed: Option<Choice>,
}

#[derive(Serialize)]
struct Scored {
    #[serde(flatten)]
    event: Event,
    memory: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmed: Option<Confirmed>,
    prior: Snapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    runs: Option<[Run; 3]>,
}

struct Study {
    old: Policies,
    net: Adaptive<Memory>,
    controller: Model,
}

impl Study {
    fn load() -> Result<Self> {
        Ok(Self {
            old: Policies::load()?,
            net: Adaptive::decode_as(
                include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/revisit/model.json"
                )),
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../training/inquiry/revisit/model.sha256"
                )),
                "yunxi-revisit/1",
                Memory::valid,
            )?,
            controller: Model::load()?,
        })
    }

    fn run(
        &self,
        w: &World,
        event: &Incident,
        c: &Context,
        state: State,
        confirmed: Option<&Confirmed>,
        prior: Snapshot,
    ) -> [Run; 3] {
        let read = |i| c.read(w, i);
        let finish = |(decision, prediction, confidence): (Decision, u8, f64)| {
            let [obs, cross, test] = decision.evidence;
            let actions =
                event.continuation(w, &self.controller, obs, cross, test.map(|r| (c.test, r)));
            Choice {
                decision,
                prediction,
                confidence,
                actions,
            }
        };
        [PRICES[0], PRICES[2], [3, 55, 24]].map(|prices| {
            let choose = |[a, b, d]: [f64; 3]| {
                let x = state.x;
                let features = [a, b, d, x[8] + x[10], x[10] + x[11], x[12]];
                finish(self.old.select(&self.net, c, prices, features, read))
            };
            Run {
                prices,
                selected: choose(state.selected),
                confirmed: confirmed.map(|s| choose(s.selected)),
                fresh: choose(state.fresh),
                fixed: choose(state.fixed),
                soft: choose(state.soft),
                drift: finish(self.old.decide(c, prices, prior, read)),
            }
        })
    }
}

pub(crate) fn evaluate(out: &mut impl Write, seed: u32, streams: u32, confirm: bool) -> Result<()> {
    let study = Study::load()?;
    let template = confirm.then(Confirm::load).transpose()?;
    let observer = &study.old.net.observer;
    for stream in 0..streams {
        let mut bank = Bank::default();
        let mut confirmation = template.clone();
        let mut previous = History::new(observer);
        for tick in 0..180 {
            let (world, site, phase, from_id, to_id, mix, w) =
                World::revisit(seed, stream, tick, true);
            let memory = bank.before(site, &study.net.observer);
            let confirmed = confirmation
                .as_mut()
                .map(|c| c.advance(site, &memory, study.net.observer.drop));
            let prior = previous.snapshot(observer);
            let e = Incident::begin(&w, &study.controller);
            let (expected, emitted) = e.receipt();
            let passed = e.passed();
            let (runs, record) = if passed {
                (None, None)
            } else {
                let c = e.context(w.original());
                let runs = study.run(&w, &e, &c, memory, confirmed.as_ref(), prior);
                (Some(runs), Some(record(&w, &study.controller, &e, c)))
            };
            let event = Event {
                stream,
                tick,
                world,
                site,
                phase,
                from_id,
                to_id,
                mix,
                family: w.family(),
                expected,
                emitted,
                passed,
                record,
            };
            serde_json::to_writer(
                &mut *out,
                &Scored {
                    event,
                    memory,
                    confirmed,
                    prior,
                    runs,
                },
            )?;
            writeln!(out)?;
            bank.observe(2 * u8::from(expected != emitted) + u8::from(passed));
            previous.advance(observer, passed, expected != emitted);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
