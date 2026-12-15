//! One synthetic action per counterfactual branch, with a sealed device judge.
mod decision;
mod inference;
#[cfg(test)]
mod tests;

use decision::{best, choose, first, learned, mismatch, resolve, rule};
use inference::{Model, Trace};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io::{self, Write},
};
use yunxi_lab::study::{
    recall::{Reading, World},
    recall_trials,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize)]
struct Decision {
    action: Option<u8>,
    passed: bool,
}

#[derive(Serialize)]
struct Removal {
    episode: bool,
    link: bool,
    all: bool,
}

#[derive(Serialize)]
struct Evaluation {
    world: u64,
    split: &'static str,
    family: &'static str,
    delay: u32,
    labels: [u8; 3],
    decisions: BTreeMap<&'static str, Decision>,
    #[serde(flatten)]
    trace: Trace,
    evidence: Option<decision::Choice>,
    episode_rank: usize,
    link_rank: usize,
    removal: Removal,
}

fn rank(rows: &[Reading], weights: &[f64], relevant: impl Fn(&Reading) -> bool) -> usize {
    let mut ids: Vec<_> = (0..rows.len()).collect();
    ids.sort_by(|&i, &j| weights[j].total_cmp(&weights[i]));
    1 + ids
        .iter()
        .position(|&i| relevant(&rows[i]))
        .expect("each key represented")
}

fn evaluate(
    world: u64,
    split: &'static str,
    w: &World,
    model: &Model,
    initial: &Model,
) -> Evaluation {
    let s = w.snapshot();
    let t = model.infer(&s);
    let evidence = choose(&s, &t);
    let mut decisions = BTreeMap::new();
    let mut run = |name, action: Option<u8>| {
        let passed = action.is_some_and(|a| w.judge(a));
        decisions.insert(name, Decision { action, passed });
    };
    run("full", evidence.as_ref().map(|c| c.action));
    run("rule", rule(&s, false));
    run("latest", rule(&s, true));
    // An explicit forced guess without either map, separately from safe abstention.
    run("short", Some(s.task));
    run("untrained", learned(initial, &s));
    run("first", learned(model, &first(&s, 1)));
    run("two", learned(model, &first(&s, 2)));

    let mut last = s.clone();
    last.signals.fill(s.signals[7]);
    run("no_state", learned(model, &last));
    let mut corrupt = s.clone();
    mismatch(&mut corrupt.episodes);
    run("wrong_episode", learned(model, &corrupt));
    mismatch(&mut corrupt.links);
    run("shuffled", learned(model, &corrupt));
    corrupt.episodes.clone_from(&s.episodes);
    run("wrong_link", learned(model, &corrupt));

    let context = best(&t.state);
    let relay = best(&t.relay);
    run("learn_state", resolve(&s, context, None, false));
    run(
        "learn_through_episode",
        resolve(&s, context, Some(relay), false),
    );

    // Remove the actual proposed keys. Recompute the distribution and citation
    // from the revised snapshot before the device judges each intervention.
    let mut a = w.clone();
    a.revoke_episode(context, s.task);
    let without_episode = a.snapshot();
    let episode = learned(model, &without_episode);
    run("revoked_episode", episode);
    let mut b = w.clone();
    b.revoke_link(relay);
    let without_link = b.snapshot();
    let link = learned(model, &without_link);
    run("revoked_link", link);
    let mut other = w.clone();
    other.revoke_episode(context, (s.task + 1) % 4);
    run("unrelated", learned(model, &other.snapshot()));

    let mut missing = s.clone();
    missing.episodes.clear();
    let no_episode = learned(model, &missing);
    run("no_episode", no_episode);
    missing.episodes.clone_from(&s.episodes);
    missing.links.clear();
    let no_link = learned(model, &missing);
    run("no_link", no_link);

    // Only now reveal outcome labels for retrieval and calibration diagnostics.
    let labels = w.labels();
    Evaluation {
        world,
        split,
        family: w.family(),
        labels,
        decisions,
        evidence,
        delay: s.links.iter().map(|r| r.age).min().unwrap(),
        episode_rank: rank(&s.episodes, &t.episode_weights, |r| {
            r.context == labels[0] && r.key == s.task
        }),
        link_rank: rank(&s.links, &t.link_weights, |r| r.key == labels[1]),
        trace: t,
        removal: Removal {
            episode: episode.is_none()
                && !without_episode
                    .episodes
                    .iter()
                    .any(|r| r.context == context && r.key == s.task),
            link: link.is_none() && !without_link.links.iter().any(|r| r.key == relay),
            all: no_episode.is_none() && no_link.is_none(),
        },
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let seed = args.next().ok_or("missing seed")?.parse()?;
    let blocks = args.next().ok_or("missing block count")?.parse()?;
    if args.next().is_some() || !(1..=1000).contains(&blocks) {
        return Err("expected SEED BLOCKS (1..1000)".into());
    }
    let model = Model::load()?;
    let initial = Model::initial()?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    for (id, split, w) in recall_trials(seed, blocks, true) {
        serde_json::to_writer(&mut out, &evaluate(id, split, &w, &model, &initial))?;
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}
