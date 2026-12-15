// SPDX-License-Identifier: GPL-3.0-only
//! Compare early withdrawal and holding with dynamic and matched purchases.
use super::{
    Accounts, Decision, Failure, Inquiry, Paid, Prices, Study, horizon,
    reserve::{Pacing, Policy},
    revert, speed,
};
use serde::Serialize;

#[derive(Clone, Copy)]
pub(super) struct Prediction<'a> {
    pub(super) policy: &'a Policy,
    pub(super) cutoffs: &'a [f64; 6],
    pub(super) original: [f64; 3],
    pub(super) review: [f64; 3],
    pub(super) forecast: revert::Forecast,
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    revert: Paid,
    hold: Paid,
    allocate: Paid,
    review: Paid,
    quota: Paid,
    quota_hold: Paid,
    quota_old: Paid,
    early: Paid,
}

pub(super) struct Quota<'a> {
    // Count initial failures already completed, independent of any retries.
    pub(super) failures: u16,
    pub(super) cutoffs: Option<&'a [f64; 6]>,
}

impl Quota<'_> {
    pub(super) fn acquire(
        self,
        limit: u16,
        cash: &mut u16,
        price: u16,
        value: impl FnOnce() -> f64,
        mut read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        // One repeat experiment per seven failures. Its wallet records
        // whether this block's slot is gone, even in the larger budget arm.
        let block = self.failures / 7;
        let position = usize::from(self.failures % 7);
        let mut decision = Decision {
            path: vec![],
            evidence: [None; 3],
            cause: None,
        };
        if block < 12
            && *cash >= price
            && limit - *cash == block * price
            && self
                .cutoffs
                .is_none_or(|rates| position == 6 || value() >= rates[5 - position])
        {
            *cash -= price;
            decision.evidence[2] = Some(read(2));
            decision.path.push(2);
        }
        (decision, 0)
    }
}

