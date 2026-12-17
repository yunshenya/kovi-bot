// SPDX-License-Identifier: GPL-3.0-only
//! Offline inquiry. Only the recorder expands the seven possible evidence sets.
//! The decision function gets a context and may request one reading at a time.
mod evaluate;
mod network;
mod planning;
mod policy;
use super::{Incident, Model, PAST, Result, World, best, minimal, trials};
pub(crate) use evaluate::evaluate;
pub(crate) use planning::{drift, evaluate as plan};
use serde::Serialize;
use std::io::Write;

#[derive(Serialize)]
pub(super) struct Context {
    pub original: [u8; 4],
    pub test: u8,
    pub initial: u8,
    pub emitted: u8,
    pub raw: u8,
    pub quality: f64,
    pub confidence: f64,
    pub state: [f64; 4],
    pub expired: bool,
    pub last: u8,
    pub last_raw: u8,
    pub last_pass: bool,
    pub successes: u8,
}

type Evidence = [Option<u8>; 3];

impl Context {
    // The test command is fixed before any paid observation, so the order of
    // acquisitions cannot change the meaning of an evidence set.
    fn read(&self, w: &World, channel: usize) -> u8 {
        match channel {
            0 => w.reread(PAST),
            1 => w.secondary(PAST),
            2 => w.test(PAST, self.test),
            _ => unreachable!(),
        }
    }

    fn features(&self, [obs, cross, test]: Evidence) -> [f64; 32] {
        let emitted = self.emitted;
        let raw = self.raw;
        let top = best(&self.state) as u8;
        let eq = |seen: Option<u8>, expected: u8| f64::from(seen == Some(expected));
        [
            f64::from(obs.is_some()),
            f64::from(cross.is_some()),
            f64::from(test.is_some()),
            f64::from(self.original[self.initial as usize] != emitted),
            f64::from(raw == emitted),
            f64::from(raw == top),
            self.confidence,
            self.quality,
            self.state[raw as usize],
            self.state[emitted as usize],
            f64::from(self.expired),
            eq(obs, raw),
            eq(obs, emitted),
            eq(cross, raw),
            eq(cross, emitted),
            eq(test, self.original[self.test as usize]),
            f64::from(obs.is_some() && obs == cross),
            // The diagnostic head also sees these features. The value head
            // receives their learned cause posterior in these 15 positions.
            f64::from(self.last == raw),
            f64::from(self.last == emitted),
            f64::from(self.last_raw == raw),
            f64::from(self.last_pass),
            f64::from(self.successes) / PAST as f64,
            f64::from(top == emitted),
            f64::from(self.last == top),
            eq(obs, top),
            eq(cross, top),
            eq(test, top),
            eq(obs, self.last),
            eq(cross, self.last),
            eq(test, raw),
            f64::from(test.is_some() && test == obs),
            f64::from(test.is_some() && test == cross),
        ]
    }
}

#[derive(Serialize)]
struct Outcome {
    actions: [u8; 5],
    hits: u8,
}

#[derive(Serialize)]
struct Record {
    context: Context,
    readings: [u8; 3],
    x: [[f64; 32]; 7],
    branches: [Outcome; 7],
    wiring: [u8; 4],
    targets: [u8; 5],
    fixes: u16,
    causes: u8,
}

fn record(w: &World, model: &Model, event: &Incident, context: Context) -> Record {
    let readings = std::array::from_fn(|i| context.read(w, i));
    let evidence =
        |mask: usize| std::array::from_fn(|i| (mask & (1 << i) != 0).then_some(readings[i]));
    let x = std::array::from_fn(|mask| context.features(evidence(mask)));
    let branches = std::array::from_fn(|mask| {
        let [obs, cross, test] = evidence(mask);
        let actions = event.continuation(w, model, obs, cross, test.map(|r| (context.test, r)));
        let hits = actions
            .iter()
            .enumerate()
            .filter(|&(i, &a)| w.execute(PAST + i, a, 0).passed)
            .count() as u8;
        Outcome { actions, hits }
    });
    let fixes = event.fixes(w, model);
    let causes = minimal(fixes).into_iter().fold(0, |a, m| a | m);
    Record {
        context,
        readings,
        x,
        branches,
        wiring: w.truth(PAST).1,
        targets: std::array::from_fn(|i| w.truth(PAST + i).0),
        fixes,
        causes,
    }
}

#[derive(Serialize)]
struct Row {
    world: u64,
    split: &'static str,
    family: &'static str,
    passed: bool,
    #[serde(flatten)]
    record: Option<Record>,
}

pub(crate) enum Practice {
    Original,
    Diverse,
    Recovery,
}

pub(crate) fn generate(
    out: &mut impl Write,
    seed: u32,
    blocks: u32,
    practice: Practice,
) -> Result<()> {
    let model = Model::load()?;
    for (world, split, w) in trials(seed, blocks, false) {
        let w = match practice {
            Practice::Original => w,
            Practice::Diverse => World::diverse(world),
            Practice::Recovery => World::practice(world),
        };
        let event = Incident::begin(&w, &model);
        let passed = event.passed();
        let record = (!passed).then(|| record(&w, &model, &event, event.context(w.original())));
        serde_json::to_writer(
            &mut *out,
            &Row {
                world,
                split,
                family: w.family(),
                passed,
                record,
            },
        )?;
        writeln!(out)?;
    }
    Ok(())
}
