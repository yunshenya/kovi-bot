// SPDX-License-Identifier: GPL-3.0-only
//! T02. Each group is a chronological stream, with a FIFO preprocessing queue.
//! Only earlier arrivals and the current message are available to the predictor.

use super::{Draw, EDGES, Sample, Target};
use std::collections::BTreeSet;

// Raw units, in the order of surf-neural-architecture §4.2. Scaling belongs to
// the training split. Slots without simulated bot or social history stay masked.
pub(super) const FEATURES: [&str; 32] = [
    "group_chat",
    "mentions_bot",
    "mentions_other",
    "quotes_bot",
    "calls_name",
    "text_chars",
    "unfinished",
    "bare_image",
    "last_arrival_ms",
    "last_same_ms",
    "last_bot_send_ms",
    "previous_same",
    "arrivals_10s",
    "arrivals_60s",
    "speakers_60s",
    "batch_age_ms",
    "batch_count",
    "unread",
    "bot_sends_1h",
    "last_soft_interjection_ms",
    "large_group",
    "burden",
    "short_interest",
    "interaction_strength",
    "hour_sin",
    "hour_cos",
    "weekend",
    "preprocess_ms",
    "busy",
    "pending_wake",
    "wake_remaining_ms",
    "short_reply_fraction",
];

const SAME: u8 = 0;
const OTHER: u8 = 1;
const QUIET: u8 = 2;

// first_ms and the exclusive observation stop are both relative to cutoff.
fn labels(first_ms: i32, same: bool, stop_ms: u32) -> [Option<u8>; 8] {
    let mut bins = [None; 8];
    if first_ms <= 0 {
        return bins;
    }
    let first_ms = first_ms as u32;
    for (bin, end) in bins.iter_mut().zip(EDGES) {
        if stop_ms <= first_ms.min(end) {
            break;
        }
        if first_ms <= end {
            *bin = Some(if same { SAME } else { OTHER });
            break;
        }
        *bin = Some(QUIET);
    }
    bins
}

struct Message {
    at: i32,
    ready: i32,
    speaker: usize,
    chars: usize,
}

// Milliseconds since a synthetic Monday midnight in Shanghai local time.
fn prefix(history: &[Message], current: &Message, large: bool, rng: &mut Draw) -> Vec<f64> {
    let age = |m: &Message| current.at - m.at;
    let own = |m: &&Message| m.speaker == current.speaker;
    let previous = history.last();
    let recent = history.iter().rev().take_while(|m| age(m) <= 60_000);
    let speakers: BTreeSet<_> = recent.clone().map(|m| m.speaker).collect();
    let same = recent.clone().filter(own);
    let short = same.clone().filter(|m| (1..=8).contains(&m.chars)).count();
    let same_count = same.count();
    // Pending messages use the previous two seconds. Their contents are
    // available by cutoff, but unprocessed messages had no wake at ingress.
    let batch = recent
        .clone()
        .filter(|m| m.ready <= current.at && age(m) <= 2000);
    let wake = batch.clone().next().map(|m| 2000 - age(m));
    let hour = current.at / 3_600_000;
    let angle = std::f64::consts::TAU * f64::from(hour % 24) / 24.0;
    let bare = current.chars == 0;
    let raw: [Option<f64>; 32] = [
        Some(1.0),
        Some(f64::from(!bare && rng.chance(0.10))),
        Some(f64::from(!bare && rng.chance(0.12))),
        Some(0.0),
        Some(f64::from(!bare && rng.chance(0.04))),
        Some(current.chars as f64),
        Some(f64::from(
            !bare && rng.chance(if current.chars <= 8 { 0.42 } else { 0.23 }),
        )),
        Some(f64::from(bare)),
        previous.map(|m| f64::from(age(m))),
        history.iter().rfind(own).map(|m| f64::from(age(m))),
        None,
        previous.map(|m| f64::from(m.speaker == current.speaker)),
        Some(recent.clone().take_while(|m| age(m) <= 10_000).count() as f64),
        Some(recent.clone().count() as f64),
        Some(speakers.len() as f64),
        batch.clone().last().map(|m| f64::from(age(m))),
        Some(batch.count() as f64),
        Some(recent.count() as f64),
        None,
        None,
        Some(f64::from(large)),
        None,
        None,
        None,
        Some(angle.sin()),
        Some(angle.cos()),
        Some(f64::from(hour / 24 % 7 >= 5)),
        Some(f64::from(current.ready - current.at)),
        Some(f64::from(previous.is_some_and(|m| m.ready > current.at))),
        Some(f64::from(wake.is_some())),
        wake.map(f64::from),
        (same_count > 0).then(|| short as f64 / same_count as f64),
    ];
    let mut x = Vec::with_capacity(64);
    x.extend(raw.map(Option::unwrap_or_default));
    x.extend(raw.map(|v| f64::from(v.is_some())));
    x
}