impl horizon::Frame<'_> {
    pub(super) fn revert(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        next: Prediction<'_>,
        failures: u16,
    ) -> Run {
        let prices = accounts.prices;
        let mut choose = |i, p, policy| {
            let forecast = speed::Forecast { p, ..self.forecast };
            study.inquire(accounts, failure, i, forecast, policy)
        };
        let dynamic = || Inquiry::Pivot(next.policy, Pacing::Dynamic);
        let matched = |cutoffs| Inquiry::Quota(next.policy, Quota { failures, cutoffs });
        let learned = || matched(Some(next.cutoffs));
        Run {
            prices,
            revert: choose(0, next.forecast.p, dynamic()),
            hold: choose(1, next.forecast.hold, dynamic()),
            allocate: choose(2, next.original, dynamic()),
            review: choose(3, next.review, dynamic()),
            quota: choose(4, next.forecast.p, learned()),
            quota_hold: choose(5, next.forecast.hold, learned()),
            quota_old: choose(6, next.original, learned()),
            early: choose(7, next.original, matched(None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        History, Incident, Opportunity, PRICES, Reserve, World, pivot, review, revise,
    };
    use super::*;
    use serde_json::Value;

    #[test]
    fn quota_charges_for_one_repeat_only_and_never_peeks() {
        let thresholds = [1., 2., 3., 4., 5., 6.];
        for (limit, price) in [(600, 50), (1200, 50), (600, 10)] {
            for early in [false, true] {
                let mut cash = limit;
                for failures in 0..98 {
                    let block = failures / 7;
                    let position = failures % 7;
                    let target = if early { 0 } else { block % 7 };
                    let buy = block < 12 && position == target;
                    let quota = Quota {
                        failures,
                        cutoffs: (!early).then_some(&thresholds),
                    };
                    let mut reads = 0;
                    let (decision, premium) = quota.acquire(
                        limit,
                        &mut cash,
                        price,
                        || {
                            assert!(!early && position <= target && position < 6 && block < 12);
                            f64::from(6 - position) - if buy { 0. } else { 0.25 }
                        },
                        |k| {
                            assert_eq!(k, 2);
                            reads += 1;
                            3
                        },
                    );
                    assert_eq!(premium, 0);
                    assert_eq!(reads, usize::from(buy));
                    assert_eq!(decision.path, if buy { vec![2] } else { vec![] });
                    assert_eq!(decision.evidence, [None, None, buy.then_some(3)]);
                    let total = (block + u16::from(position >= target)).min(12);
                    assert_eq!(cash, limit - total * price);
                }
            }
        }
        let mut cash = 49;
        let quota = Quota {
            failures: 6,
            cutoffs: Some(&thresholds),
        };
        let (decision, _) = quota.acquire(49, &mut cash, 50, || unreachable!(), |_| unreachable!());
        assert!(decision.path.is_empty() && cash == 49);
    }

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    fn triple(v: &Value) -> [f64; 3] {
        serde_json::from_value(v.clone()).unwrap()
    }

    #[test]
    fn trials_use_the_review_prefix_and_leave_control_wallets_unchanged() {
        verify_prefix(false, 2, revert::Model::load().unwrap());
    }

    #[test]
    fn balanced_uses_the_second_calibration_on_the_same_review_prefix() {
        verify_prefix(true, 1, revert::Model::balanced().unwrap());
    }

    fn verify_prefix(balanced: bool, streams: u32, model: revert::Model) {
        let mut raw = vec![];
        let mut baseline = vec![];
        revert(&mut raw, 53, streams, balanced).unwrap();
        review(&mut baseline, 53, streams).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&baseline);
        let emission = revise::Model::load().unwrap().emission;
        for _ in 0..streams {
            let mut state = model.initial();
            let mut x = [0.; 32];
            let mut failures = 0;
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
                let expected = model.predict(&mut state, &x, triple(&prior["pivot"]["p"]));
                let actual = row["snapshot"]
                    .as_object_mut()
                    .unwrap()
                    .remove("revert")
                    .unwrap();
                for (key, p) in [("p", expected.p), ("hold", expected.hold)] {
                    for (a, b) in triple(&actual[key]).into_iter().zip(p) {
                        assert!((a - b).abs() < 1e-10);
                    }
                }
                assert_eq!(actual["event"], expected.event);
                assert_eq!(actual["age"], expected.age);
                assert_eq!(actual["target"], expected.target);
                assert_eq!(actual["mode"], expected.mode);
                assert!((actual["gain"].as_f64().unwrap() - expected.gain).abs() < 1e-10);
                if control["passed"] == false {
                    let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                    let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                    assert_eq!(runs.as_array().unwrap().len(), 3);
                    for j in 0..3 {
                        for key in ["prices", "allocate", "review"] {
                            assert_eq!(runs[j][key], reference[j][key], "{key}");
                        }
                        assert_eq!(
                            runs[j]["early"]["path"].as_array().unwrap().len(),
                            usize::from(failures < 84 && failures % 7 == 0)
                        );
                    }
                    failures += 1;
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
        }
        assert!(rows.next().is_none() && controls.next().is_none());
    }

    #[test]
    fn each_wallet_prices_and_diagnoses_using_its_own_distribution() {
        let study = Study::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let opportunity = Opportunity::load().unwrap();
        let prior = opportunity.speed.predict(&opportunity.speed.initial());
        let forecast = reserve.lead.predict(&reserve.lead.initial(), prior);
        let frame = horizon::Frame {
            opportunity: &opportunity,
            prior,
            reserve: &reserve,
            forecast,
        };
        let policy = pivot::Model::load().unwrap().policy;
        let cutoffs = revert::Model::load().unwrap().cutoffs;
        // Distinct predictions make accidental reuse of a different arm visible
        // even when the fitted gate declines every proposal on a short stream.
        let next = Prediction {
            policy: &policy,
            cutoffs: &cutoffs,
            original: [0.9, 0.05, 0.05],
            review: [0.4, 0.4, 0.2],
            forecast: revert::Forecast {
                p: [0.05, 0.9, 0.05],
                hold: [0.05, 0.05, 0.9],
                age: 1,
                target: 2,
                event: "undo",
                mode: 1,
                gain: -0.2,
            },
        };
        let [a, b, c, d] = [
            next.forecast.p,
            next.forecast.hold,
            next.original,
            next.review,
        ];
        let mut accounts = Accounts::new(PRICES[2], 1200);
        let mut cash = [1200; 8];
        let mut taken = [false; 8];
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
            let run = frame.revert(&study, &mut accounts, &failure, next, failures);
            let arms = [
                run.revert,
                run.hold,
                run.allocate,
                run.review,
                run.quota,
                run.quota_hold,
                run.quota_old,
                run.early,
            ];
            let position = usize::from(failures % 7);
            if position == 0 {
                taken.fill(false);
            }
            for (i, (paid, p)) in arms.into_iter().zip([a, b, c, d, a, b, c, c]).enumerate() {
                let f = speed::Forecast { p, ..forecast };
                assert_eq!(paid.before, cash[i]);
                let mut evidence = [None; 3];
                let mut path = vec![];
                if i < 4 {
                    let (decision, premium) = policy.acquire(
                        &context,
                        f,
                        PRICES[2],
                        179 - tick,
                        &mut cash[i],
                        Pacing::Dynamic,
                        |k| context.read(&world, k),
                    );
                    evidence = decision.evidence;
                    path = decision.path;
                    assert_eq!(paid.premium, premium);
                } else {
                    let required = i == 7
                        || position == 6
                        || policy.test_value(&context, f) >= cutoffs[5 - position];
                    if failures < 84 && !taken[i] && required {
                        taken[i] = true;
                        cash[i] -= 50;
                        evidence[2] = Some(context.read(&world, 2));
                        path.push(2);
                    }
                    assert_eq!(paid.premium, 0);
                }
                assert_eq!(paid.after, cash[i]);
                assert_eq!(paid.choice.decision.path, path);
                assert_eq!(paid.choice.decision.evidence, evidence);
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
        assert_eq!(cash[4..], [600; 4]);
    }
}
