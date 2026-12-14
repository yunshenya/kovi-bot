// SPDX-License-Identifier: GPL-3.0-only
//! T27. Learn which subset of ten sensor channels controls a binary signal.
//! The public task specifies the operator and arity, never the wiring. Compare
//! additional noisy demonstrations against retaining the same fitted memory.
use super::{Draw, Sample, Target};

pub(super) const FEATURES: [&str; 16] = [
    "history_over_24",
    "practice_over_24",
    "reuse_over_64",
    "cost_per_reuse",
    "declared_label_flip_rate",
    "declared_rewire_risk",
    "arity_over_4",
    "prior_positive_rate",
    "history_positive_rate",
    "training_error",
    "early_prequential_error",
    "late_prequential_error",
    "log2_ties_over_8",
    "runner_up_margin",
    "pool_disagreement",
    "informative_fraction",
];

const PATTERNS: u16 = 1 << 10;

#[derive(Clone, Copy)]
struct Gate {
    family: &'static str,
    arity: u32,
    activates: fn(u32, u32) -> bool,
}

impl Gate {
    fn draw(rng: &mut Draw, shift: bool) -> Self {
        let arity = if shift {
            3 + rng.index(2) as u32
        } else {
            2 + rng.index(3) as u32
        };
        let (family, activates): (&str, fn(u32, u32) -> bool) = if shift {
            match rng.index(2) {
                0 => ("strict_majority", |n, k| 2 * n > k),
                _ => ("exactly_two", |n, _| n == 2),
            }
        } else {
            match rng.index(4) {
                0 => ("all", |n, k| n == k),
                1 => ("any", |n, _| n > 0),
                2 => ("parity", |n, _| n % 2 == 1),
                _ => ("exactly_one", |n, _| n == 1),
            }
        };
        Self {
            family,
            arity,
            activates,
        }
    }

    // The instrument computes labels directly from its selected channels.
    fn read(self, wiring: u16, input: u16) -> bool {
        let active = (0..10).filter(|i| input & wiring & (1 << i) != 0).count();
        (self.activates)(active as u32, self.arity)
    }
}

#[derive(Clone)]
struct Learner {
    accepted_counts: u16,
    // One hypothesis per subset, scored only on released demonstrations.
    losses: Vec<(u16, u32)>,
}

fn predict(accepted_counts: u16, mask: u16, input: u16) -> bool {
    accepted_counts & (1 << (mask & input).count_ones()) != 0
}

impl Learner {
    fn new(gate: Gate) -> Self {
        let accepted_counts = (0..=gate.arity)
            .filter(|&n| (gate.activates)(n, gate.arity))
            .map(|n| 1 << n)
            .sum();
        let losses = (1..PATTERNS)
            .filter(|mask| mask.count_ones() == gate.arity)
            .map(|mask| (mask, 0))
            .collect();
        Self {
            accepted_counts,
            losses,
        }
    }

    fn best(&self) -> u16 {
        self.losses
            .iter()
            .min_by_key(|(_, errors)| errors)
            .expect("nonempty space")
            .0
    }

    fn observe(&mut self, input: u16, label: bool) {
        for (mask, loss) in &mut self.losses {
            let predicted = predict(self.accepted_counts, *mask, input);
            *loss += u32::from(predicted != label);
        }
    }

    /// Disagreement with the incumbent on the offered, still unlabeled pool.
    fn uncertainty(&self, pool: &[u16]) -> [f64; 4] {
        let mut ranked = self.losses.clone();
        ranked.sort_unstable_by_key(|&(mask, errors)| (errors, mask));
        let (best, errors) = ranked[0];
        let ties = ranked.partition_point(|&(_, loss)| loss == errors);
        let mut votes = 0;
        let mut informative = 0;
        for &input in pool {
            let prediction = predict(self.accepted_counts, best, input);
            let dissent = ranked[..ties]
                .iter()
                .filter(|&&(mask, _)| predict(self.accepted_counts, mask, input) != prediction)
                .count();
            votes += dissent;
            informative += usize::from(dissent > 0);
        }
        [
            (ties as f64).log2(),
            f64::from(ranked[1].1 - errors),
            votes as f64 / (ties * pool.len()) as f64,
            informative as f64 / pool.len() as f64,
        ]
    }
}

pub(super) fn generate(group: u64, shift: bool) -> Vec<Sample> {
    vec![pair(group, shift, Draw(group ^ 0xaa39_0ca4_153d_ee9f))]
}

