//! Offline T25 / T29 study. Labels enter the recorder only after acting.
mod belief;
mod diagnosis;
mod inference;
mod policy;
mod tracking;
use belief::Belief;
use inference::Model;
use policy::{Agent, Experience, Feedback, Memory, Review, Step, WINDOW};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io::{self, Write},
};
use yunxi_lab::study::adaptation::{Receipt, STEPS, World, trials};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default, Serialize)]
struct Trace {
    prior: Vec<[f64; 4]>,
    history: Vec<Experience>,
}

#[derive(Serialize)]
struct Record {
    world: u64,
    split: &'static str,
    family: &'static str,
    targets: Vec<u8>,
    #[serde(flatten)]
    trace: Trace,
}

fn record(id: u64, split: &'static str, w: &World, trace: Trace) -> Record {
    Record {
        world: id,
        split,
        family: w.family(),
        targets: (0..STEPS).map(|i| w.truth(i).0).collect(),
        trace,
    }
}

fn rollout(
    w: &World,
    agent: &Agent<'_>,
    archive: &[Receipt],
    independent: bool,
) -> (Vec<Step>, Trace) {
    let mut memory = Memory::new(Belief::new(archive));
    let mut trace = Trace::default();
    let mut steps = Vec::with_capacity(STEPS);
    for i in 0..STEPS {
        let signal = if independent {
            w.independent(i)
        } else {
            w.observe(i)
        };
        let (step, p, e) = memory.act(
            signal,
            agent,
            |probe| w.probe(i, probe),
            |a| w.execute(i, a),
        );
        trace.prior.push(p);
        trace.history.push(e);
        steps.push(step);
    }
    (steps, trace)
}

#[derive(Serialize)]
struct Evaluation {
    #[serde(flatten)]
    record: Record,
    seed: u32,
    maps: Vec<[u8; 4]>,
    policies: BTreeMap<&'static str, Vec<Step>>,
    trust: Vec<f64>,
    tracking_history: Vec<Experience>,
    tracking_state: Vec<[f64; 4]>,
}