// Fixed rates per second. Shrink recent traffic toward a group-size prior.
// P(same first by 2s) integrates the same hazard against joint survival.
fn rule(x: &[f64]) -> f64 {
    let mut same = if x[6] > 0.0 {
        0.9
    } else if x[7] > 0.0 {
        0.06
    } else if x[5] <= 8.0 {
        0.32
    } else {
        0.11
    };
    if x[11] > 0.0 && x[8] < 2000.0 {
        same *= 1.25;
    }
    let prior = if x[20] > 0.0 { 0.45 } else { 0.12 };
    let competing = 0.7 * prior + 0.3 * x[12] / 10.0;
    let total = same + competing;
    same / total * (1.0 - (-2.0 * total).exp())
}

fn gap(rng: &mut Draw, mean_ms: f64) -> i32 {
    1 + (-mean_ms * (-rng.unit()).ln_1p()) as i32
}

// A tie uses the independently drawn ingress order, never the speaker ID.
fn first_arrival(same_gap: i32, other_gap: i32, same_queued_first: bool) -> (i32, bool) {
    (
        same_gap.min(other_gap),
        same_gap < other_gap || (same_gap == other_gap && same_queued_first),
    )
}

pub(super) fn generate(group: u64, shift: bool) -> Vec<Sample> {
    let mut rng = Draw(group);
    let large = rng.chance(0.5);
    let participants = if large {
        6 + rng.index(8)
    } else {
        2 + rng.index(3)
    };
    let pace = 0.7 + 0.8 * rng.unit();
    // Sample the latent regime before applying the intervention to avoid
    // changing even the first prefix when replaying a group under shift.
    let (typing_scale, crowd_scale) = match rng.index(4) {
        _ if shift => (4.0, 0.5),
        0 => (2.0, 0.75),
        1 => (0.65, 1.3),
        _ => (1.0, 1.0),
    };
    let mut active = rng.chance(0.5);
    let mut at = rng.index(7 * 86_400_000) as i32;
    let mut speaker = 0;
    let mut history: Vec<Message> = Vec::new();
    let mut samples = Vec::with_capacity(24);
    for _ in 0..24 {
        if rng.chance(0.18) {
            active = !active;
        }
        let chars = if rng.chance(0.08) {
            0
        } else if rng.chance(if active { 0.65 } else { 0.28 }) {
            1 + rng.index(8)
        } else {
            9 + rng.index(72)
        };
        let start = history.last().map_or(at, |m| m.ready.max(at));
        let ready = start + rng.index(301) as i32 + if chars == 0 { 400 } else { 0 };
        let current = Message {
            at,
            ready,
            speaker,
            chars,
        };
        let x = prefix(&history, &current, large, &mut rng);
        let family = match (large, active) {
            (false, false) => "small_quiet",
            (false, true) => "small_burst",
            (true, false) => "large_quiet",
            (true, true) => "large_burst",
        };
        // Draw both clocks only after freezing x. Shift changes the clocks,
        // so the first prefix is unchanged and subsequent traffic adapts.
        let typing = match chars {
            0 => 15_000.0,
            _ if x[6] > 0.0 => 950.0,
            1..=8 => 3100.0,
            _ => 9000.0,
        };
        let burst = if active { 0.65 } else { 1.45 };
        let crowd = if large { 2200.0 } else { 9000.0 };
        let same_gap = gap(&mut rng, pace * typing * typing_scale);
        let other_gap = gap(&mut rng, pace * burst * crowd * crowd_scale);
        let (delay, same) = first_arrival(same_gap, other_gap, rng.chance(0.5));
        let next = at + delay;
        let first_ms = next - ready;
        // Each prediction has its own observation horizon. Losing follow-up
        // for one decision does not remove later messages from the stream.
        let stop_ms = if rng.chance(0.4) {
            1 + rng.index(8000) as u32
        } else {
            8001
        };
        samples.push(Sample {
            family,
            rule: rule(&x),
            x,
            target: Target::Arrival {
                bins: labels(first_ms, same, stop_ms),
                first_ms,
                stop_ms,
                same,
            },
        });
        history.push(current);
        at = next;
        if !same {
            speaker = (speaker + 1 + rng.index(participants - 1)) % participants;
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_closed_risk_sets_end_at_first_event_or_interruption() {
        assert_eq!(EDGES, [500, 1000, 1500, 2000, 4000, 4500, 5000, 8000]);
        for (i, end) in EDGES.into_iter().enumerate() {
            for same in [false, true] {
                let (first, winner) = first_arrival(end as i32, end as i32, same);
                assert_eq!((first, winner), (end as i32, same));
                let mut expected = [None; 8];
                expected[..i].fill(Some(2));
                assert_eq!(labels(first, winner, end), expected);
                expected[i] = Some(if same { 0 } else { 1 });
                assert_eq!(labels(first, winner, end + 1), expected);
            }
        }
        assert_eq!(labels(0, true, 8001), [None; 8]);
        assert_eq!(labels(-12, false, 8001), [None; 8]);
        assert_eq!(labels(8001, true, 8001), [Some(2); 8]);
        assert_eq!(
            labels(1550, true, 1300),
            [Some(2), Some(2), None, None, None, None, None, None]
        );
    }

    #[test]
    fn validity_and_pending_batch_use_only_visible_history() {
        let message = |at, ready, speaker, chars| Message {
            at,
            ready,
            speaker,
            chars,
        };
        let current = message(61_000, 61_500, 0, 10);
        let history = [
            message(999, 1200, 2, 6),
            message(1000, 1300, 0, 10),
            message(59_100, 59_200, 0, 3),
            message(60_900, 61_200, 1, 2),
        ];
        let x = prefix(&history, &current, true, &mut Draw(1));
        assert_eq!(x.len(), 64);
        assert_eq!(
            &x[8..18],
            &[100.0, 1900.0, 0.0, 0.0, 2.0, 3.0, 2.0, 1900.0, 1.0, 3.0]
        );
        assert_eq!(&x[27..32], &[500.0, 1.0, 1.0, 100.0, 0.5]);
        assert_eq!(&x[42..44], &[0.0, 1.0]); // No bot sends, known different speaker.
        let empty = prefix(&[], &current, false, &mut Draw(1));
        assert_eq!(&empty[40..45], &[0.0, 0.0, 0.0, 0.0, 1.0]);
        assert_eq!(&empty[62..], &[0.0, 0.0]);
    }

    #[test]
    fn shift_changes_traffic_without_exposing_future_or_group_regime() {
        let mut wins = [0, 0];
        let mut queued = 0;
        let mut interrupted = 0;
        for group in 0..64 {
            let normal = generate(group, false);
            let shift = generate(group, true);
            assert_eq!(normal, generate(group, false));
            assert_eq!(normal[0].x, shift[0].x);
            assert_eq!(normal[0].rule, shift[0].rule);
            for (i, rows) in [normal, shift].iter().enumerate() {
                assert_eq!(rows.len(), 24);
                for pair in rows.windows(2) {
                    let Target::Arrival {
                        first_ms,
                        same,
                        stop_ms,
                        bins,
                    } = pair[0].target
                    else {
                        panic!("expected T02");
                    };
                    assert_eq!(pair[1].x[8], pair[0].x[27] + f64::from(first_ms));
                    assert_eq!(pair[1].x[11], f64::from(same));
                    if first_ms <= 0 {
                        queued += 1;
                        assert_eq!(bins, [None; 8]);
                    } else if stop_ms <= first_ms as u32 && stop_ms <= 2000 {
                        interrupted += 1;
                        assert!(bins[3].is_none());
                    } else if same && first_ms <= 2000 {
                        wins[i] += 1;
                    }
                }
            }
        }
        assert!(wins[0] > 2 * wins[1] && wins[1] > 0);
        assert!(queued > 0 && interrupted > 0);
    }

    #[test]
    fn fixed_rule_integrates_two_seconds_of_competing_traffic() {
        let mut x = [0.0; 64];
        x[5] = 30.0;
        x[20] = 1.0;
        x[12] = 5.0;
        let total: f64 = 0.11 + 0.7 * 0.45 + 0.3 * 0.5;
        let expected = (1.0 - (-2.0 * total).exp()) * 0.11 / total;
        assert!((rule(&x) - expected).abs() < 1e-12);
        x[6] = 1.0;
        let unfinished = rule(&x);
        assert!(unfinished > expected);
        x[12] = 12.0;
        assert!(rule(&x) < unfinished);
        for row in generate(91, false) {
            assert_eq!(row.rule, rule(&row.x));
            assert!((0.0..=1.0).contains(&row.rule));
        }
    }
}
