// SPDX-License-Identifier: GPL-3.0-only
//! Compare attainable value, reserve pricing and the need for a second reading.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Result, Study, horizon, joint_trial::Prediction,
    outlook, realize, regret, regret_trial, scarcity, speed,
};
use serde::Serialize;

pub(super) struct Models {
    pub(super) realize: realize::Model,
    pub(super) prior: regret_trial::Models,
}

#[derive(Serialize)]
pub(super) struct Run<T = Paid> {
    prices: Prices,
    realize: T,
    stacked: T,
    wait_only: T,
    value_only: T,
    neither: T,
    no_pair: T,
    single: T,
    regret: T,
    outlook: T,
    adaptive: T,
    no_loss: T,
}

impl Models {
    pub(super) fn load() -> Result<Self> {
        Ok(Self {
            realize: realize::Model::load()?,
            prior: regret_trial::Models::load()?,
        })
    }

    fn accounts<'a, T>(
        &'a self,
        prices: Prices,
        mut choose: impl FnMut(usize, Inquiry<'a>) -> T,
    ) -> Run<T> {
        let plan = |mode| Inquiry::Realize(self, mode);
        let old = &self.prior;
        Run {
            prices,
            realize: choose(0, plan(realize::Mode::Full)),
            stacked: choose(1, plan(realize::Mode::Stacked)),
            wait_only: choose(2, plan(realize::Mode::WaitOnly)),
            value_only: choose(3, plan(realize::Mode::ValueOnly)),
            neither: choose(4, plan(realize::Mode::Neither)),
            no_pair: choose(5, plan(realize::Mode::NoPair)),
            single: choose(6, plan(realize::Mode::Single)),
            regret: choose(7, Inquiry::Regret(old, regret::Mode::Full)),
            outlook: choose(
                8,
                Inquiry::Outlook(&old.outlook, &old.scarcity, outlook::Mode::Full),
            ),
            adaptive: choose(
                9,
                Inquiry::Scarcity(&old.scarcity, scarcity::Mode::Adaptive),
            ),
            no_loss: choose(10, Inquiry::Regret(old, regret::Mode::NoLoss)),
        }
    }
}

