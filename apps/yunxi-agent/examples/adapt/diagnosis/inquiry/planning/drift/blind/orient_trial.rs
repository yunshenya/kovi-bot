// SPDX-License-Identifier: GPL-3.0-only
//! Price both experiment orders on the same history with independent wallets.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Result, Study, horizon, joint_trial::Prediction,
    orient, outlook, pathway, pathway_trial, scarcity, sequence, speed,
};
use serde::Serialize;

pub(super) struct Models {
    orient: orient::Model,
    prior: pathway_trial::Models,
}

#[derive(Serialize)]
pub(super) struct Run<T = Paid> {
    prices: Prices,
    orient: T,
    symmetric: T,
    reverse: T,
    no_rare: T,
    blind: T,
    single: T,
    myopic: T,
    eager: T,
    pathway: T,
    focused: T,
    sequence: T,
    rare: T,
    outlook: T,
    adaptive: T,
    selective: T,
    flipped: T,
}

impl Models {
    pub(super) fn load() -> Result<Self> {
        Ok(Self {
            orient: orient::Model::load()?,
            prior: pathway_trial::Models::load()?,
        })
    }

    fn accounts<'a, T>(
        &'a self,
        prices: Prices,
        mut choose: impl FnMut(usize, Inquiry<'a>) -> T,
    ) -> Run<T> {
        let sequence = &self.prior.prior;
        let base = &sequence.prior.prior;
        let plan = |mode| Inquiry::Orient(&self.orient, &base.scarcity, &base.outlook, mode);
        let previous = |mode| Inquiry::Pathway(&self.prior.pathway, &base.scarcity, mode);
        Run {
            prices,
            orient: choose(0, plan(orient::Mode::Full)),
            symmetric: choose(1, plan(orient::Mode::Symmetric)),
            reverse: choose(2, plan(orient::Mode::Reverse)),
            no_rare: choose(3, plan(orient::Mode::NoRare)),
            blind: choose(4, plan(orient::Mode::Blind)),
            single: choose(5, plan(orient::Mode::Single)),
            myopic: choose(6, plan(orient::Mode::Myopic)),
            eager: choose(7, plan(orient::Mode::Eager)),
            pathway: choose(8, previous(pathway::Mode::Full)),
            focused: choose(9, previous(pathway::Mode::Focused)),
            sequence: choose(10, Inquiry::Sequence(sequence, sequence::Mode::Full)),
            rare: choose(11, Inquiry::Sequence(sequence, sequence::Mode::Rare)),
            outlook: choose(
                12,
                Inquiry::Outlook(&base.outlook, &base.scarcity, outlook::Mode::Full),
            ),
            adaptive: choose(
                13,
                Inquiry::Scarcity(&base.scarcity, scarcity::Mode::Adaptive),
            ),
            selective: choose(14, plan(orient::Mode::Selective)),
            flipped: choose(15, plan(orient::Mode::Flipped)),
        }
    }
}

impl horizon::Frame<'_> {
    pub(super) fn orient(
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
        use orient::Mode::*;
        let models = Models::load().unwrap();
        let binding = models.accounts(PRICES[2], |i, policy| (i, policy));
        assert!(matches!(
            binding,
            Run {
                orient: (0, Inquiry::Orient(_, _, _, Full)),
                symmetric: (1, Inquiry::Orient(_, _, _, Symmetric)),
                reverse: (2, Inquiry::Orient(_, _, _, Reverse)),
                no_rare: (3, Inquiry::Orient(_, _, _, NoRare)),
                blind: (4, Inquiry::Orient(_, _, _, Blind)),
                single: (5, Inquiry::Orient(_, _, _, Single)),
                myopic: (6, Inquiry::Orient(_, _, _, Myopic)),
                eager: (7, Inquiry::Orient(_, _, _, Eager)),
                pathway: (8, Inquiry::Pathway(_, _, pathway::Mode::Full)),
                focused: (9, Inquiry::Pathway(_, _, pathway::Mode::Focused)),
                sequence: (10, Inquiry::Sequence(_, sequence::Mode::Full)),
                rare: (11, Inquiry::Sequence(_, sequence::Mode::Rare)),
                outlook: (12, Inquiry::Outlook(_, _, outlook::Mode::Full)),
                adaptive: (13, Inquiry::Scarcity(_, scarcity::Mode::Adaptive)),
                selective: (14, Inquiry::Orient(_, _, _, Selective)),
                flipped: (15, Inquiry::Orient(_, _, _, Flipped)),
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
    fn preserves_receipts_and_six_frozen_trajectories() {
        let controls = [
            "pathway", "focused", "sequence", "rare", "outlook", "adaptive",
        ];
        let mut saw_pair = [false; 6];
        for (mut row, mut old) in events(orient).into_iter().zip(events(pathway)) {
            if old["passed"] == false {
                let trial = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = old.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(trial.as_array().unwrap().len(), 3);
                for i in 0..3 {
                    assert_eq!(trial[i].as_object().unwrap().len(), 17);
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
        use orient::Mode::*;
        let models = Models::load().unwrap();
        let sequence = &models.prior.prior;
        let base = &sequence.prior.prior;
        let study = Study::load().unwrap();
        let modes = [
            ("orient", Full),
            ("symmetric", Symmetric),
            ("reverse", Reverse),
            ("no_rare", NoRare),
            ("blind", Blind),
            ("single", Single),
            ("myopic", Myopic),
            ("eager", Eager),
            ("selective", Selective),
            ("flipped", Flipped),
        ];
        let mut balances = [[600; 10], [1200; 10], [600; 10]];
        let mut purchased = [false; 10];
        for row in events(orient).into_iter().filter(|r| r["passed"] == false) {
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
                    let (decision, premium) = models.orient.acquire(
                        &context,
                        forecast,
                        prices,
                        179 - tick,
                        cash,
                        (&base.scarcity, &base.outlook, mode),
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
