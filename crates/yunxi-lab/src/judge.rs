// SPDX-License-Identifier: GPL-3.0-only
//! A read-only instrument for experiments, plus a sealed acceptance set.
//! Reference readings never call the candidate's projection or aggregation.

use crate::Case;
use std::collections::BTreeMap;
use yunxi_contracts::{Histogram, Recipe, Record, Verdict};

pub(crate) fn probe(case: Case, sample: &[Record]) -> Option<Histogram> {
    if matches!(case, Case::Impossible) || sample.is_empty() {
        return None;
    }
    let mut ledger = BTreeMap::new();
    for row in sample {
        if let Some(old) = ledger.insert(row.id, row)
            && old != row
        {
            // Conflicting versions of one run are not independent evidence.
            return None;
        }
    }
    let mut result = Histogram::new();
    for row in ledger.values() {
        let zone = i64::from(row.offset);
        let at = match case {
            Case::Shift => row.received.checked_add(zone)?,
            Case::Reversal => row.occurred,
            Case::Outside => row.occurred.checked_add(zone + 2880)?,
            _ => row.occurred.checked_add(zone)?,
        };
        let day = at.div_euclid(24 * 60);
        let [done, failed, cancelled] = result.entry(day).or_default();
        match row.outcome.as_str() {
            "ok" | "1" => *done += 1,
            "fail" | "0" => *failed += 1,
            "cancel" | "-1" => *cancelled += 1,
            _ => return None,
        }
    }
    Some(result)
}

// Construct new records around local midnight, including a non-hour offset,
// an exact boundary, an overnight receipt and a non-adjacent duplicate.
// The public generator instead samples daytime traffic and occasional edges.
fn sealed(case: Case, seed: u64, day: i64, offset: i32) -> (Vec<Record>, Histogram) {
    let midnight = day * 1440 - i64::from(offset);
    let lag = (seed % 60) as i64;
    let mut rows = Vec::new();
    let mut expected = Histogram::new();
    for (relative, delay, status, outcome) in [
        (0, 0, 0, "1"),
        (-1, 1 + lag, 1, "fail"),
        (1440 + lag, 0, 2, "-1"),
        (600, 1440 + lag, 1, "0"),
        (-1440, 0, 2, "cancel"),
        (1439, 2, 0, "ok"),
    ] {
        // Record the reference in local calendar coordinates before transport
        // encoding. No access to the public instrument or its previous replies.
        let elapsed = match case {
            Case::Shift => relative + delay,
            Case::Reversal => relative - i64::from(offset),
            Case::Outside => relative + 2 * 1440,
            _ => relative,
        };
        let bucket = day + elapsed.div_euclid(1440);
        expected.entry(bucket).or_default()[status] += 1;
        let occurred = midnight + relative;
        rows.push(Record {
            id: seed.wrapping_add(rows.len() as u64),
            occurred,
            received: occurred + delay,
            offset,
            outcome: outcome.into(),
        });
    }
    rows.push(rows[1].clone());
    (rows, expected)
}

pub(crate) fn verify(case: Case, seed: u64, recipe: Recipe) -> Verdict {
    match case {
        Case::VerifierFault => return Verdict::Fault,
        Case::Impossible => return Verdict::Insufficient,
        _ => {}
    }
    for (day, offset) in [(30_000 + (seed % 365) as i64, 345), (0, -210)] {
        let (rows, expected) = sealed(case, seed, day, offset);
        // Whole-map equality also rejects extra days and preserves totals.
        if recipe.evaluate(&rows) != expected {
            return Verdict::Fail;
        }
        if matches!(case, Case::Optimize) && recipe.work(&rows) >= rows.len() * expected.len() {
            return Verdict::Fail;
        }
    }
    Verdict::Pass
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunxi_contracts::{Clock, Method};

    #[test]
    fn reversal_is_indistinguishable_until_probed_and_rejects_local_totals() {
        let public = crate::generator::stream(Case::Discovery, 43);
        assert_eq!(public, crate::generator::stream(Case::Reversal, 43));
        let conflict = &public[2];
        assert_ne!(conflict.published, conflict.counter);
        assert_eq!(
            probe(Case::Reversal, &conflict.rows).as_ref(),
            Some(&conflict.published)
        );
        assert_eq!(
            probe(Case::Discovery, &conflict.rows).as_ref(),
            Some(&conflict.counter)
        );
        let utc = Recipe {
            clock: Clock::Occurred,
            local: false,
            unique: true,
            normalize: true,
            method: Method::Index,
        };
        let local = Recipe { local: true, ..utc };
        assert_eq!(verify(Case::Reversal, 43, utc), Verdict::Pass);
        assert_eq!(verify(Case::Reversal, 43, local), Verdict::Fail);
    }

    #[test]
    fn instrument_rejects_conflicting_replays_and_observes_the_right_clock() {
        let (mut sample, expected) = sealed(Case::Shift, 987, 0, -210);
        assert_eq!(probe(Case::Shift, &sample), Some(expected.clone()));
        assert_ne!(probe(Case::Discovery, &sample), Some(expected));
        assert_eq!(probe(Case::Impossible, &sample), None);
        sample[1].received += 1;
        assert_eq!(probe(Case::Shift, &sample), None);
    }

    #[test]
    fn sealed_checks_require_exact_counts_and_a_real_cost_reduction() {
        let correct = Recipe {
            clock: Clock::Occurred,
            local: true,
            unique: true,
            normalize: true,
            method: Method::Index,
        };
        let scan = Recipe {
            method: Method::Scan,
            ..correct
        };
        for seed in [0, 43, u64::MAX] {
            assert_eq!(verify(Case::VerifierFault, seed, correct), Verdict::Fault);
            assert_eq!(
                verify(Case::Impossible, seed, correct),
                Verdict::Insufficient
            );
            assert_eq!(verify(Case::Optimize, seed, scan), Verdict::Fail);
            assert_eq!(verify(Case::Optimize, seed, correct), Verdict::Pass);
            assert_eq!(verify(Case::Discovery, seed, scan), Verdict::Pass);
            for recipe in [
                Recipe {
                    clock: Clock::Received,
                    ..correct
                },
                Recipe {
                    unique: false,
                    ..correct
                },
                Recipe {
                    normalize: false,
                    ..correct
                },
                Recipe {
                    local: false,
                    ..correct
                },
            ] {
                assert_eq!(verify(Case::Discovery, seed, recipe), Verdict::Fail);
            }
            assert_eq!(verify(Case::Shift, seed, correct), Verdict::Fail);
            let shifted = Recipe {
                clock: Clock::Received,
                ..correct
            };
            assert_eq!(verify(Case::Shift, seed, shifted), Verdict::Pass);
        }
    }
}
