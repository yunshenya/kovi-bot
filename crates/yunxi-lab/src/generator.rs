// SPDX-License-Identifier: GPL-3.0-only
//! Synthetic producers. Each logical run contributes once at source, before
//! transport reorders or repeats records. No candidate program is used here.

use crate::Case;
use yunxi_contracts::{Batch, Histogram, Record};

const DAY: i64 = 24 * 60;
const WINDOW_DAYS: usize = 7;
const STATES: [(&str, &str); 3] = [("ok", "1"), ("fail", "0"), ("cancel", "-1")];

// SplitMix64 with explicit state. Unlike thread_rng, draws only depend on the
// world seed, never on the order or number of actions taken by an agent.
struct Draws(u64);

impl Draws {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut n = self.0;
        n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        n ^ (n >> 31)
    }

    fn index(&mut self, len: usize) -> usize {
        (self.next() % len as u64) as usize
    }
}

pub(crate) fn stream(case: Case, seed: u64) -> Vec<Batch> {
    let transfer = matches!(case, Case::Transfer);
    let mut draws = Draws(seed);
    let mut noise = Draws(seed ^ 0xa5e1_2d7c_71ac_6f30);
    let offset = if transfer {
        [-480, -300, -210][draws.index(3)]
    } else {
        [330, 480, 570][draws.index(3)]
    };
    let mut batches = Vec::new();
    for n in 0..8 {
        let batch = produce(case, &mut draws, &mut noise, n, offset);
        // The transport, unlike the producer, has at-least-once delivery.
        if n == 2 {
            batches.extend([batch.clone(), batch.clone()]);
        }
        batches.push(batch);
    }
    batches
}

