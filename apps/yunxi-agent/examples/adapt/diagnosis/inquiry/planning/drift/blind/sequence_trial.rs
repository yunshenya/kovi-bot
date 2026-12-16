// SPDX-License-Identifier: GPL-3.0-only
//! Compare sequential evidence choices with the same receipts and separate budgets.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Result, Study, horizon, joint_trial::Prediction,
    outlook, realize, realize_trial, regret, scarcity, sequence, speed,
};
use serde::Serialize;

pub(super) struct Models {
    pub(super) sequence: sequence::Model,
    pub(super) prior: realize_trial::Models,
}

#[derive(Serialize)]
pub(super) struct Run<T = Paid> {
    prices: Prices,
    sequence: T,
    no_bonus: T,
    no_preview: T,
    single: T,
    wait_only: T,
    residual: T,
    stacked: T,
    realize: T,
    regret: T,
    outlook: T,
    adaptive: T,
    rare: T,
}

impl Models {
    pub(super) fn load() -> Result<Self> {
        Ok(Self {
            sequence: sequence::Model::load()?,
            prior: realize_trial::Models::load()?,
        })
    }

    fn accounts<'a, T>(
        &'a self,
        prices: Prices,
        mut choose: impl FnMut(usize, Inquiry<'a>) -> T,
    ) -> Run<T> {
        let plan = |mode| Inquiry::Sequence(self, mode);
        let base = &self.prior.prior;
        Run {
            prices,
            sequence: choose(0, plan(sequence::Mode::Full)),
            no_bonus: choose(1, plan(sequence::Mode::NoBonus)),
            no_preview: choose(2, plan(sequence::Mode::NoPreview)),
            single: choose(3, plan(sequence::Mode::Single)),
            wait_only: choose(4, plan(sequence::Mode::WaitOnly)),
            residual: choose(5, plan(sequence::Mode::Residual)),
            stacked: choose(6, plan(sequence::Mode::Stacked)),
            realize: choose(7, Inquiry::Realize(&self.prior, realize::Mode::Full)),
            regret: choose(8, Inquiry::Regret(base, regret::Mode::Full)),
            outlook: choose(
                9,
                Inquiry::Outlook(&base.outlook, &base.scarcity, outlook::Mode::Full),
            ),
            adaptive: choose(
                10,
                Inquiry::Scarcity(&base.scarcity, scarcity::Mode::Adaptive),
            ),
            rare: choose(11, plan(sequence::Mode::Rare)),
        }
    }
}

impl horizon::Frame<'_> {
    pub(super) fn sequence(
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

    // Some modes can coincide after calibration. Check their identities directly.
    #[test]
    fn binds_each_mode_to_a_distinct_wallet() {
        use sequence::Mode::*;
        let models = Models::load().unwrap();
        let binding = models.accounts(PRICES[2], |i, policy| (i, policy));
        assert!(matches!(
            binding,
            Run {
                sequence: (0, Inquiry::Sequence(_, Full)),
                no_bonus: (1, Inquiry::Sequence(_, NoBonus)),
                no_preview: (2, Inquiry::Sequence(_, NoPreview)),
                single: (3, Inquiry::Sequence(_, Single)),
                wait_only: (4, Inquiry::Sequence(_, WaitOnly)),
                residual: (5, Inquiry::Sequence(_, Residual)),
                stacked: (6, Inquiry::Sequence(_, Stacked)),
                realize: (7, Inquiry::Realize(_, realize::Mode::Full)),
                regret: (8, Inquiry::Regret(_, regret::Mode::Full)),
                outlook: (9, Inquiry::Outlook(_, _, outlook::Mode::Full)),
                adaptive: (10, Inquiry::Scarcity(_, scarcity::Mode::Adaptive)),
                rare: (11, Inquiry::Sequence(_, Rare)),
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
    fn preserves_receipts_and_all_four_frozen_trajectories() {
        let controls = ["realize", "regret", "outlook", "adaptive"];
        let mut saw_pair = [false; 4];
        for (mut row, mut old) in events(sequence).into_iter().zip(events(realize)) {
            if old["passed"] == false {
                let trial = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = old.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(trial.as_array().unwrap().len(), 3);
                for i in 0..3 {
                    assert_eq!(trial[i].as_object().unwrap().len(), 13);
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
    fn replays_each_mode_from_public_history_and_its_paid_readings() {
        use sequence::Mode::*;
        let models = Models::load().unwrap();
        let base = &models.prior.prior;
        let study = Study::load().unwrap();
        let modes = [
            ("sequence", Full),
            ("no_bonus", NoBonus),
            ("no_preview", NoPreview),
            ("single", Single),
            ("wait_only", WaitOnly),
            ("residual", Residual),
            ("stacked", Stacked),
            ("rare", Rare),
        ];
        let mut balances = [[600; 8], [1200; 8], [600; 8]];
        let mut purchased = [false; 8];
        for row in events(sequence)
            .into_iter()
            .filter(|r| r["passed"] == false)
        {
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
                    let (decision, premium) = models.sequence.acquire(
                        &context,
                        forecast,
                        prices,
                        179 - tick,
                        cash,
                        (&base.scarcity, &base.outlook, mode),
                        |k| {
                            let reading = context.read(&world, k);
                            assert!(evidence[k].replace(reading).is_none());
                            reads.push(k as u8);
                            reading
                        },
                    );
                    assert_eq!(reads, decision.path);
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
                    purchased[j] |= !reads.is_empty();
                }
            }
        }
        assert!(purchased.into_iter().all(|seen| seen));
    }
}
