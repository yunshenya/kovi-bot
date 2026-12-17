// SPDX-License-Identifier: GPL-3.0-only
//! Price the same incidents under counterfactual and frozen policies.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Result, Study, horizon, joint_trial::Prediction,
    outlook, regret, scarcity, speed,
};
use serde::Serialize;

pub(super) struct Models {
    pub(super) regret: regret::Model,
    pub(super) scarcity: scarcity::Model,
    pub(super) outlook: outlook::Model,
}

impl Models {
    pub(super) fn load() -> Result<Self> {
        Ok(Self {
            regret: regret::Model::load()?,
            scarcity: scarcity::Model::load()?,
            outlook: outlook::Model::load()?,
        })
    }
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    regret: Paid,
    uncalibrated: Paid,
    no_loss: Paid,
    no_option: Paid,
    direct: Paid,
    outlook: Paid,
    no_risk: Paid,
    adaptive: Paid,
    pooled: Paid,
    unit: Paid,
}

impl horizon::Frame<'_> {
    pub(super) fn regret(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        next: Prediction<'_>,
        models: &Models,
    ) -> Run {
        let prices = accounts.prices;
        let forecast = speed::Forecast {
            p: next.forecast.p,
            ..self.forecast
        };
        let mut choose = |i, policy| study.inquire(accounts, failure, i, forecast, policy);
        let plan = |mode| Inquiry::Regret(models, mode);
        let prior = |mode| Inquiry::Outlook(&models.outlook, &models.scarcity, mode);
        let reserve = |mode| Inquiry::Scarcity(&models.scarcity, mode);
        Run {
            prices,
            regret: choose(0, plan(regret::Mode::Full)),
            uncalibrated: choose(1, plan(regret::Mode::Uncalibrated)),
            no_loss: choose(2, plan(regret::Mode::NoLoss)),
            no_option: choose(3, plan(regret::Mode::NoOption)),
            direct: choose(4, plan(regret::Mode::Direct)),
            outlook: choose(5, prior(outlook::Mode::Full)),
            no_risk: choose(6, prior(outlook::Mode::NoRisk)),
            adaptive: choose(7, reserve(scarcity::Mode::Adaptive)),
            pooled: choose(8, reserve(scarcity::Mode::Pooled)),
            unit: choose(9, Inquiry::Unit(next.earlier.policy, &next.model.joint)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, World};
    use super::*;
    use serde_json::{Value, json};

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(|r| r.unwrap())
    }

    #[test]
    fn preserves_receipts_and_all_five_outlook_controls() {
        let (mut trial, mut old) = (vec![], vec![]);
        regret(&mut trial, 32, 1).unwrap();
        outlook(&mut old, 32, 1).unwrap();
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
                    assert_eq!(arms[i].as_object().unwrap().len(), 11);
                    for key in ["prices", "outlook", "no_risk", "adaptive", "pooled", "unit"] {
                        assert_eq!(arms[i][key], controls[i][key], "{key}");
                    }
                }
            }
            assert_eq!(row, reference);
        }
        assert!(actual.next().is_none() && expected.next().is_none());
    }

    #[test]
    fn each_regret_mode_replays_with_only_its_own_budget_and_readings() {
        const SEED: u32 = 103;
        let mut raw = vec![];
        regret(&mut raw, SEED, 1).unwrap();
        let models = Models::load().unwrap();
        let study = Study::load().unwrap();
        let mut wallets = [[600; 5], [1200; 5], [600; 5]];
        let mut paths = [const { Vec::new() }; 5];
        let modes = [
            ("regret", regret::Mode::Full),
            ("uncalibrated", regret::Mode::Uncalibrated),
            ("no_loss", regret::Mode::NoLoss),
            ("no_option", regret::Mode::NoOption),
            ("direct", regret::Mode::Direct),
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
                let prices = serde_json::from_value(run["prices"].clone()).unwrap();
                for (j, ((name, mode), cash)) in modes.into_iter().zip(wallet).enumerate() {
                    let paid = &run[name];
                    assert_eq!(paid["before"], *cash, "{name}");
                    let mut evidence = [None; 3];
                    let (decision, premium) = models.regret.acquire(
                        &context,
                        forecast,
                        prices,
                        179 - tick,
                        cash,
                        (&models.scarcity, &models.outlook, mode),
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
                    let [a, b, c] = forecast.p;
                    let (prediction, confidence) = study
                        .net
                        .diagnosis(&context.features(evidence), &[a, b, c, a * a, b * b, c * c]);
                    assert_eq!(paid["prediction"], prediction, "{name}");
                    assert!((paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
                    paths[j].push(decision.path);
                }
            }
        }
        assert!(paths[0].iter().any(|path| path.len() == 2));
        for (i, group) in paths.iter().enumerate() {
            assert!(!paths[..i].contains(group));
        }
    }
}
