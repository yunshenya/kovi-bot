// SPDX-License-Identifier: GPL-3.0-only
use super::network::Network;
use super::policy::{Decision, Mode, Scores, choose};
use super::{Context, Incident, Model, Result, Row, World, record, trials};
use serde::Serialize;
use std::io::Write;

pub(super) const PRICES: [[u16; 3]; 4] = [[4, 12, 10], [1, 3, 2], [20, 65, 50], [2, 45, 20]];

fn load() -> Result<Network> {
    Network::decode(
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/v1/model.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/v1/model.sha256"
        )),
    )
}

#[derive(Serialize)]
struct Run {
    prices: [u16; 3],
    decision: Decision,
    actions: [u8; 5],
    blind: Vec<u8>,
    frozen: Vec<u8>,
}

#[derive(Serialize)]
struct Study {
    runs: [Run; 4],
    free: Vec<u8>,
    scores: [Scores; 7],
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
    context: &Context,
    net: &Network,
    model: &Model,
    prices: [u16; 3],
) -> Run {
    let read = |i| context.read(w, i);
    let decision = choose(net, context, prices, Mode::Adaptive, read);
    let [obs, cross, test] = decision.evidence;
    let actions = event.continuation(w, model, obs, cross, test.map(|r| (context.test, r)));
    Run {
        prices,
        decision,
        actions,
        blind: choose(net, context, prices, Mode::Blind, read).path,
        frozen: choose(net, context, prices, Mode::Frozen, read).path,
    }
}

pub(super) fn diverse_net() -> Result<Network> {
    Network::decode(
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/v2/model.json"
        )),
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/v2/model.sha256"
        )),
    )
}

pub(crate) fn evaluate(out: &mut impl Write, seed: u32, blocks: u32, diverse: bool) -> Result<()> {
    let model = Model::load()?;
    let net = if diverse { diverse_net()? } else { load()? };
    for (world, split, w) in trials(seed, blocks, true) {
        let event = Incident::begin(&w, &model);
        let passed = event.passed();
        let (record, study) = if passed {
            (None, None)
        } else {
            let c = event.context(w.original());
            let runs = PRICES.map(|p| execute(&w, &event, &c, &net, &model, p));
            let free = choose(&net, &c, [0; 3], Mode::Adaptive, |i| c.read(&w, i)).path;
            // Only now may the offline audit see the unchosen alternatives.
            let record = record(&w, &model, &event, c);
            let scores = std::array::from_fn(|i| Scores::compute(&net, &record.x[i]));
            (Some(record), Some(Study { runs, free, scores }))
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
#[path = "tests.rs"]
mod tests;
