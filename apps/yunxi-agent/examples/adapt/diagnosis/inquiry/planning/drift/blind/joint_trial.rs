// SPDX-License-Identifier: GPL-3.0-only
//! Cross the same five forecasts with independent dynamic and equal-quota accounts.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Study, horizon, joint,
    reserve::Pacing,
    revert_trial::{self, Quota},
    speed,
};
use serde::Serialize;

#[derive(Clone, Copy)]
pub(super) struct Prediction<'a> {
    pub(super) model: &'a joint::Model,
    pub(super) earlier: revert_trial::Prediction<'a>,
    pub(super) forecast: joint::Forecast,
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    joint: Paid,
    detached: Paid,
    prior: Paid,
    blind: Paid,
    legacy: Paid,
    slot: Paid,
    slot_detached: Paid,
    slot_prior: Paid,
    slot_blind: Paid,
    previous: Paid,
}

#[derive(Serialize)]
pub(super) struct Cost {
    prices: Prices,
    unit: Paid,
    unit_detached: Paid,
    unit_prior: Paid,
    unit_blind: Paid,
    joint: Paid,
    legacy: Paid,
}

fn slot(pair: &joint::Pair, failures: u16) -> Inquiry<'_> {
    Inquiry::Slot(
        pair,
        Quota {
            failures,
            cutoffs: Some(&pair.cutoffs),
        },
    )
}