fn evaluate(id: u64, split: &'static str, w: &World, model: &Model) -> Evaluation {
    let estimate = |p, s, h: &[Experience], lag| model.estimate(p, s, h, lag);
    let agent = Agent {
        estimator: Some(&estimate),
        ..Agent::baseline()
    };
    let archive = w.archive();
    let (adaptive, trace) = rollout(w, &agent, archive, false);
    let mut policies = BTreeMap::from([("adaptive", adaptive)]);
    for (name, mode, memory, window) in [
        ("no_review", Review::Never, Feedback::Immediate, WINDOW),
        ("always_sense", Review::Sense, Feedback::Immediate, WINDOW),
        ("always_test", Review::Test, Feedback::Immediate, WINDOW),
        ("no_feedback", Review::Value, Feedback::Hidden, WINDOW),
        ("delayed", Review::Value, Feedback::Delayed, WINDOW),
        ("last_only", Review::Value, Feedback::Immediate, 1),
    ] {
        let variant = Agent {
            mode,
            memory,
            window,
            ..agent
        };
        policies.insert(name, rollout(w, &variant, archive, false).0);
    }
    // Exactly one receipt of identical age per action. The intervention
    // changes evidence count while retaining the same most recent item.
    let one: Vec<_> = archive.iter().copied().filter(|r| r.age == 4).collect();
    policies.insert("one_receipt", rollout(w, &agent, &one, false).0);
    policies.insert("no_archive", rollout(w, &agent, &[], false).0);
    policies.insert("independent", rollout(w, &agent, archive, true).0);
    policies.insert("bayes", rollout(w, &Agent::baseline(), archive, false).0);
    let passive = Agent {
        mode: Review::Never,
        ..Agent::baseline()
    };
    policies.insert("bayes_no_review", rollout(w, &passive, archive, false).0);
    let (steps, tracking) = tracking::compare(w, &agent, tracking::Mode::Online);
    policies.insert("tracker", steps);
    policies.insert(
        "fixed_mix",
        tracking::compare(w, &agent, tracking::Mode::Fixed).0,
    );
    policies.insert(
        "sensor",
        tracking::compare(w, &agent, tracking::Mode::Sensor).0,
    );
    Evaluation {
        record: record(id, split, w, trace),
        seed: model.seed(),
        policies,
        trust: tracking.trust,
        tracking_history: tracking.history,
        tracking_state: tracking.state,
        maps: (0..STEPS).map(|i| w.truth(i).1).collect(),
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().ok_or("missing mode")?;
    let seed = args.next().ok_or("missing seed")?.parse()?;
    let blocks = args.next().ok_or("missing blocks")?.parse()?;
    if !(1..=1000).contains(&blocks) || args.next().is_some() {
        return Err("expected MODE SEED BLOCKS (1..1000)".into());
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    match mode.as_str() {
        "launch-test" => diagnosis::inquiry::drift::blind::launch(&mut out, seed, blocks)?,
        "orient-test" => diagnosis::inquiry::drift::blind::orient(&mut out, seed, blocks)?,
        "pathway-test" => diagnosis::inquiry::drift::blind::pathway(&mut out, seed, blocks)?,
        "sequence-test" => diagnosis::inquiry::drift::blind::sequence(&mut out, seed, blocks)?,
        "realize-test" => diagnosis::inquiry::drift::blind::realize(&mut out, seed, blocks)?,
        "regret-test" => diagnosis::inquiry::drift::blind::regret(&mut out, seed, blocks)?,
        "outlook-test" => diagnosis::inquiry::drift::blind::outlook(&mut out, seed, blocks)?,
        "scarcity-test" => diagnosis::inquiry::drift::blind::scarcity(&mut out, seed, blocks)?,
        "joint-test" | "joint-cost" => {
            diagnosis::inquiry::drift::blind::joint(&mut out, seed, blocks, mode == "joint-cost")?
        }
        "revert-test" | "revert-balanced" => diagnosis::inquiry::drift::blind::revert(
            &mut out,
            seed,
            blocks,
            mode == "revert-balanced",
        )?,
        "pivot-review" => diagnosis::inquiry::drift::blind::review(&mut out, seed, blocks)?,
        "pivot-test" => diagnosis::inquiry::drift::blind::pivot(&mut out, seed, blocks)?,
        "trust-test" => diagnosis::inquiry::drift::blind::trust(&mut out, seed, blocks)?,
        "revise-recheck" => {
            diagnosis::inquiry::drift::blind::revise_recheck(&mut out, seed, blocks)?
        }
        "revise-test" => diagnosis::inquiry::drift::blind::revise(&mut out, seed, blocks)?,
        "switch-test" => diagnosis::inquiry::drift::blind::switch(&mut out, seed, blocks)?,
        "horizon-recheck" => diagnosis::inquiry::drift::blind::recheck(&mut out, seed, blocks)?,
        "horizon-test" => diagnosis::inquiry::drift::blind::horizon(&mut out, seed, blocks)?,
        "tempo-test" => diagnosis::inquiry::drift::blind::tempo(&mut out, seed, blocks)?,
        "balance-test" => diagnosis::inquiry::drift::blind::balance(&mut out, seed, blocks)?,
        "blind-repeat" => diagnosis::inquiry::drift::blind::repeat(&mut out, seed, blocks)?,
        "blind-test" => diagnosis::inquiry::drift::blind::evaluate(&mut out, seed, blocks)?,
        "blind-fit" | "blind-receipts" | "tempo-fit" | "tempo-receipts" => {
            diagnosis::inquiry::drift::blind::generate(
                &mut out,
                seed,
                blocks,
                mode.ends_with("-receipts"),
                mode.starts_with("tempo-"),
            )?
        }
        "return-test" | "return-confirm" => diagnosis::inquiry::drift::recall::evaluate(
            &mut out,
            seed,
            blocks,
            mode == "return-confirm",
        )?,
        "return-fit" | "return-receipts" => diagnosis::inquiry::drift::recall::generate(
            &mut out,
            seed,
            blocks,
            mode == "return-receipts",
        )?,
        "drift-review-test" => diagnosis::inquiry::drift::reviewed(&mut out, seed, blocks)?,
        "drift-review-fit" => diagnosis::inquiry::drift::practice(&mut out, seed, blocks)?,
        "drift-test" => diagnosis::inquiry::drift::evaluate(&mut out, seed, blocks)?,
        "drift-fit" => diagnosis::inquiry::drift::generate(&mut out, seed, blocks)?,
        "plan-test" | "plan-practice" | "plan-guard-test" => diagnosis::inquiry::plan(
            &mut out,
            seed,
            blocks,
            mode == "plan-practice",
            mode == "plan-guard-test",
        )?,
        "inquire-test" | "inquire-diverse-test" => {
            diagnosis::inquiry::evaluate(&mut out, seed, blocks, mode == "inquire-diverse-test")?
        }
        "inquire-fit" | "inquire-diverse-fit" | "plan-fit" => {
            use diagnosis::inquiry::Practice;
            let practice = match mode.as_str() {
                "plan-fit" => Practice::Recovery,
                "inquire-diverse-fit" => Practice::Diverse,
                _ => Practice::Original,
            };
            diagnosis::inquiry::generate(&mut out, seed, blocks, practice)?
        }
        "diagnose-fit" => diagnosis::generate(&mut out, seed, blocks)?,
        "diagnose-test" => diagnosis::evaluate(&mut out, seed, blocks)?,
        "fit" => {
            for (id, split, w) in trials(seed, blocks, false) {
                let (_, trace) = rollout(&w, &Agent::baseline(), w.archive(), false);
                serde_json::to_writer(&mut out, &record(id, split, &w, trace))?;
                writeln!(out)?;
            }
        }
        "test" => {
            let model = Model::load()?;
            for (id, split, w) in trials(seed, blocks, true) {
                serde_json::to_writer(&mut out, &evaluate(id, split, &w, &model))?;
                writeln!(out)?;
            }
        }
        _ => {
            return Err(
                "expected fit|test|diagnose-fit|diagnose-test|inquire[-diverse]-fit|inquire[-diverse]-test|plan-fit|plan-practice|plan-test|plan-guard-test|drift-fit|drift-test|drift-review-fit|drift-review-test|return-fit|return-receipts|return-test|return-confirm|blind-fit|blind-receipts|blind-test|blind-repeat|balance-test|tempo-fit|tempo-receipts|tempo-test|horizon-test|horizon-recheck|switch-test|revise-test|revise-recheck|trust-test|pivot-test|pivot-review|revert-test|revert-balanced|joint-test|joint-cost|scarcity-test|outlook-test|regret-test|realize-test|sequence-test|pathway-test|orient-test|launch-test".into(),
            );
        }
    }
    out.flush()?;
    Ok(())
}