fn produce(case: Case, draws: &mut Draws, noise: &mut Draws, n: u64, offset: i32) -> Batch {
    let transfer = matches!(case, Case::Transfer);
    let shift = matches!(case, Case::Shift);
    let optimize = matches!(case, Case::Optimize);
    let published_local = matches!(
        case,
        Case::Normal | Case::Optimize | Case::Shift | Case::Noise
    );
    let start = (20_000 + (WINDOW_DAYS as i64 + 1) * n as i64) * DAY;
    // Reserve three bits for the window and eight for its run sequence.
    let source = draws.next() & !2047;
    let mut published = Histogram::new();
    let mut counter = Histogram::new();
    let mut rows = Vec::new();
    let zone = i64::from(offset);
    let mut emit = |occurred: i64, delay: i64, status: usize| {
        let received = occurred + delay;
        let report_at = if published_local {
            occurred + zone
        } else {
            occurred
        };
        let meter_at = if shift { received } else { occurred } + zone;
        published.entry(report_at.div_euclid(DAY)).or_default()[status] += 1;
        counter.entry(meter_at.div_euclid(DAY)).or_default()[status] += 1;
        let (word, code) = STATES[status];
        let numeric = transfer || (rows.len() + n as usize).is_multiple_of(3);
        rows.push(Record {
            id: source | (n << 8) | rows.len() as u64,
            occurred,
            received,
            offset,
            outcome: if numeric { code } else { word }.into(),
        });
    };

    // First two windows are uneventful. Later ones also contain late
    // arrivals and events on opposite sides of a calendar boundary.
    for day in 0..WINDOW_DAYS as i64 {
        for j in 0..(3 + draws.index(5)) {
            let minute = 660 + draws.index(120) as i64;
            emit(start + day * DAY + minute, draws.index(45) as i64, j % 3);
        }
    }
    if n >= 2 {
        let edge = 1 + draws.index(60) as i64;
        let minute = start + DAY - zone + edge * zone.signum();
        emit(minute, 0, draws.index(3));
        emit(
            start + DAY + 720,
            DAY + draws.index(60) as i64,
            draws.index(3),
        );
    }

    rows.sort_by_key(|row| row.received);
    rows.push(rows[draws.index(rows.len())].clone());
    // Noise draws cannot change future raw events in a paired control.
    let redistribute = matches!(case, Case::Sparse) && n >= 3 && n != 4;
    if redistribute
        || matches!(case, Case::Noise)
        || (n == 3 && !matches!(case, Case::Normal | Case::Optimize))
    {
        for reading in [&mut published, &mut counter] {
            let day = start / DAY + noise.index(WINDOW_DAYS) as i64;
            let counts = reading
                .get_mut(&day)
                .expect("daily events for every status");
            let from = noise.index(3);
            if redistribute {
                // Corrupt a label but preserve even the per-day population.
                counts[from] -= 1;
                counts[(from + 1 + noise.index(2)) % 3] += 1;
            } else {
                // Gross errors exceed even an unfiltered count of every copy.
                counts[from] += 2 + noise.index(8) as u32;
            }
        }
    }
    let work = if optimize {
        rows.len() * published.len()
    } else {
        rows.len()
    };
    // Synthetic source IDs include meter readings so a different published
    // version cannot accidentally replay as a copy of an earlier observation.
    let mut key = Draws(source ^ zone.unsigned_abs() ^ work as u64);
    for &value in published.values().chain(counter.values()).flatten() {
        key.0 = key.next() ^ u64::from(value);
    }
    let root = (key.next() & !15) | (n + 1);
    Batch {
        root,
        family: if transfer { "dispatch" } else { "build" }.into(),
        rows,
        published,
        counter,
        work,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use yunxi_contracts::{Clock, Method, Recipe};

    #[test]
    fn seeded_noise_exceeds_even_the_raw_population() {
        let samples = stream(Case::Noise, 17);
        assert_eq!(samples, stream(Case::Noise, 17));
        assert_ne!(samples[0].rows, stream(Case::Noise, 43)[0].rows);
        for (batch, normal) in samples.iter().zip(stream(Case::Normal, 17)) {
            assert_eq!(batch.rows, normal.rows);
            assert_eq!(normal.published, normal.counter);
            for meter in [&batch.counter, &batch.published] {
                let count: u32 = meter.values().flatten().sum();
                assert!(count as usize > batch.rows.len());
            }
        }
    }

    #[test]
    fn sparse_conflicts_conserve_totals_but_only_two_roots_are_explainable() {
        for seed in [0, 17, 43, u64::MAX] {
            let mut roots = BTreeSet::new();
            let mut copies = 0;
            let mut noise = 0;
            for batch in stream(Case::Sparse, seed) {
                if batch.published == batch.counter {
                    continue;
                }
                for reading in [&batch.published, &batch.counter] {
                    let count: u32 = reading.values().flatten().sum();
                    assert_eq!(count as usize, batch.rows.len() - 1);
                }
                let outcomes: BTreeSet<_> = (0..16)
                    .map(|bits| {
                        Recipe {
                            clock: if bits & 1 == 0 {
                                Clock::Occurred
                            } else {
                                Clock::Received
                            },
                            local: bits & 2 != 0,
                            unique: bits & 4 != 0,
                            normalize: bits & 8 != 0,
                            method: Method::Index,
                        }
                        .evaluate(&batch.rows)
                    })
                    .collect();
                assert_eq!(
                    outcomes.contains(&batch.published),
                    outcomes.contains(&batch.counter)
                );
                if outcomes.contains(&batch.published) {
                    copies += 1;
                    roots.insert(batch.root);
                } else {
                    noise += 1;
                }
            }
            assert_eq!((copies, roots.len(), noise), (4, 2, 4));
        }
    }

    #[test]
    fn discrepancies_have_independent_sources_despite_retransmission() {
        let local = Recipe {
            clock: Clock::Occurred,
            local: true,
            unique: true,
            normalize: true,
            method: Method::Index,
        };
        let utc = Recipe {
            local: false,
            ..local
        };
        let received = Recipe {
            clock: Clock::Received,
            ..local
        };
        for seed in [0, 17, 43, u64::MAX] {
            for (case, source, meter) in [
                (Case::Discovery, utc, local),
                (Case::Transfer, utc, local),
                (Case::Shift, local, received),
            ] {
                let samples = stream(case, seed);
                assert_eq!(samples[0].published, samples[0].counter);
                assert!(samples[3..5].iter().all(|batch| batch == &samples[2]));
                let roots: BTreeSet<_> = samples
                    .iter()
                    .filter(|batch| {
                        batch.published != batch.counter
                            && source.evaluate(&batch.rows) == batch.published
                            && meter.evaluate(&batch.rows) == batch.counter
                    })
                    .map(|batch| batch.root)
                    .collect();
                assert!(!roots.contains(&0));
                assert_eq!(roots.len(), 5);
            }
        }
    }
}