impl horizon::Frame<'_> {
    // Keep the bid network and reserve table frozen. Only the weight on
    // subsequent hits differs from the original dynamic accounts.
    pub(super) fn cost(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        Prediction {
            model,
            earlier,
            forecast,
        }: Prediction<'_>,
    ) -> Cost {
        let prices = accounts.prices;
        let mut choose = |i, p, policy| {
            let f = speed::Forecast { p, ..self.forecast };
            study.inquire(accounts, failure, i, f, policy)
        };
        let unit = |pair| Inquiry::Unit(earlier.policy, pair);
        Cost {
            prices,
            unit: choose(0, forecast.p, unit(&model.joint)),
            unit_detached: choose(1, forecast.detached, unit(&model.detached)),
            unit_prior: choose(2, earlier.original, unit(&model.joint)),
            unit_blind: choose(3, [1. / 3.; 3], unit(&model.joint)),
            joint: choose(4, forecast.p, Inquiry::Joint(earlier.policy, &model.joint)),
            legacy: choose(
                5,
                earlier.forecast.p,
                Inquiry::Pivot(earlier.policy, Pacing::Dynamic),
            ),
        }
    }

    pub(super) fn joint(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        Prediction {
            model,
            earlier,
            forecast,
        }: Prediction<'_>,
        failures: u16,
    ) -> Run {
        let prices = accounts.prices;
        let mut choose = |i, p, policy| {
            let f = speed::Forecast { p, ..self.forecast };
            study.inquire(accounts, failure, i, f, policy)
        };
        let trained = &model.joint;
        let detached = &model.detached;
        let uniform = [1. / 3.; 3];
        let dynamic = |pair| Inquiry::Joint(earlier.policy, pair);
        Run {
            prices,
            joint: choose(0, forecast.p, dynamic(trained)),
            detached: choose(1, forecast.detached, dynamic(detached)),
            prior: choose(2, earlier.original, dynamic(trained)),
            blind: choose(3, uniform, dynamic(trained)),
            legacy: choose(
                4,
                earlier.forecast.p,
                Inquiry::Pivot(earlier.policy, Pacing::Dynamic),
            ),
            slot: choose(5, forecast.p, slot(trained, failures)),
            slot_detached: choose(6, forecast.detached, slot(detached, failures)),
            slot_prior: choose(7, earlier.original, slot(trained, failures)),
            slot_blind: choose(8, uniform, slot(trained, failures)),
            previous: choose(
                9,
                earlier.forecast.p,
                Inquiry::Quota(
                    earlier.policy,
                    Quota {
                        failures,
                        cutoffs: Some(earlier.cutoffs),
                    },
                ),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        History, Incident, Opportunity, PRICES, Reserve, World, pivot, reserve, revert, revise,
    };
    use super::*;
    use serde_json::{Value, json};

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    fn triple(v: &Value) -> [f64; 3] {
        serde_json::from_value(v.clone()).unwrap()
    }

    #[test]
    fn joint_preserves_the_balanced_prefix_and_legacy_purchases() {
        let mut raw = vec![];
        let mut baseline = vec![];
        joint(&mut raw, 53, 1, false).unwrap();
        revert(&mut baseline, 53, 1, true).unwrap();
        let model = joint::Model::load().unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&baseline);
        let emission = revise::Model::load().unwrap().emission;
        let mut x = [0.; 32];
        for _ in 0..180 {
            let mut row = rows.next().unwrap();
            let mut control = controls.next().unwrap();
            let prior = &control["snapshot"];
            for (i, (name, field)) in [
                ("trust", "p"),
                ("revise", "raw"),
                ("switch", "p"),
                ("switch", "future"),
                ("horizon", "mode"),
            ]
            .into_iter()
            .enumerate()
            {
                x[3 * i..3 * i + 3].copy_from_slice(&triple(&prior[name][field]));
            }
            x[15] = prior["trust"]["temperature"].as_f64().unwrap();
            x[16] = prior["horizon"]["rate"].as_f64().unwrap();

            let expected = model.predict(&x, triple(&prior["revert"]["p"]));
            let actual = row["snapshot"]
                .as_object_mut()
                .unwrap()
                .remove("joint")
                .unwrap();
            assert_eq!(actual.as_object().unwrap().len(), 4);
            for (key, p) in [
                ("p", expected.p),
                ("now", expected.now),
                ("later", expected.later),
                ("detached", expected.detached),
            ] {
                for (a, b) in triple(&actual[key]).into_iter().zip(p) {
                    assert!((a - b).abs() < 1e-10, "{key}");
                }
            }
            if control["passed"] == false {
                let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(runs.as_array().unwrap().len(), 3);
                for j in 0..3 {
                    assert_eq!(runs[j].as_object().unwrap().len(), 11);
                    assert_eq!(runs[j]["prices"], reference[j]["prices"]);
                    assert_eq!(runs[j]["legacy"], reference[j]["revert"]);
                    assert_eq!(runs[j]["previous"], reference[j]["quota"]);
                }
            }
            assert_eq!(row, control);
            let changed = usize::from(control["expected"] != control["emitted"]);
            let symbol = control["echo"]
                .as_u64()
                .map_or(changed, |n| 2 + 5 * changed + n as usize);
            let evidence = emission.map(|p| p[symbol]);
            let mean = evidence.iter().sum::<f64>() / 3.;
            x.copy_within(17..29, 20);
            x[17..20].copy_from_slice(&evidence.map(|p| (p / mean).ln()));
        }

        assert!(rows.next().is_none() && controls.next().is_none());
    }

    #[test]
    fn cost_keeps_the_forecasts_and_both_dynamic_controls() {
        let mut raw = vec![];
        let mut baseline = vec![];
        joint(&mut raw, 53, 1, true).unwrap();
        joint(&mut baseline, 53, 1, false).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&baseline);
        let mut changed = false;
        for _ in 0..180 {
            let mut row = rows.next().unwrap();
            let mut control = controls.next().unwrap();
            if control["passed"] == false {
                let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(runs.as_array().unwrap().len(), 3);
                for j in 0..3 {
                    assert_eq!(runs[j].as_object().unwrap().len(), 7);
                    for key in ["prices", "joint", "legacy"] {
                        assert_eq!(runs[j][key], reference[j][key], "{key}");
                    }
                    for key in ["unit", "unit_detached", "unit_prior", "unit_blind"] {
                        assert!(runs[j][key]["path"].is_array(), "{key}");
                    }
                    changed |= runs[j]["unit"]["path"] != runs[j]["joint"]["path"];
                }
            }
            assert_eq!(row, control);
        }
        assert!(rows.next().is_none() && controls.next().is_none());
        assert!(changed);
    }

    fn frame<'a>(opportunity: &'a Opportunity, reserve: &'a Reserve) -> horizon::Frame<'a> {
        let prior = opportunity.speed.predict(&opportunity.speed.initial());
        let forecast = reserve.lead.predict(&reserve.lead.initial(), prior);
        horizon::Frame {
            opportunity,
            prior,
            reserve,
            forecast,
        }
    }

    fn prediction<'a>(
        model: &'a joint::Model,
        policy: &'a reserve::Policy,
        cutoffs: &'a [f64; 6],
    ) -> Prediction<'a> {
        let earlier = revert_trial::Prediction {
            policy,
            cutoffs,
            original: [0.9, 0.05, 0.05],
            review: [0.4, 0.4, 0.2],
            forecast: revert::Forecast {
                p: [0.15, 0.2, 0.65],
                hold: [0.25, 0.15, 0.6],
                age: 1,
                target: 2,
                event: "undo",
                mode: 1,
                gain: -0.2,
            },
        };
        let forecast = joint::Forecast {
            p: [0.02, 0.94, 0.04],
            detached: [0.01, 0.01, 0.98],
            now: [0.02, 0.96, 0.02],
            later: [0.02, 0.86, 0.12],
        };
        Prediction {
            model,
            earlier,
            forecast,
        }
    }

    // Keep the five distributions distinct, even if trained heads converge.
    fn priors(next: Prediction<'_>) -> [[f64; 3]; 5] {
        [
            next.forecast.p,
            next.forecast.detached,
            next.earlier.original,
            [1. / 3.; 3],
            next.earlier.forecast.p,
        ]
    }

    // The fitted heads often buy the same experiment. Distinct bids make
    // either a swapped head or a shared prior visible in the purchased path.
    fn bids(shift: usize, cutoff: f64) -> joint::Pair {
        let layer = |bias: Vec<f64>| json!({"weight": vec![[0.; 32]; bias.len()], "bias": bias});
        let head = |bias| json!({"hidden": layer(vec![0.; 32]), "output": layer(bias)});
        let mut gains = vec![0.; 21];
        for (regime, gain) in [6., 8., 12.].into_iter().enumerate() {
            gains[3 + 6 * regime + (regime + shift) % 3] = gain;
        }
        serde_json::from_value(json!({
            "observer": head(vec![0.; 6]),
            "action": head(gains),
            "cutoffs": vec![cutoff; 6],
        }))
        .unwrap()
    }

    #[test]
    fn dynamic_and_slot_accounts_keep_their_own_predictions() {
        let study = Study::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let opportunity = Opportunity::load().unwrap();
        let frame = frame(&opportunity, &reserve);
        let policy = pivot::Model::load().unwrap().policy;
        let cutoffs = revert::Model::balanced().unwrap().cutoffs;
        let mut model = joint::Model::load().unwrap();
        // Distinct policies expose shared accounts and swapped action heads.
        model.joint = bids(0, 100.);
        model.detached = bids(1, -100.);
        let next = prediction(&model, &policy, &cutoffs);
        let probabilities = priors(next);
        let mut accounts = Accounts::new(PRICES[2], 1200);
        let mut cash = [1200; 10];
        let mut failures = 0;
        for tick in 0..180 {
            let (_, _, _, _, world) = World::hidden(53, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            if incident.passed() {
                continue;
            }
            let context = incident.context(world.original());
            let failure = Failure {
                world: &world,
                incident: &incident,
                context: &context,
                snapshot: History::default().snapshot(&study.net.observer.context),
                drift: [0.; 6],
                future_devices: 179 - tick,
            };

            let run = frame.joint(&study, &mut accounts, &failure, next, failures);
            let arms = [
                run.joint,
                run.detached,
                run.prior,
                run.blind,
                run.legacy,
                run.slot,
                run.slot_detached,
                run.slot_prior,
                run.slot_blind,
                run.previous,
            ];
            for (i, paid) in arms.into_iter().enumerate() {
                let p = probabilities[i % 5];
                let f = speed::Forecast {
                    p,
                    ..frame.forecast
                };
                let prices = PRICES[2];
                let left = 179 - tick;
                let read = |k| context.read(&world, k);
                assert_eq!(paid.before, cash[i]);
                let (decision, premium) = match i {
                    0..=3 => {
                        let pair = if i == 1 {
                            &model.detached
                        } else {
                            &model.joint
                        };
                        let (_, premium) = policy.terms(prices, left, cash[i], Pacing::Dynamic);
                        pair.acquire::<3>(&context, p, prices, premium, &mut cash[i], read)
                    }
                    4 => policy.acquire(
                        &context,
                        f,
                        prices,
                        left,
                        &mut cash[i],
                        Pacing::Dynamic,
                        read,
                    ),
                    _ => {
                        let score = || match i {
                            6 => 1.,
                            9 => policy.test_value(&context, f),
                            _ => -1.,
                        };
                        let zero = [0.; 6];
                        let rates = if i == 9 { &cutoffs } else { &zero };
                        Quota {
                            failures,
                            cutoffs: Some(rates),
                        }
                        .acquire(1200, &mut cash[i], 50, score, read)
                    }
                };
                assert_eq!(paid.premium, premium);
                assert_eq!(paid.after, cash[i]);
                assert_eq!(paid.choice.decision.path, decision.path);
                assert_eq!(paid.choice.decision.evidence, decision.evidence);
                let evidence = decision.evidence;
                let [x, y, z] = p;
                let (prediction, confidence) = study
                    .net
                    .diagnosis(&context.features(evidence), &[x, y, z, x * x, y * y, z * z]);
                assert_eq!(paid.choice.prediction, prediction);
                assert!((paid.choice.confidence - confidence).abs() < 1e-10);
            }
            failures += 1;
        }
        assert!(failures >= 84);

        assert_eq!(cash[5..], [600; 5]);
    }

    #[test]
    fn slots_compare_their_own_unpaid_repeat_score_inclusively() {
        let study = Study::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let opportunity = Opportunity::load().unwrap();
        let frame = frame(&opportunity, &reserve);
        let policy = pivot::Model::load().unwrap().policy;
        let cutoffs = revert::Model::balanced().unwrap().cutoffs;
        let mut model = joint::Model::load().unwrap();
        let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
        let incident = Incident::begin(&world, &study.controller);
        let context = incident.context(world.original());
        let failure = Failure {
            world: &world,
            incident: &incident,
            context: &context,
            snapshot: History::default().snapshot(&study.net.observer.context),
            drift: [0.; 6],
            future_devices: 179,
        };
        let probabilities = priors(prediction(&model, &policy, &cutoffs));
        for (i, &p) in probabilities[..4].iter().enumerate() {
            let pair = if i == 1 {
                &model.detached
            } else {
                &model.joint
            };
            let score = pair.values(&context.features([None; 3]), p)[2];
            for (threshold, cash) in [(score, 550), (score.next_up(), 600)] {
                model.joint.cutoffs = [threshold; 6];
                model.detached.cutoffs = [threshold; 6];
                let mut accounts = Accounts::new(PRICES[2], 600);
                let next = prediction(&model, &policy, &cutoffs);
                let run = frame.joint(&study, &mut accounts, &failure, next, 0);
                let arms = [run.slot, run.slot_detached, run.slot_prior, run.slot_blind];
                assert_eq!(arms[i].after, cash, "slot {i}");
            }
        }
    }

    #[test]
    fn each_unit_account_uses_its_own_head_prior_and_balance() {
        let study = Study::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let opportunity = Opportunity::load().unwrap();
        let frame = frame(&opportunity, &reserve);
        let policy = pivot::Model::load().unwrap().policy;
        let cutoffs = revert::Model::balanced().unwrap().cutoffs;
        let mut model = joint::Model::load().unwrap();
        // Distinct policies expose shared accounts and swapped action heads.
        model.joint = bids(0, 100.);
        model.detached = bids(1, -100.);
        let next = prediction(&model, &policy, &cutoffs);
        let probabilities = priors(next);
        let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
        let incident = Incident::begin(&world, &study.controller);
        let context = incident.context(world.original());
        let failure = Failure {
            world: &world,
            incident: &incident,
            context: &context,
            snapshot: History::default().snapshot(&study.net.observer.context),
            drift: [0.; 6],
            future_devices: 179,
        };

        let prices = PRICES[2];
        let mut accounts = Accounts::new(prices, 600);
        let mut cash = [600; 4];
        for _ in 0..3 {
            let run = frame.cost(&study, &mut accounts, &failure, next);
            let arms = [run.unit, run.unit_detached, run.unit_prior, run.unit_blind];
            for (i, paid) in arms.into_iter().enumerate() {
                let p = probabilities[i];
                let pair = if i == 1 {
                    &model.detached
                } else {
                    &model.joint
                };
                assert_eq!(paid.before, cash[i]);
                let (_, premium) = policy.terms(prices, 179, cash[i], Pacing::Dynamic);
                let (decision, _) =
                    pair.acquire::<1>(&context, p, prices, premium, &mut cash[i], |k| {
                        context.read(&world, k)
                    });
                assert_eq!(paid.premium, premium);
                assert_eq!(paid.after, cash[i]);
                assert_eq!(paid.choice.decision.path, decision.path);
                assert_eq!(paid.choice.decision.evidence, decision.evidence);
                let [x, y, z] = p;
                let (prediction, confidence) = study.net.diagnosis(
                    &context.features(decision.evidence),
                    &[x, y, z, x * x, y * y, z * z],
                );
                assert_eq!(paid.choice.prediction, prediction);
                assert!((paid.choice.confidence - confidence).abs() < 1e-10);
            }
        }
    }
}
