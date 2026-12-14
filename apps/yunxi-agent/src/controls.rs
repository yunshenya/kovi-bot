//! Standalone synthetic diagnostics. Policies see observations, never the
//! simulator's probability tables, answer key or the verifier's scores.
use serde_json::{Value, json};

pub(crate) fn evaluate(seed: u64, trials: u32) -> Value {
    if trials == 0 {
        return json!({"status": "no_trials"});
    }
    let mut seeds = Rng(seed);
    json!({
        "scope": "synthetic decision probes only, independent of the discovery policy",
        "neural_comparison": "not_implemented",
        "interval": "95% Wilson, one independent world per trial, descriptive only",
        "seed": seed, "trials_per_condition": trials,
        "E2": {
            "hypothesis": "learned transitions support revaluation without another rollout",
            "observations_per_action": PRACTICE,
            "two_actions": revalue::<2>(seeds.next(), trials),
            "held_out_three_actions": revalue::<3>(seeds.next(), trials)
        },
        "E3": {
            "hypothesis": "incremental success must outweigh cost",
            "samples_per_arm": SAMPLES, "cost": COST, "reward": 1,
            "A": intervention(seeds.next(), trials, 90, Some(90)),
            "B": intervention(seeds.next(), trials, 90, Some(10)),
            "held_out_small_lift": intervention(seeds.next(), trials, 80, Some(75)),
            "missing_control": intervention(seeds.next(), trials, 90, None)
        },
        "E5": {
            "hypothesis": "excluding missing reports improves review allocation on fresh binary tasks",
            "history_per_skill": 20, "answers_per_trial": 4, "reviews_per_trial_per_arm": 1,
            "unobservable_per_trial": 2,
            "stable": review(seeds.next(), trials, [60, 95]),
            "held_out_skill_reversal": review(seeds.next(), trials, [95, 60])
        }
    })
}

// SplitMix64. Each condition and each trial starts a separate stream.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn shuffle<T>(&mut self, values: &mut [T]) {
        for i in (1..values.len()).rev() {
            let j = self.next() % (i as u64 + 1);
            values.swap(i, j as usize);
        }
    }

    fn event(&mut self, percent: u32) -> bool {
        self.next() % 100 < u64::from(percent)
    }
}

#[derive(Default)]
pub(crate) struct Score {
    hits: u32,
    first_miss: Option<u64>,
}

impl Score {
    pub(crate) fn record(&mut self, hit: bool, seed: u64) {
        self.hits += u32::from(hit);
        if !hit {
            self.first_miss.get_or_insert(seed);
        }
    }

    pub(crate) fn report(&self, trials: u32) -> Value {
        let n = f64::from(trials);
        let p = f64::from(self.hits) / n;
        let z = 1.96;
        let a = z * z / n;
        let half = z * ((p * (1.0 - p) + a / 4.0) / n).sqrt();
        let center = p + a / 2.0;
        json!({"total":trials,"hits": self.hits, "failures": trials - self.hits, "rate": p,
            "wilson95": [((center - half)/(1.0 + a)).max(0.0), ((center + half)/(1.0 + a)).min(1.0)],
            "first_failure_seed": self.first_miss})
    }
}

const PRACTICE: u32 = 20;

