//! Discover relationships between two instruments without assuming which is correct.
use std::collections::{BTreeMap, BTreeSet};
use yunxi_contracts::{Batch, Clock, Histogram, Method, Purpose, Recipe, Record};

const SUPPORT: usize = 3;

pub(crate) struct Proposal {
    pub purpose: Purpose,
    pub roots: Vec<u64>,
    pub alternatives: Vec<Recipe>,
}

fn programs() -> impl Iterator<Item = Recipe> {
    (0..16).map(|bits| Recipe {
        clock: if bits & 1 == 0 {
            Clock::Occurred
        } else {
            Clock::Received
        },
        local: bits & 2 != 0,
        unique: bits & 4 != 0,
        normalize: bits & 8 != 0,
        method: Method::Index,
    })
}

/// Each supporting root must reproduce both readings with the same pair of programs.
/// Searching them separately would let unrelated coincidences reinforce one another.
pub(crate) fn discover(observed: &[Batch]) -> Option<Proposal> {
    let mut pairs = BTreeMap::<(PurposeKey, Recipe, Recipe), Vec<u64>>::new();
    for b in observed {
        let key = if b.published != b.counter {
            PurposeKey::Conflict
        } else if !b.rows.is_empty() && b.work >= b.rows.len() * 2 {
            PurposeKey::Cost
        } else {
            continue;
        };
        let mut left = Vec::new();
        let mut right = Vec::new();
        for recipe in programs() {
            if key == PurposeKey::Cost {
                let scan = Recipe {
                    method: Method::Scan,
                    ..recipe
                };
                if recipe.work(&b.rows) >= b.work
                    || recipe.work(&b.rows) >= scan.work(&b.rows)
                    || scan.evaluate(&b.rows) != recipe.evaluate(&b.rows)
                {
                    continue;
                }
            }
            let out = recipe.evaluate(&b.rows);
            if out == b.published {
                left.push(recipe);
            }
            if out == b.counter {
                right.push(recipe);
            }
        }
        for &a in &left {
            for &z in &right {
                pairs.entry((key, a, z)).or_default().push(b.root);
            }
        }
    }
    let (&(key, _, _), roots) = pairs
        .iter()
        .filter(|(_, r)| r.len() >= SUPPORT)
        .max_by_key(|((k, _, _), r)| (r.len(), *k))?;
    let alternatives = pairs
        .iter()
        .filter(|((k, _, _), r)| *k == key && *r == roots)
        .flat_map(|((_, a, z), _)| [*a, *z])
        .collect::<BTreeSet<_>>();
    Some(Proposal {
        purpose: match key {
            PurposeKey::Conflict => Purpose::Reconcile,
            PurposeKey::Cost => Purpose::ReduceWork,
        },
        roots: roots.clone(),
        alternatives: alternatives.into_iter().collect(),
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PurposeKey {
    Cost,
    Conflict,
}

/// Uniform version-space prior. Prefer a cheap experiment that separates the most
/// pairs of competing predictions. Never query a sample all programs agree on.
pub(crate) fn experiment(candidates: &[Recipe], batch: &Batch) -> Option<Vec<Record>> {
    let mut best = None;
    let mut best_score = 0;
    for original in &batch.rows {
        let lag = original.received - original.occurred;
        let day = original.occurred.div_euclid(1440) * 1440;
        for delta in [0, -i64::from(original.offset), -lag] {
            for margin in [-1, 0] {
                let at = day + delta + margin;
                let row = Record {
                    id: 1,
                    occurred: at,
                    received: at + lag,
                    ..original.clone()
                };
                for sample in [vec![row.clone()], vec![row.clone(), row]] {
                    let mut groups = BTreeMap::<Histogram, usize>::new();
                    for recipe in candidates {
                        *groups.entry(recipe.evaluate(&sample)).or_default() += 1;
                    }
                    let separated =
                        candidates.len().pow(2) - groups.values().map(|n| n * n).sum::<usize>();
                    let score = 2 * separated / sample.len();
                    if score > best_score {
                        best = Some(sample);
                        best_score = score;
                    }
                }
            }
        }
    }
    best
}
