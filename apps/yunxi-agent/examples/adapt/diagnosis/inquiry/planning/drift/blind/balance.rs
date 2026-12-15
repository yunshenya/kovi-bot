// SPDX-License-Identifier: GPL-3.0-only
//! Cross the observer and acquisition policy on a single pre-receipt forecast.
use super::{Accounts, Calibration, Failure, Paid, Policy, Prices, Rule, Study};
use serde::Serialize;

pub(super) struct Frame<'a> {
    pub(super) calibration: &'a Calibration,
    pub(super) rule: &'a Rule,
    pub(super) prior: [f64; 3],
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    balanced: Paid,
    observer: Paid,
    pricing: Paid,
    selective: Paid,
    greedy: Paid,
    slow: Paid,
}

impl Frame<'_> {
    pub(super) fn run(&self, study: &Study, accounts: &mut Accounts, failure: &Failure<'_>) -> Run {
        let prices = accounts.prices;
        let s = failure.snapshot;
        let mut choose = |i, p, policy| study.choose(accounts, failure, i, p, policy);
        Run {
            prices,
            balanced: choose(0, self.prior, Policy::Dynamic(self.calibration)),
            observer: choose(1, self.prior, Policy::Selective(self.rule)),
            pricing: choose(2, s.adaptive, Policy::Dynamic(self.calibration)),
            selective: choose(3, s.adaptive, Policy::Selective(self.rule)),
            greedy: choose(4, s.adaptive, Policy::Greedy),
            slow: choose(5, s.slow, Policy::Standard),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, PRICES, Purchases, Terms, World, balance, budget, repeat};
    use super::*;
    use serde_json::Value;

    #[test]
    fn forecasts_precede_receipts_and_each_ablation_spends_its_own_budget() {
        let mut output = vec![];
        let mut reference = vec![];
        balance(&mut output, 53, 2).unwrap();
        repeat(&mut reference, 53, 2).unwrap();
        let mut rows = serde_json::Deserializer::from_slice(&output).into_iter::<Value>();
        let mut old = serde_json::Deserializer::from_slice(&reference).into_iter::<Value>();
        let study = Study::load().unwrap();
        let model = Calibration::load().unwrap();
        let rule = Rule::load().unwrap();
        let mut distinct = [false; 2];
        for stream in 0..2 {
            let mut state = model.plastic.initial();
            let mut wallets = [[600; 3], [1200; 3], [600; 3]];
            let mut purchases = [[Purchases::default(); 3]; 3];
            for tick in 0..180 {
                let row = rows.next().unwrap().unwrap();
                let prior = old.next().unwrap().unwrap();
                let forecast = model.plastic.predict(&state);
                let observed: [f64; 3] =
                    serde_json::from_value(row["snapshot"]["balanced"].clone()).unwrap();
                for (seen, expected) in observed.into_iter().zip(forecast) {
                    assert!((seen - expected).abs() < 1e-10);
                }
                let (id, _, _, _, world) = World::hidden(53, stream, tick, true);
                assert_eq!(row["world"], id);
                let event = Incident::begin(&world, &study.controller);
                let (expected, emitted) = event.receipt();
                let symbol = usize::from(event.passed()) + 2 * usize::from(expected != emitted);
                model.plastic.advance(&mut state, symbol);
                if event.passed() {
                    assert!(row.get("runs").is_none());
                    continue;
                }
                let context = event.context(world.original());
                let x = context.features([None; 3]);
                let adaptive: [f64; 3] =
                    serde_json::from_value(prior["snapshot"]["adaptive"].clone()).unwrap();
                for (j, prices) in [PRICES[2], PRICES[2], PRICES[0]].into_iter().enumerate() {
                    let run = &row["runs"][j];
                    assert_eq!(run.as_object().unwrap().len(), 7);
                    for name in ["prices", "selective", "greedy", "slow"] {
                        assert_eq!(run[name], prior["runs"][j][name]);
                    }
                    for (i, name) in ["balanced", "observer", "pricing"].into_iter().enumerate() {
                        let paid = &run[name];
                        let cash = &mut wallets[j][i];
                        assert_eq!(paid["before"], *cash);
                        let recent = purchases[j][i].recent(tick, &x);
                        let p = if i == 2 { adaptive } else { forecast };
                        let terms = if i == 1 {
                            let base = study.net.observer.budget.premium(prices, 179 - tick, *cash);
                            Terms {
                                premium: (u32::from(base) * u32::from(rule.scale) / 100) as u16,
                                surcharge: recent.map(|v| if v { rule.fee } else { 0 }),
                            }
                        } else {
                            model.terms(p, prices, 179 - tick, *cash, recent)
                        };
                        assert_eq!(paid["premium"], terms.premium);
                        let [a, b, c] = p;
                        let (decision, cause, confidence) = budget::decide(
                            &study.net,
                            &context,
                            [a, b, c, a * a, b * b, c * c],
                            prices,
                            terms,
                            cash,
                            |k| context.read(&world, k),
                        );
                        purchases[j][i].record(tick, &x, &decision.path);
                        assert_eq!(paid["path"], serde_json::to_value(&decision.path).unwrap());
                        assert_eq!(paid["after"], *cash);
                        assert_eq!(paid["prediction"], cause);
                        assert!((paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
                        if i > 0 {
                            distinct[i - 1] |= paid["path"] != run["balanced"]["path"];
                        }
                    }
                }
            }
        }
        assert!(rows.next().is_none() && old.next().is_none());
        assert_eq!(distinct, [true; 2]);
    }
}