fn revalue<const N: usize>(seed: u64, trials: u32) -> Value {
    let mut stream = Rng(seed);
    let mut switched = Score::default();
    let mut stable = Score::default();
    let mut cached = Score::default();
    let mut learned = Score::default();
    let mut no_links = Score::default();
    for _ in 0..trials {
        let trial = stream.next();
        let mut rng = Rng(trial);
        let mut target: [usize; N] = std::array::from_fn(|i| i);
        rng.shuffle(&mut target);
        let mut counts = [[0_u32; N]; N];
        // Equal-cost actions. Randomly perturbed terminal transitions form
        // the only evidence linking actions to outcomes.
        for (row, &terminal) in counts.iter_mut().zip(&target) {
            for _ in 0..PRACTICE {
                let observed = if rng.event(80) {
                    terminal
                } else {
                    (terminal + 1) % N
                };
                row[observed] += 1;
            }
        }
        let mut before = [1; N];
        before[0] = 3;
        let mut after = before;
        after.swap(0, 1);
        let mut actions: [usize; N] = std::array::from_fn(|i| i);
        rng.shuffle(&mut actions);
        let pick = |order: [usize; N], values: [u32; N]| {
            order
                .into_iter()
                .max_by_key(|&action| {
                    counts[action]
                        .iter()
                        .zip(values)
                        .map(|(n, v)| n * v)
                        .sum::<u32>()
                })
                .expect("non-empty action set")
        };
        let first = pick(actions, before);
        let revised = pick(actions, after);
        let indexed = actions
            .into_iter()
            .max_by_key(|&i| after[i])
            .expect("non-empty action set");
        actions.reverse();
        let reordered = pick(actions, before);
        // Score only after freezing the choices. The evaluator alone knows target.
        switched.record(target[first] == 0 && target[revised] == 1, trial);
        stable.record(reordered == first, trial);
        cached.record(target[first] == 1, trial);
        learned.record(target[revised] == 1, trial);
        no_links.record(target[indexed] == 1, trial);
    }
    json!({"seed": seed, "correct_switch": switched.report(trials),
        "stable_under_reordering": stable.report(trials),
        "net_switch_rate": (f64::from(switched.hits) - f64::from(trials - stable.hits)) / f64::from(trials),
        "learned_final_accuracy": learned.report(trials),
        "cached_final_accuracy": cached.report(trials), "index_only_final_accuracy": no_links.report(trials)})
}

const COST: f64 = 0.1;
const SAMPLES: u32 = 256;

fn posterior(successes: u32, observed: u32) -> f64 {
    (f64::from(successes) + 1.0) / (f64::from(observed) + 2.0)
}

fn intervention(seed: u64, trials: u32, act: u32, wait: Option<u32>) -> Value {
    let mut stream = Rng(seed);
    let mut causal = Score::default();
    let mut marginal = Score::default();
    let mut executions = 0;
    let mut unknown = 0;
    for _ in 0..trials {
        let trial = stream.next();
        let mut rng = Rng(trial);
        let mut history = |p| {
            let hits = (0..SAMPLES).map(|_| u32::from(rng.event(p))).sum();
            posterior(hits, SAMPLES)
        };
        let treated = history(act);
        let control = wait.map(history);
        let decision = control.map(|p| treated - p > COST);
        executions += u32::from(decision == Some(true));
        unknown += u32::from(decision.is_none());
        // Verifier uses the simulator's expected utilities, not sampled outcomes.
        let best = wait.map(|p| f64::from(act) - 100.0 * COST > f64::from(p));
        causal.record(decision == best, trial);
        marginal.record(Some(treated > COST) == best, trial);
    }
    json!({"seed":seed, "act_pct":act, "wait_pct":wait,
        "execute":executions, "wait":trials - executions - unknown, "unknown":unknown,
        "incremental_accuracy":causal.report(trials), "act_only_accuracy":marginal.report(trials)})
}

#[derive(Default)]
struct Audit {
    selected_weaker_visible: Score,
    all_correct: Score,
    reviews: u32,
    corrected: u64,
    damaged: u64,
    brier: f64,
}

