// SPDX-License-Identifier: GPL-3.0-only
//! Price both experiment orders on the same history with independent wallets.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Result, Study, horizon, joint_trial::Prediction,
    launch, orient, outlook, scarcity, sequence, sequence_trial, speed,
};
use serde::Serialize;

pub(super) struct Models {
    pub(super) policy: launch::Model,
    pub(super) orient: orient::Model,
    pub(super) prior: sequence_trial::Models,
}

#[derive(Serialize)]
pub(super) struct Run<T = Paid> {
    prices: Prices,
    launch: T,
    optimistic: T,
    myopic: T,
    single: T,
    runner_up: T,
    ungated: T,
    blind: T,
    no_extra: T,
    alert: T,
    screened: T,
    flipped: T,
    orient: T,
    selective: T,
    sequence: T,
    adaptive: T,
    outlook: T,
}

impl Models {
    pub(super) fn load() -> Result<Self> {
        Ok(Self {
            orient: orient::Model::load()?,
            prior: sequence_trial::Models::load()?,
            policy: launch::Model::load()?,
        })
    }

    fn accounts<'a, T>(
        &'a self,
        prices: Prices,
        mut choose: impl FnMut(usize, Inquiry<'a>) -> T,
    ) -> Run<T> {
        let sequence = &self.prior;
        let base = &sequence.prior.prior;
        let plan = |mode| Inquiry::Launch(self, mode);
        let old = |mode| Inquiry::Orient(&self.orient, &base.scarcity, &base.outlook, mode);
        Run {
            prices,
            launch: choose(0, plan(launch::Mode::Full)),
            optimistic: choose(1, plan(launch::Mode::Optimistic)),
            myopic: choose(2, plan(launch::Mode::Myopic)),
            single: choose(3, plan(launch::Mode::Single)),
            runner_up: choose(4, plan(launch::Mode::RunnerUp)),
            ungated: choose(5, plan(launch::Mode::Ungated)),
            blind: choose(6, plan(launch::Mode::Blind)),
            no_extra: choose(7, plan(launch::Mode::NoExtra)),
            alert: choose(8, plan(launch::Mode::Alert)),
            screened: choose(9, plan(launch::Mode::Screened)),
            flipped: choose(10, plan(launch::Mode::Flipped)),
            orient: choose(11, old(orient::Mode::Full)),
            selective: choose(12, old(orient::Mode::Selective)),
            sequence: choose(13, Inquiry::Sequence(sequence, sequence::Mode::Full)),
            adaptive: choose(
                14,
                Inquiry::Scarcity(&base.scarcity, scarcity::Mode::Adaptive),
            ),
            outlook: choose(
                15,
                Inquiry::Outlook(&base.outlook, &base.scarcity, outlook::Mode::Full),
            ),
        }
    }
}

impl horizon::Frame<'_> {
    pub(super) fn launch(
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

    const SEED: u32 = 377;

    // Calibration can make different policies agree on all the sampled actions.
    #[test]
    fn binds_each_policy_to_its_own_wallet() {
        use launch::Mode::*;
        let models = Models::load().unwrap();
        let binding = models.accounts(PRICES[2], |i, policy| (i, policy));
        assert!(matches!(
            binding,
            Run {
                launch: (0, Inquiry::Launch(_, Full)),
                optimistic: (1, Inquiry::Launch(_, Optimistic)),
                myopic: (2, Inquiry::Launch(_, Myopic)),
                single: (3, Inquiry::Launch(_, Single)),
                runner_up: (4, Inquiry::Launch(_, RunnerUp)),
                ungated: (5, Inquiry::Launch(_, Ungated)),
                blind: (6, Inquiry::Launch(_, Blind)),
                no_extra: (7, Inquiry::Launch(_, NoExtra)),
                alert: (8, Inquiry::Launch(_, Alert)),
                screened: (9, Inquiry::Launch(_, Screened)),
                flipped: (10, Inquiry::Launch(_, Flipped)),
                orient: (11, Inquiry::Orient(_, _, _, orient::Mode::Full)),
                selective: (12, Inquiry::Orient(_, _, _, orient::Mode::Selective)),
                sequence: (13, Inquiry::Sequence(_, sequence::Mode::Full)),
                adaptive: (14, Inquiry::Scarcity(_, scarcity::Mode::Adaptive)),
                outlook: (15, Inquiry::Outlook(_, _, outlook::Mode::Full)),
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
        let controls = ["orient", "selective", "sequence", "outlook", "adaptive"];
        let mut saw_pair = [false; 5];
        let mut distinct = false;
        for (mut row, mut old) in events(launch).into_iter().zip(events(orient)) {
            if old["passed"] == false {
                let trial = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = old.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(trial.as_array().unwrap().len(), 3);
                for i in 0..3 {
                    assert_eq!(trial[i].as_object().unwrap().len(), 17);
                    assert_eq!(trial[i]["prices"], reference[i]["prices"]);
                    distinct |= trial[i]["orient"]["path"] != trial[i]["selective"]["path"];
                    for (j, name) in controls.into_iter().enumerate() {
                        assert_eq!(trial[i][name], reference[i][name], "{name}");
                        saw_pair[j] |= trial[i][name]["path"].as_array().unwrap().len() == 2;
                    }
                }
            }
            assert_eq!(row, old);
        }
        assert!(distinct && saw_pair.into_iter().all(|seen| seen));
    }

    #[test]
    fn replays_purchases_from_public_forecast_and_paid_readings() {
        use launch::Mode::*;
        let models = Models::load().unwrap();
        let study = Study::load().unwrap();
        let modes = [
            ("launch", Full),
            ("optimistic", Optimistic),
            ("myopic", Myopic),
            ("single", Single),
            ("runner_up", RunnerUp),
            ("ungated", Ungated),
            ("blind", Blind),
            ("no_extra", NoExtra),
            ("alert", Alert),
            ("screened", Screened),
            ("flipped", Flipped),
        ];
        let mut balances = [[600; 11], [1200; 11], [600; 11]];
        let mut purchased = [false; 11];
        for row in events(launch).into_iter().filter(|r| r["passed"] == false) {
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
                    let (decision, premium) = models.policy.acquire(
                        &context,
                        forecast,
                        prices,
                        179 - tick,
                        cash,
                        &models,
                        mode,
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