fn pair(group: u64, shift: bool, mut demonstrations: Draw) -> Sample {
    let mut rng = Draw(group);
    let gate = Gate::draw(&mut rng, shift);
    let mut memory = Learner::new(gate);
    let wiring = memory.losses[rng.index(memory.losses.len())].0;
    let history = [4, 8, 16, 24][rng.index(4)];
    let count = [4, 8, 16, 24][rng.index(4)];
    let tests = [16, 32, 64][rng.index(3)];
    // Price is in units of one correct future answer. Both rates below are
    // announced before the decision, independent of realized flips and changes.
    let cost = (0.04 + 0.24 * rng.unit()) * count as f64 / tests as f64;
    let noise = [0.0, 0.05, 0.15, 0.3, 0.5][rng.index(5)];
    let risk = if shift {
        0.4 + 0.5 * rng.unit()
    } else {
        0.4 * rng.unit()
    };

    // Sample without replacement. No test pattern can occur during learning.
    let mut inputs: Vec<_> = (0..PATTERNS).collect();
    for i in 0..history + count + tests {
        inputs.swap(i, i + rng.index(usize::from(PATTERNS) - i));
    }
    let mut positive = 0;
    let mut mistakes = [0, 0];
    for (i, &input) in inputs[..history].iter().enumerate() {
        let label = gate.read(wiring, input) ^ rng.chance(noise);
        positive += u32::from(label);
        mistakes[i * 2 / history] +=
            u32::from(predict(memory.accepted_counts, memory.best(), input) != label);
        memory.observe(input, label);
    }

    let pool = &inputs[history..history + count];
    let [bits, margin, disagreement, informative] = memory.uncertainty(pool);
    let combinations = 1_u16 << gate.arity;
    let positives = (0..combinations)
        .filter(|&i| predict(memory.accepted_counts, combinations - 1, i))
        .count();
    let best_loss = memory
        .losses
        .iter()
        .map(|&(_, errors)| errors)
        .min()
        .unwrap();
    let n = history as f64;
    let x: [f64; FEATURES.len()] = [
        n / 24.0,
        count as f64 / 24.0,
        tests as f64 / 64.0,
        cost,
        noise,
        risk,
        f64::from(gate.arity) / 4.0,
        positives as f64 / f64::from(combinations),
        f64::from(positive) / n,
        f64::from(best_loss) / n,
        2.0 * f64::from(mistakes[0]) / n,
        2.0 * f64::from(mistakes[1]) / n,
        bits / 8.0,
        margin / n,
        disagreement,
        informative,
    ];
    // A heuristic, not a posterior: discount disagreement by noisy sample
    // efficiency, remaining uncertainty (bits of tied hypotheses) and drift.
    let effective = count as f64 * (1.0 - 2.0 * noise).powi(2);
    let rule = disagreement * (1.0 - risk) * effective / (effective + bits.max(1.0)) - cost;

    // Freeze the decision prefix above. Only one clone gets additional labels.
    let mut learner = memory.clone();
    for &input in pool {
        learner.observe(
            input,
            gate.read(wiring, input) ^ demonstrations.chance(noise),
        );
    }
    // Draw the post-training regime independently of how much either
    // learner practiced. Both see the exact same sealed answers.
    let mut future = Draw(group ^ 0x83bf_12aa_2c8c_175f);
    let replacement = if future.chance(risk) {
        let alternatives = memory.losses.len() - 1;
        let index = future.index(alternatives);
        let candidate = memory.losses[index].0;
        if candidate == wiring {
            memory.losses[alternatives].0
        } else {
            candidate
        }
    } else {
        wiring
    };
    let answers = &inputs[history + count..history + count + tests];
    let score = |policy: &Learner| {
        let chosen = policy.best();
        let hits = answers
            .iter()
            .filter(|&&input| {
                predict(policy.accepted_counts, chosen, input) == gate.read(replacement, input)
            })
            .count();
        hits as f64 / tests as f64
    };
    Sample {
        family: gate.family,
        x: x.into(),
        rule,
        target: Target::Practice {
            practiced: score(&learner),
            control: score(&memory),
            cost,
            tests: tests as u32,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn practice_labels_cannot_change_prefix_or_control() {
        let mut changed = false;
        for group in 0..64 {
            let first = pair(group, false, Draw(11));
            let second = pair(group, false, Draw(73));
            assert_eq!(first.x, second.x);
            assert_eq!(first.rule, second.rule);
            let outcomes = |s: Sample| {
                let Target::Practice {
                    practiced, control, ..
                } = s.target
                else {
                    panic!("expected pair")
                };
                (practiced, control)
            };
            let (a, control) = outcomes(first);
            let (b, other) = outcomes(second);
            assert_eq!(control, other);
            changed |= a != b;
        }
        assert!(changed);
    }

    #[test]
    fn counts_benefit_no_gain_and_harm_on_disjoint_families() {
        let mut families = [BTreeSet::new(), BTreeSet::new()];
        for shift in [false, true] {
            let mut seen = [false; 3];
            for group in 0..128 {
                let sample = generate(group, shift).pop().unwrap();
                families[usize::from(shift)].insert(sample.family);
                let Target::Practice {
                    practiced,
                    control,
                    cost,
                    tests,
                } = sample.target
                else {
                    panic!("expected pair")
                };
                assert_eq!(sample.x.len(), FEATURES.len());
                assert!(sample.x.iter().all(|x| (0.0..=1.0).contains(x)));
                assert_eq!(sample.x[3], cost);
                assert_eq!(sample.x[2] * 64.0, f64::from(tests));
                assert!(cost > 0.0);
                seen[0] |= practiced > control + cost;
                seen[1] |= practiced == control;
                seen[2] |= practiced < control;
            }
            assert_eq!(seen, [true; 3]);
        }
        assert!(families[0].is_disjoint(&families[1]));
    }
}