impl horizon::Frame<'_> {
    pub(super) fn realize(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        next: Prediction<'_>,
        models: &Models,
    ) -> Run {
        let forecast = speed::Forecast {
            p: next.forecast.p,
            ..self.forecast
        };
        models.accounts(accounts.prices, |i, policy| {
            study.inquire(accounts, failure, i, forecast, policy)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, PRICES, World};
    use super::*;
    use serde_json::{Value, json};

    // Calibrating a coefficient to zero can make two policies observationally identical.
    #[test]
    fn binds_every_ablation_to_its_named_policy_and_own_wallet() {
        use realize::Mode::*;
        let models = Models::load().unwrap();
        let binding = models.accounts(PRICES[2], |index, policy| (index, policy));
        assert!(matches!(
            binding,
            Run {
                realize: (0, Inquiry::Realize(_, Full)),
                stacked: (1, Inquiry::Realize(_, Stacked)),
                wait_only: (2, Inquiry::Realize(_, WaitOnly)),
                value_only: (3, Inquiry::Realize(_, ValueOnly)),
                neither: (4, Inquiry::Realize(_, Neither)),
                no_pair: (5, Inquiry::Realize(_, NoPair)),
                single: (6, Inquiry::Realize(_, Single)),
                regret: (7, Inquiry::Regret(_, regret::Mode::Full)),
                outlook: (8, Inquiry::Outlook(_, _, outlook::Mode::Full)),
                adaptive: (9, Inquiry::Scarcity(_, scarcity::Mode::Adaptive)),
                no_loss: (10, Inquiry::Regret(_, regret::Mode::NoLoss)),
                ..
            }
        ));
    }

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(|r| r.unwrap())
    }

    #[test]
    fn preserves_receipts_and_frozen_controls() {
        let (mut trial, mut old) = (vec![], vec![]);
        // This fixture distinguishes the prior from its no-loss ablation.
        realize(&mut trial, 103, 1).unwrap();
        regret(&mut old, 103, 1).unwrap();
        let mut actual = events(&trial);
        let mut expected = events(&old);
        for _ in 0..180 {
            let mut row = actual.next().unwrap();
            let mut reference = expected.next().unwrap();
            if reference["passed"] == false {
                let arms = row.as_object_mut().unwrap().remove("runs").unwrap();
                let controls = reference.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(arms.as_array().unwrap().len(), 3);
                for i in 0..3 {
                    assert_eq!(arms[i].as_object().unwrap().len(), 12);
                    for key in ["prices", "regret", "outlook", "adaptive", "no_loss"] {
                        assert_eq!(arms[i][key], controls[i][key], "{key}");
                    }
                }
            }
            assert_eq!(row, reference);
        }
        assert!(actual.next().is_none() && expected.next().is_none());
    }

    #[test]
    fn replays_only_purchased_evidence_at_the_account_balance() {
        const SEED: u32 = 103;
        let mut raw = vec![];
        realize(&mut raw, SEED, 1).unwrap();
        let models = Models::load().unwrap();
        let study = Study::load().unwrap();
        let mut wallets = [[600; 7], [1200; 7], [600; 7]];
        let mut purchases = [0; 7];
        let modes = [
            ("realize", realize::Mode::Full),
            ("stacked", realize::Mode::Stacked),
            ("wait_only", realize::Mode::WaitOnly),
            ("value_only", realize::Mode::ValueOnly),
            ("neither", realize::Mode::Neither),
            ("no_pair", realize::Mode::NoPair),
            ("single", realize::Mode::Single),
        ];
        for row in events(&raw).filter(|r| r["passed"] == false) {
            let tick = row["tick"].as_u64().unwrap() as u32;
            let (_, _, _, _, world) = World::hidden(SEED, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            let context = incident.context(world.original());
            let horizon = &row["snapshot"]["horizon"];
            let forecast = speed::Forecast {
                p: serde_json::from_value(row["snapshot"]["joint"]["p"].clone()).unwrap(),
                mode: serde_json::from_value(horizon["mode"].clone()).unwrap(),
                rate: horizon["rate"].as_f64().unwrap(),
                fixed: serde_json::from_value(horizon["fixed"].clone()).unwrap(),
            };
            for (i, wallet) in wallets.iter_mut().enumerate() {
                let run = &row["runs"][i];
                let prices = if i == 2 { PRICES[0] } else { PRICES[2] };
                assert_eq!(run["prices"], json!(prices));
                for (j, ((name, mode), cash)) in modes.into_iter().zip(wallet).enumerate() {
                    let paid = &run[name];
                    assert_eq!(paid["before"], *cash, "{name}");
                    let mut evidence = [None; 3];
                    let (decision, premium) = models.realize.acquire(
                        &context,
                        forecast,
                        prices,
                        179 - tick,
                        cash,
                        (&models.prior.scarcity, &models.prior.outlook, mode),
                        |k| {
                            let reading = context.read(&world, k);
                            assert!(evidence[k].replace(reading).is_none());
                            reading
                        },
                    );
                    assert_eq!(paid["path"], json!(decision.path), "{name}");
                    assert_eq!(paid["premium"], premium, "{name}");
                    assert_eq!(paid["evidence"], json!(evidence), "{name}");
                    assert_eq!(paid["after"], *cash, "{name}");
                    let mask = decision.path.iter().fold(0usize, |m, k| m | (1 << k));
                    assert_eq!(paid["actions"], row["branches"][mask]["actions"], "{name}");
                    let spent: u16 = decision.path.iter().map(|&k| prices[k as usize]).sum();
                    assert_eq!(paid["before"], *cash + spent, "{name}");
                    let [a, b, c] = forecast.p;
                    let (prediction, confidence) = study
                        .net
                        .diagnosis(&context.features(evidence), &[a, b, c, a * a, b * b, c * c]);
                    assert_eq!(paid["prediction"], prediction, "{name}");
                    assert!((paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
                    purchases[j] += decision.path.len();
                }
            }
        }
        assert!(purchases.iter().all(|n| *n > 0));
    }
}