fn review(seed: u64, trials: u32, reliability: [u32; 2]) -> Value {
    let mut stream = Rng(seed);
    let mut groups: [Audit; 3] = Default::default();
    let mut initial_errors = 0_u64;
    for _ in 0..trials {
        let trial = stream.next();
        let mut rng = Rng(trial);
        // Equal apparent misses. One sensor made errors, the other lost reports.
        let mut skills = [(reliability[0], 8, 0), (reliability[1], 0, 8)];
        rng.shuffle(&mut skills);
        let mut tasks = [(0, true), (0, false), (1, true), (1, false)];
        rng.shuffle(&mut tasks);
        let key = tasks.map(|_| rng.event(50));
        let initial: [bool; 4] = std::array::from_fn(|i| key[i] == rng.event(skills[tasks[i].0].0));
        // Commit all four answers, confidence scores and exactly one review
        // choice per arm before any review result is generated.
        let history = skills.map(|(_, errors, missing)| (errors, missing));
        let confidence = tasks.map(|(skill, _)| {
            let (errors, missing) = history[skill];
            let passed = 20 - errors - missing;
            [0.8, posterior(passed, 20), posterior(passed, 20 - missing)]
        });
        let decisions = [0, 1, 2].map(|group| {
            (0..4)
                .filter(|&i| tasks[i].1)
                .min_by(|&i, &j| confidence[i][group].total_cmp(&confidence[j][group]))
                .expect("two visible review channels")
        });
        // Common random numbers for paired comparisons. A hidden channel
        // cannot produce a receipt even if the allocation policy regresses.
        let second: [Option<bool>; 4] =
            std::array::from_fn(|i| tasks[i].1.then(|| key[i] == rng.event(95)));
        initial_errors += (0..4).filter(|&i| initial[i] != key[i]).count() as u64;
        for (idx, (group, selected)) in groups.iter_mut().zip(decisions).enumerate() {
            let mut revised = initial;
            if let Some(answer) = second[selected] {
                group.reviews += 1;
                revised[selected] = answer;
            }
            group.selected_weaker_visible.record(
                skills[tasks[selected].0].0 == reliability[0].min(reliability[1])
                    && tasks[selected].1,
                trial,
            );
            group.all_correct.record(revised == key, trial);
            group.corrected +=
                u64::from(initial[selected] != key[selected] && revised[selected] == key[selected]);
            group.damaged +=
                u64::from(initial[selected] == key[selected] && revised[selected] != key[selected]);
            for i in 0..4 {
                group.brier += (confidence[i][idx] - f64::from(initial[i] == key[i])).powi(2);
            }
        }
    }
    let [fixed, raw, conditioned] = groups.map(|g| {
        let errors = initial_errors - g.corrected + g.damaged;
        json!({"reviewed_weaker_visible":g.selected_weaker_visible.report(trials),
            "entire_batch_correct":g.all_correct.report(trials),
            "initial_brier":g.brier / (4.0 * f64::from(trials)),
            "reviews":g.reviews, "corrected":g.corrected, "damaged":g.damaged,
            "final_errors":errors, "final_error_rate":errors as f64 / (4.0*f64::from(trials))})
    });
    json!({"seed":seed, "accuracy_after_errors_vs_after_outage_pct":reliability, "initial_errors":initial_errors,
        "fixed_confidence":fixed, "missing_as_failure":raw, "conditional":conditioned})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revalues_learned_outcomes_without_followup() {
        let result = revalue::<3>(42, 128);
        assert!(result["correct_switch"]["hits"].as_u64().unwrap() > 120);
        assert!(result["stable_under_reordering"]["hits"].as_u64().unwrap() > 120);
        assert!(
            result["index_only_final_accuracy"]["failures"]
                .as_u64()
                .unwrap()
                > 50
        );
    }

    #[test]
    fn weighs_control_arm_and_preserves_unknown() {
        let report = evaluate(42, 64);
        let e = &report["E3"];
        assert_eq!(e["A"]["wait"], 64);
        assert_eq!(e["B"]["execute"], 64);
        assert_eq!(e["missing_control"]["unknown"], 64);
        assert!(e["held_out_small_lift"]["wait"].as_u64().unwrap() > 48);
        assert_ne!(e["A"]["seed"], e["B"]["seed"]);
        assert_eq!(evaluate(42, 64), report);
    }

    #[test]
    fn reviews_once_after_confidence_and_exposes_negative_transfer() {
        let e = &evaluate(42, 128)["E5"];
        let stable = &e["stable"];
        let reversal = &e["held_out_skill_reversal"];
        let errors = |world: &Value, arm: &str| world[arm]["final_errors"].as_u64().unwrap();
        assert_eq!(
            stable["conditional"]["reviewed_weaker_visible"]["hits"],
            128
        );
        assert_eq!(
            reversal["conditional"]["reviewed_weaker_visible"]["hits"],
            0
        );
        for arm in ["fixed_confidence", "missing_as_failure", "conditional"] {
            assert_eq!(stable[arm]["reviews"], 128);
            assert_eq!(reversal[arm]["reviews"], 128);
        }
        assert!(errors(stable, "conditional") < errors(stable, "missing_as_failure"));
        assert!(errors(reversal, "conditional") > errors(reversal, "fixed_confidence"));
    }
}
