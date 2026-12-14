//! Synthetic paired replay only. The decision trace commits rule actions;
//! suggestions are diagnostics, including when the model would disagree.
use crate::{Result, inference::Models, store::Export};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use yunxi_lab::study::{Group, Target, Task};

const BUNDLE: &[u8] = include_bytes!("../../../training/study/v1/models.json");
const DIGEST: &str = include_str!("../../../training/study/v1/models.sha256");

#[derive(Default)]
struct Monitor {
    worlds: usize,
    bias: f64,
    observations: Vec<(f64, f64)>,
    offset: Option<f64>,
}

// Diagnostic recalibration of the *two-second aggregate only*. The raw
// eight risk sets stay intact for parity checks, and the veto stays latched.
fn adjusted(p: f64, offset: f64) -> f64 {
    let numerator = p * offset.exp();
    numerator / (1. - p + numerator)
}

impl Monitor {
    // Use closed, scored worlds only. A hidden clock change can move labels
    // without moving the new message outside feature ranges. Freeze the alarm
    // for the rest of this replay. It can never change this world's proposals.
    fn settle(&mut self, outcomes: &[(f64, f64)]) {
        if self.offset.is_some() || outcomes.is_empty() {
            return;
        }
        self.worlds += 1;
        self.bias += outcomes.iter().map(|(p, y)| p - y).sum::<f64>() / outcomes.len() as f64;
        self.observations.extend_from_slice(outcomes);
        if self.worlds == 64 {
            if (self.bias / 64.).abs() > 0.08 {
                // Solve the score equation for one intercept (unit L2 penalty).
                // Only closed risk sets from this past block can influence it.
                let (mut lo, mut hi) = (-4., 4.);
                for _ in 0..40 {
                    let mid = (lo + hi) * 0.5;
                    let grad = mid
                        + self
                            .observations
                            .iter()
                            .map(|&(p, y)| adjusted(p, mid) - y)
                            .sum::<f64>();
                    if grad > 0. {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }
                self.offset = Some((lo + hi) * 0.5);
            }
            self.observations.clear();
            self.bias = 0.;
            self.worlds = 0;
        }
    }
}

#[derive(Serialize)]
struct Forecast {
    raw: Option<Vec<f64>>,
    corrected_2s: Option<f64>,
    reason: &'static str,
}

fn primary(task: Task, y: &[f64]) -> f64 {
    if task != Task::T02 {
        return y[0];
    }
    let (mut p, mut survival) = (0., 1.);
    for bin in y.chunks_exact(3).take(4) {
        p += survival * bin[0];
        survival *= bin[2];
    }
    p
}

fn actions(task: Task, scores: &[f64]) -> Vec<usize> {
    match task {
        Task::T02 => scores.iter().map(|&p| usize::from(p >= 0.5)).collect(),
        Task::T21 => {
            vec![(1..scores.len()).fold(
                0,
                |best, i| {
                    if scores[i] > scores[best] { i } else { best }
                },
            )]
        }
        Task::T27 => vec![usize::from(scores[0] > 0.)],
    }
}

#[derive(Serialize)]
struct Record {
    task: Task,
    split: &'static str,
    group: u64,
    actions: Vec<usize>,
    proposals: Vec<Option<usize>>,
    forecasts: Vec<Forecast>,
}

#[derive(Default)]
struct Stream {
    monitor: Monitor,
    counts: BTreeMap<&'static str, usize>,
    disagreements: usize,
    suggestions: usize,
    nanos: Vec<u128>,
}

impl Stream {
    fn replay(&mut self, g: &Group, active: std::result::Result<&Models, &'static str>) -> Record {
        let task = g.task;
        let mut scores: Vec<_> = g.samples.iter().map(|s| s.rule).collect();
        let rule = actions(task, &scores);
        let mut forecasts = Vec::new();
        let mut outcomes = Vec::new();
        for (sample, score) in g.samples.iter().zip(&mut scores) {
            let prediction = active.and_then(|m| {
                let now = Instant::now();
                let result = m.predict(task, &sample.x);
                self.nanos.push(now.elapsed().as_nanos());
                result.map(|raw| (m.in_domain(task, &sample.x), raw))
            });
            let mut corrected_2s = None;
            let (raw, reason) = match prediction {
                Err(reason) => (None, reason),
                Ok((inside, raw)) => {
                    let p = primary(task, &raw);
                    *score = p;
                    let queued =
                        matches!(sample.target, Target::Arrival {first_ms,..} if first_ms <= 0);
                    let reason = if queued {
                        "queued"
                    } else if !inside {
                        "outside"
                    } else if let Some(offset) = self.monitor.offset {
                        corrected_2s = Some(adjusted(p, offset));
                        "drift"
                    } else {
                        "eligible"
                    };
                    // Only completed risk sets enter feedback, never latent timestamps.
                    if let Target::Arrival { bins, .. } = sample.target
                        && reason == "eligible"
                        && (bins[..4].contains(&Some(0))
                            || bins[..4].contains(&Some(1))
                            || bins[3] == Some(2))
                    {
                        outcomes.push((p, f64::from(bins[..4].contains(&Some(0)))));
                    }
                    (Some(raw), reason)
                }
            };
            *self.counts.entry(reason).or_default() += 1;
            forecasts.push(Forecast {
                raw,
                reason,
                corrected_2s,
            });
        }
        let mut proposals = vec![None; rule.len()];
        for (i, decision) in actions(task, &scores).into_iter().enumerate() {
            // Do not rank an incomplete choice set.
            let eligible = if task == Task::T21 {
                forecasts.iter().all(|f| f.reason == "eligible")
            } else {
                forecasts[i].reason == "eligible"
            };
            if eligible {
                self.suggestions += 1;
                self.disagreements += usize::from(decision != rule[i]);
                proposals[i] = Some(decision);
            }
        }
        self.monitor.settle(&outcomes);
        Record {
            task,
            split: g.split,
            group: g.group,
            actions: rule,
            proposals,
            forecasts,
        }
    }

