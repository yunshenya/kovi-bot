//! All policies see the same already-filtered view, never a World or its answer.
use crate::inference::{Model, Trace};
use serde::Serialize;
use yunxi_lab::study::recall::{Reading, Snapshot};

pub(super) fn best(p: &[f64; 4]) -> u8 {
    (1..4).fold(0, |a, b| if p[b] > p[a] { b } else { a }) as u8
}

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct Choice {
    pub(super) action: u8,
    pub(super) episode_root: u32,
    pub(super) link_root: u32,
}

// Require an auditable path through still-authorized roots. A plausible
// distribution after a missing read never confers permission to act.
pub(super) fn choose(s: &Snapshot, t: &Trace) -> Option<Choice> {
    let context = best(&t.state);
    let relay = best(&t.relay);
    let action = best(&t.action);
    let (episode, _) = s
        .episodes
        .iter()
        .zip(&t.episode_weights)
        .filter(|(r, _)| (r.context, r.key, r.value) == (context, s.task, relay))
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    let (link, _) = s
        .links
        .iter()
        .zip(&t.link_weights)
        .filter(|(r, _)| (r.key, r.value) == (relay, action))
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    Some(Choice {
        action,
        episode_root: episode.root,
        link_root: link.root,
    })
}

pub(super) fn learned(model: &Model, s: &Snapshot) -> Option<u8> {
    choose(s, &model.infer(s)).map(|c| c.action)
}

fn vote(rows: impl Iterator<Item = Reading>, recent: bool, decay: f64) -> Option<u8> {
    if recent {
        return rows.min_by_key(|r| r.age).map(|r| r.value);
    }
    let mut scores = [0.; 4];
    for r in rows {
        // Four symbols with symmetric errors. Discount old state observations
        // but keep independent historical evidence about stable wiring.
        let log_odds = (3. * r.quality / (1. - r.quality)).ln();
        scores[usize::from(r.value)] += log_odds * decay.powf(f64::from(r.age));
    }
    (scores != [0.; 4]).then(|| best(&scores))
}

pub(super) fn rule(s: &Snapshot, recent: bool) -> Option<u8> {
    let context = vote(s.signals.into_iter(), recent, 0.7)?;
    resolve(s, context, None, recent)
}

// Replace a prefix of the rule with frozen predictions. The intermediate
// relay still needs its own matching observation, even for a confident read.
pub(super) fn resolve(
    s: &Snapshot,
    context: u8,
    proposed_relay: Option<u8>,
    recent: bool,
) -> Option<u8> {
    let mut episodes = s
        .episodes
        .iter()
        .copied()
        .filter(|r| r.context == context && r.key == s.task);
    let relay = match proposed_relay {
        Some(r) => episodes.any(|e| e.value == r).then_some(r)?,
        None => vote(episodes, recent, 1.)?,
    };
    vote(
        s.links.iter().copied().filter(|r| r.key == relay),
        recent,
        1.,
    )
}

// Keep the earliest k independent observations of *each* relation. The
// current sensory sequence, question and device remain unchanged.
pub(super) fn first(s: &Snapshot, count: usize) -> Snapshot {
    let mut out = s.clone();
    for rows in [&mut out.episodes, &mut out.links] {
        rows.sort_by_key(|r| std::cmp::Reverse(r.age));
        let mut counts = [[0; 4]; 4];
        rows.retain(|r| {
            let n = &mut counts[usize::from(r.context)][usize::from(r.key)];
            *n += 1;
            *n <= count
        });
    }
    out
}

// Root order was independently randomized by the simulator. Cycle only values,
// preserving all keys, counts, quality, age and marginal value frequencies.
pub(super) fn mismatch(rows: &mut [Reading]) {
    let mut prior = rows.last().expect("nonempty memory").value;
    for r in rows {
        std::mem::swap(&mut prior, &mut r.value);
    }
}
