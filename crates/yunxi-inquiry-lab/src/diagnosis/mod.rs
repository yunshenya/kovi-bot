//! Incident attribution by paired interventions on a frozen T25 controller.
//! The diagnostic network consumes only the recorded, pre-treatment features.
pub(super) mod inquiry;
mod network;
mod simulation;
use super::policy::best;
use super::{Model, Result};
use network::Network;
use serde::Serialize;
use simulation::{Branch, Incident};
use std::collections::BTreeMap;
use std::io::Write;
use yunxi_lab::study::diagnosis::{PAST, World, trials};

#[derive(Serialize)]
struct Retry {
    hits: u8,
    cost: u8,
    actions: [u8; 1],
}

#[derive(Serialize)]
struct Trial {
    world: u64,
    split: &'static str,
    family: &'static str,
    passed: bool,
    initial: u8,
    x: [f64; 20],
    fixes: u16,
    minimal: Vec<u8>,
    causes: u8,
    branches: [Branch; 5],
    retry: [Retry; 5],
    target: u8,
    targets: [u8; 4],
    wiring: [u8; 4],
}

// Inclusion-minimal sets rather than a single tie-broken label. An inactive
// intervention is never credited just because some other intervention worked.
fn minimal(fixes: u16) -> Vec<u8> {
    (1..16u8)
        .filter(|&s| fixes & (1 << s) != 0 && !(0..s).any(|r| r & s == r && fixes & (1 << r) != 0))
        .collect()
}

fn trial(world: u64, split: &'static str, w: &World, model: &Model, incident: &Incident) -> Trial {
    let passed = incident.passed();
    let x = incident.features();
    let branches = std::array::from_fn(|k| incident.follow(w, model, k));
    let commands = incident.retry(w);
    let retry = std::array::from_fn(|k| {
        let a = commands[k];
        Retry {
            hits: u8::from(w.execute(PAST, a, 0).passed),
            cost: if !passed && matches!(k, 2 | 3) { 8 } else { 0 },
            actions: [a],
        }
    });
    // Only the experiment recorder gets access to interventions and labels.
    let fixes = incident.fixes(w, model);
    let minimal = minimal(fixes);
    assert_eq!(passed, fixes & 1 != 0);
    assert!(passed || !minimal.is_empty());
    let causes = minimal.iter().fold(0, |a, v| a | v);
    let start = PAST + 1;
    let targets = std::array::from_fn(|i| w.truth(start + i).0);
    Trial {
        world,
        split,
        family: w.family(),
        passed,
        initial: incident.initial(),
        x,
        fixes,
        minimal,
        causes,
        branches,
        retry,
        target: w.truth(PAST).0,
        targets,
        wiring: w.truth(start).1,
    }
}

pub(super) fn generate(out: &mut impl Write, seed: u32, blocks: u32) -> Result<()> {
    let model = Model::load()?;
    for (id, split, w) in trials(seed, blocks, false) {
        let incident = Incident::new(&w, &model);
        serde_json::to_writer(&mut *out, &trial(id, split, &w, &model, &incident))?;
        writeln!(out)?;
    }
    Ok(())
}

#[derive(Serialize)]
struct Plan {
    prob: [f64; 4],
    prediction: u8,
    direct: [f64; 5],
    values: [f64; 5],
    policies: BTreeMap<&'static str, u8>,
}

impl Plan {
    fn decide(net: &Network, incident: &Incident, retry: bool) -> Self {
        let x = incident.features();
        let (prob, direct) = net.infer(&x);
        let values = net.values(prob);
        let prediction = net.mask(prob);
        let mut policies = BTreeMap::from([
            ("learned", best(&values) as u8),
            ("keep", 0),
            ("direct", best(&direct) as u8),
            ("constant", net.constant()),
            ("heuristic", heuristic(&x, retry)),
            ("backup", 2),
            ("reread", 1),
            ("audit", 3),
            ("rethink", 4),
        ]);
        for (i, key) in [
            "without_noise",
            "without_sensor",
            "without_rule",
            "without_self",
        ]
        .into_iter()
        .enumerate()
        {
            let mut reduced = prob;
            reduced[i] = 0.;
            policies.insert(key, best(&net.values(reduced)) as u8);
        }
        if incident.passed() {
            policies.values_mut().for_each(|v| *v = 0);
        }
        Self {
            prob,
            prediction,
            direct,
            values,
            policies,
        }
    }
}

fn heuristic(x: &[f64; 20], retry: bool) -> u8 {
    // In a retry, check a contradicted command first. Three identical
    // readings after failure suggest the primary might be stuck.
    if retry && x[5] == 0. {
        3
    } else if x[13] == 1. {
        2
    } else if retry && x[4] == 1. {
        1
    } else {
        4
    }
}

#[derive(Serialize)]
struct Scored {
    #[serde(flatten)]
    record: Trial,
    #[serde(flatten)]
    plan: Plan,
    retry_plan: Plan,
}

pub(super) fn evaluate(out: &mut impl Write, seed: u32, blocks: u32) -> Result<()> {
    let model = Model::load()?;
    let net = Network::load()?;
    let retry_net = Network::retry()?;
    // Commit all policies before future outcomes or counterfactual labels
    // are known. Cycle probabilities within failures of the same split only.
    let batch: Vec<_> = trials(seed, blocks, true)
        .map(|(id, split, w)| {
            let incident = Incident::new(&w, &model);
            let plan = Plan::decide(&net, &incident, false);
            let retry_plan = Plan::decide(&retry_net, &incident, true);
            assert_eq!(plan.prob, retry_plan.prob, "different diagnostic heads");
            (id, split, w, incident, plan, retry_plan)
        })
        .collect();
    let mut prior = BTreeMap::new();
    for (_, split, _, event, plan, _) in &batch {
        if !event.passed() {
            prior.insert(*split, plan.prob);
        }
    }
    for (id, split, w, event, mut plan, mut retry_plan) in batch {
        let rotated = if event.passed() {
            None
        } else {
            prior.insert(split, plan.prob)
        };
        for (model, choice) in [(&net, &mut plan), (&retry_net, &mut retry_plan)] {
            let shuffled = rotated.map_or(0, |p| best(&model.values(p)) as u8);
            choice.policies.insert("shuffled", shuffled);
        }
        let record = trial(id, split, &w, &model, &event);
        // Offline reference only. The deployed scorer cannot read this label.
        let truth = std::array::from_fn(|i| f64::from(record.causes & (1 << i) != 0));
        for (model, choice) in [(&net, &mut plan), (&retry_net, &mut retry_plan)] {
            let reference = if record.passed {
                0
            } else {
                best(&model.values(truth)) as u8
            };
            choice.policies.insert("labelled", reference);
        }
        serde_json::to_writer(
            &mut *out,
            &Scored {
                record,
                plan,
                retry_plan,
            },
        )?;
        writeln!(out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