    fn report(&mut self, task: Task, split: &str) -> Value {
        self.nanos.sort_unstable();
        let p95 = self.nanos.get(self.nanos.len() * 95 / 100);
        json!({"task":task,"split":split,"rows":self.counts,"suggestions":self.suggestions,
            "disagreements":self.disagreements,"drift":self.monitor.offset.is_some(), "log_odds_offset":self.monitor.offset,
            "p95_ns":p95,"max_ns":self.nanos.last()})
    }
}

pub(crate) fn run(
    seed: u64,
    blocks: u32,
    name: Option<String>,
    off: Option<String>,
    candidate: Option<String>,
) -> Result<Value> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let disabled = match off.as_deref() {
        None | Some("all") => None,
        Some(t) => Some(serde_json::from_value::<Task>(json!(t))?),
    };
    let expected = candidate.as_deref().unwrap_or_else(|| DIGEST.trim());
    let models = if off.as_deref() == Some("all") {
        Err("disabled")
    } else if candidate.is_some() {
        let mut bytes = Vec::new();
        io::stdin().take((4 << 20) + 1).read_to_end(&mut bytes)?;
        Models::load(&bytes, expected, now)
    } else {
        Models::load(BUNDLE, expected, now)
    };
    let mut batch = Export::default();
    let mut trace = Sha256::new();
    let mut reports = Vec::new();
    let mut versions = Vec::new();
    for task in Task::ALL {
        let active = if Some(task) == disabled {
            Err("disabled")
        } else {
            models.as_ref().map_err(|&e| e)
        };
        versions.push(active.ok().map(|m| m.version(task)));
        // Separate replay streams. The predictor never sees a split, ID, label
        // or family. Both streams start with the same empty feedback state.
        let mut streams = [Stream::default(), Stream::default()];
        for group in task.groups(seed, blocks, true) {
            let stream = &mut streams[usize::from(group.split == "shift")];
            let record = stream.replay(&group, active);
            trace.update(serde_json::to_vec(&(task, group.group, &record.actions))?);
            if name.is_some() {
                batch.push(&record)?;
            }
        }
        for (stream, split) in streams.iter_mut().zip(["test", "shift"]) {
            reports.push(stream.report(task, split));
        }
    }
    let path = name.map(|name| batch.finish(&name)).transpose()?;
    let trace: String = trace
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(
        json!({"seed":seed,"blocks":blocks,"versions":versions,"load_error":models.as_ref().err(),
        "rule_trace":trace,"model_sha256":models.as_ref().ok().map(|_| expected),
        "streams":reports,"export":path}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_late_input_preserves_earlier_windows_but_vetoes_partial_rankings() {
        let models = Models::load(BUNDLE, DIGEST.trim(), 0).unwrap();
        let replay = |group: &Group| Stream::default().replay(group, Ok(&models));
        let mut chat = Task::T02.groups(42, 1, true).next().unwrap();
        let before = replay(&chat);
        let last = chat.samples.len() - 1;
        chat.samples[last].x.clear();
        let after = replay(&chat);
        assert!(before.proposals[..last].iter().any(Option::is_some));
        assert_eq!(before.proposals[..last], after.proposals[..last]);
        assert_eq!(after.proposals[last], None);
        assert_eq!(before.actions, after.actions);

        let mut routes = Task::T21.groups(42, 1, true).next().unwrap();
        assert!(replay(&routes).proposals[0].is_some());
        routes.samples[2].x.clear();
        assert_eq!(replay(&routes).proposals, [None]);
    }

    #[test]
    fn drift_uses_complete_worlds_and_cannot_retroactively_veto() {
        let models = Models::load(BUNDLE, DIGEST.trim(), 0).unwrap();
        let mut stream = Stream::default();
        // One high-volume group and 62 low-volume groups count as 63 worlds.
        stream.monitor.settle(&[(0.5, 0.); 24]);
        for _ in 0..62 {
            stream.monitor.settle(&[]);
            stream.monitor.settle(&[(0.5, 0.)]);
        }
        assert!(stream.monitor.offset.is_none());
        let mut groups = Task::T02.groups(42, 1, true);
        let now = stream.replay(&groups.next().unwrap(), Ok(&models));
        assert!(now.proposals.iter().any(Option::is_some));
        assert!(now.forecasts.iter().all(|f| f.corrected_2s.is_none()));
        assert!(stream.monitor.offset.is_some());
        let next = groups.next().unwrap();
        let vetoed = stream.replay(&next, Ok(&models));
        assert!(vetoed.proposals.iter().all(Option::is_none));
        assert!(vetoed.forecasts.iter().any(|f| {
            f.corrected_2s
                .is_some_and(|v| v < primary(Task::T02, f.raw.as_ref().unwrap()))
        }));
        assert_eq!(
            vetoed.actions,
            stream.replay(&next, Err("disabled")).actions
        );
        for _ in 0..64 {
            stream.monitor.settle(&[(0.5, 0.5)]);
        }
        assert!(stream.monitor.offset.is_some());
    }
}
