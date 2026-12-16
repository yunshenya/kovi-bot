// SPDX-License-Identifier: GPL-3.0-only
//! Compare conditional, committed and single experiments on the same public history.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Result, Study, horizon, joint_trial::Prediction,
    outlook, pathway, realize, scarcity, sequence, sequence_trial, speed,
};
use serde::Serialize;

pub(super) struct Models {
    pub(super) pathway: pathway::Model,
    pub(super) prior: sequence_trial::Models,
}

#[derive(Serialize)]
pub(super) struct Run<T = Paid> {
    prices: Prices,
    pathway: T,
    single: T,
    commit: T,
    fixed: T,
    myopic: T,
    no_reserve: T,
    eager: T,
    sequence: T,
    rare: T,
    realize: T,
    outlook: T,
    adaptive: T,
    focused: T,
    locked: T,
}

impl Models {
    pub(super) fn load() -> Result<Self> {
        Ok(Self {
            pathway: pathway::Model::load()?,
            prior: sequence_trial::Models::load()?,
        })
    }

    fn accounts<'a, T>(
        &'a self,
        prices: Prices,
        mut choose: impl FnMut(usize, Inquiry<'a>) -> T,
    ) -> Run<T> {
        let realize = &self.prior.prior;
        let base = &realize.prior;
        let plan = |mode| Inquiry::Pathway(&self.pathway, &base.scarcity, mode);
        Run {
            prices,
            pathway: choose(0, plan(pathway::Mode::Full)),
            single: choose(1, plan(pathway::Mode::Single)),
            commit: choose(2, plan(pathway::Mode::Commit)),
            fixed: choose(3, plan(pathway::Mode::Fixed)),
            myopic: choose(4, plan(pathway::Mode::Myopic)),
            no_reserve: choose(5, plan(pathway::Mode::NoReserve)),
            eager: choose(6, plan(pathway::Mode::Eager)),
            sequence: choose(7, Inquiry::Sequence(&self.prior, sequence::Mode::Full)),
            rare: choose(8, Inquiry::Sequence(&self.prior, sequence::Mode::Rare)),
            realize: choose(9, Inquiry::Realize(realize, realize::Mode::Full)),
            outlook: choose(
                10,
                Inquiry::Outlook(&base.outlook, &base.scarcity, outlook::Mode::Full),
            ),
            adaptive: choose(
                11,
                Inquiry::Scarcity(&base.scarcity, scarcity::Mode::Adaptive),
            ),
            focused: choose(12, plan(pathway::Mode::Focused)),
            locked: choose(13, plan(pathway::Mode::Locked)),
        }
    }
}

impl horizon::Frame<'_> {
    pub(super) fn pathway(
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

    const SEED: u32 = 103;

    // Calibration can make different policies agree on all the sampled actions.
    #[test]
    fn binds_each_policy_to_its_own_wallet() {
        use pathway::Mode::*;
        let models = Models::load().unwrap();
        let binding = models.accounts(PRICES[2], |i, policy| (i, policy));
        assert!(matches!(
            binding,
            Run {
                pathway: (0, Inquiry::Pathway(_, _, Full)),
                single: (1, Inquiry::Pathway(_, _, Single)),
                commit: (2, Inquiry::Pathway(_, _, Commit)),
                fixed: (3, Inquiry::Pathway(_, _, Fixed)),
                myopic: (4, Inquiry::Pathway(_, _, Myopic)),
                no_reserve: (5, Inquiry::Pathway(_, _, NoReserve)),
                eager: (6, Inquiry::Pathway(_, _, Eager)),
                sequence: (7, Inquiry::Sequence(_, sequence::Mode::Full)),
                rare: (8, Inquiry::Sequence(_, sequence::Mode::Rare)),
                realize: (9, Inquiry::Realize(_, realize::Mode::Full)),
                outlook: (10, Inquiry::Outlook(_, _, outlook::Mode::Full)),
                adaptive: (11, Inquiry::Scarcity(_, scarcity::Mode::Adaptive)),
                focused: (12, Inquiry::Pathway(_, _, Focused)),
                locked: (13, Inquiry::Pathway(_, _, Locked)),
                ..
            }
        ));
    }

    fn events(run: fn(&mut Vec<u8>, u32, u32) -> Result<()>) -> Vec<Value> {
        let mut raw = vec![];
        run(&mut raw, SEED, 1).unwrap();
        let rows: Vec<_> = serde_json::Deserializer::from_slice(&raw)
            .into_iter::<Value>()
            .collect::<serde_json::Result<_>>()
            .unwrap();
        assert_eq!(rows.len(), 180);
        rows
    }

    #[test]
    fn preserves_receipts_and_five_frozen_trajectories() {
        let controls = ["sequence", "rare", "realize", "outlook", "adaptive"];
        let mut saw_pair = [false; 5];
        for (mut row, mut old) in events(pathway).into_iter().zip(events(sequence)) {
            if old["passed"] == false {
                let trial = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = old.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(trial.as_array().unwrap().len(), 3);
                for i in 0..3 {
                    assert_eq!(trial[i].as_object().unwrap().len(), 15);
                    assert_eq!(trial[i]["prices"], reference[i]["prices"]);
                    for (j, name) in controls.into_iter().enumerate() {
                        assert_eq!(trial[i][name], reference[i][name], "{name}");
                        saw_pair[j] |= trial[i][name]["path"].as_array().unwrap().len() == 2;
                    }
                }
            }
            assert_eq!(row, old);
        }
        assert!(saw_pair.into_iter().all(|seen| seen));
    }

    #[test]
    fn replays_purchases_from_public_forecast_and_paid_readings() {
        use pathway::Mode::*;
        let models = Models::load().unwrap();
        let base = &models.prior.prior.prior.scarcity;
        let study = Study::load().unwrap();
        let modes = [
            ("pathway", Full),
            ("single", Single),
            ("commit", Commit),
            ("fixed", Fixed),
            ("myopic", Myopic),
            ("no_reserve", NoReserve),
            ("eager", Eager),
            ("focused", Focused),
            ("locked", Locked),
        ];
        let mut balances = [[600; 9], [1200; 9], [600; 9]];
        let mut purchased = [false; 9];
        for row in events(pathway).into_iter().filter(|r| r["passed"] == false) {
            let tick = row["tick"].as_u64().unwrap() as u32;
            let (_, _, _, _, world) = World::hidden(SEED, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            let context = incident.context(world.original());
            let snapshot = &row["snapshot"];
            let horizon = &snapshot["horizon"];
            let forecast = speed::Forecast {
                p: serde_json::from_value(snapshot["joint"]["p"].clone()).unwrap(),
                mode: serde_json::from_value(horizon["mode"].clone()).unwrap(),
                rate: horizon["rate"].as_f64().unwrap(),
                fixed: serde_json::from_value(horizon["fixed"].clone()).unwrap(),
            };
            for (i, accounts) in balances.iter_mut().enumerate() {
                let run = &row["runs"][i];
                let prices = if i == 2 { PRICES[0] } else { PRICES[2] };
                assert_eq!(run["prices"], json!(prices));
                for (j, ((name, mode), cash)) in modes.into_iter().zip(accounts).enumerate() {
                    let paid = &run[name];
                    assert_eq!(paid["before"], *cash, "{name}");
                    let mut reads = vec![];
                    let mut evidence = [None; 3];
                    let (decision, premium) = models.pathway.acquire(
                        &context,
                        forecast,
                        prices,
                        179 - tick,
                        cash,
                        (base, mode),
                        |k| {
                            assert_eq!(paid["path"][reads.len()], k, "{name}");
                            let reading = context.read(&world, k);
                            assert_eq!(paid["evidence"][k], reading, "{name}");
                            assert!(evidence[k].replace(reading).is_none());
                            reads.push(k as u8);
                            reading
                        },
                    );
                    assert_eq!(reads, decision.path);
                    assert_eq!(evidence, decision.evidence);
                    assert!(reads.len() <= if name == "single" { 1 } else { 2 });
                    assert_eq!(paid["path"], json!(reads), "{name}");
                    assert_eq!(paid["premium"], premium, "{name}");
                    assert_eq!(paid["evidence"], json!(evidence), "{name}");
                    assert_eq!(paid["after"], *cash, "{name}");
                    let mask = reads.iter().fold(0usize, |m, k| m | (1 << k));
                    assert_eq!(paid["actions"], row["branches"][mask]["actions"], "{name}");
                    let spent: u16 = reads.iter().map(|&k| prices[k as usize]).sum();
                    assert_eq!(paid["before"], *cash + spent, "{name}");
                    let [a, b, c] = forecast.p;
                    let (prediction, confidence) = study
                        .net
                        .diagnosis(&context.features(evidence), &[a, b, c, a * a, b * b, c * c]);
                    assert_eq!(paid["prediction"], prediction, "{name}");
                    assert!((paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
                    let threshold = study.net.threshold;
                    let cause = (threshold < 1. && confidence >= threshold).then_some(prediction);
                    assert_eq!(paid["cause"], json!(cause), "{name}");
                    purchased[j] |= !reads.is_empty();
                }
            }
        }
        assert!(purchased.into_iter().all(|seen| seen));
    }
}
