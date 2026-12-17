// SPDX-License-Identifier: GPL-3.0-only
//! Vary waiting risk and the option to buy a second reading independently.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Study, horizon,
    joint_trial::Prediction,
    outlook::{Mode, Model},
    reserve::Pacing,
    scarcity, speed,
};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    outlook: Paid,
    no_risk: Paid,
    no_option: Paid,
    neither: Paid,
    adaptive: Paid,
    pooled: Paid,
    unit: Paid,
    legacy: Paid,
}

impl horizon::Frame<'_> {
    pub(super) fn outlook(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        next: Prediction<'_>,
        model: &Model,
        base: &scarcity::Model,
    ) -> Run {
        let prices = accounts.prices;
        let p = next.forecast.p;
        let old = next.earlier;
        let mut choose = |i, p, pricing| {
            let forecast = speed::Forecast { p, ..self.forecast };
            study.inquire(accounts, failure, i, forecast, pricing)
        };
        let plan = |mode| Inquiry::Outlook(model, base, mode);
        Run {
            prices,
            outlook: choose(0, p, plan(Mode::Full)),
            no_risk: choose(1, p, plan(Mode::NoRisk)),
            no_option: choose(2, p, plan(Mode::NoOption)),
            neither: choose(3, p, plan(Mode::Neither)),
            adaptive: choose(4, p, Inquiry::Scarcity(base, scarcity::Mode::Adaptive)),
            pooled: choose(5, p, Inquiry::Scarcity(base, scarcity::Mode::Pooled)),
            unit: choose(6, p, Inquiry::Unit(old.policy, &next.model.joint)),
            legacy: choose(
                7,
                old.forecast.p,
                Inquiry::Pivot(old.policy, Pacing::Dynamic),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, World, outlook};
    use super::*;
    use serde_json::{Value, json};

    fn rows(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    #[test]
    fn preserves_scarcity_history_and_four_frozen_accounts() {
        let mut raw = vec![];
        let mut control = vec![];
        outlook(&mut raw, 53, 1).unwrap();
        scarcity(&mut control, 53, 1).unwrap();
        let mut actual = rows(&raw);
        let mut expected = rows(&control);
        for _ in 0..180 {
            let mut row = actual.next().unwrap();
            let mut reference = expected.next().unwrap();
            if reference["passed"] == false {
                let arms = row.as_object_mut().unwrap().remove("runs").unwrap();
                let old = reference.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(arms.as_array().unwrap().len(), 3);
                for i in 0..3 {
                    assert_eq!(arms[i].as_object().unwrap().len(), 9);
                    for name in ["prices", "adaptive", "pooled", "unit", "legacy"] {
                        assert_eq!(arms[i][name], old[i][name], "{name}");
                    }
                }
            }
            assert_eq!(row, reference);
        }
        assert!(actual.next().is_none() && expected.next().is_none());
    }

    #[test]
    fn each_ablation_uses_its_own_cash_and_paid_readings() {
        // This stream distinguishes all four paths even at the tight limit.
        const SEED: u32 = 32;
        let mut raw = vec![];
        outlook(&mut raw, SEED, 1).unwrap();
        let model = Model::load().unwrap();
        let base = scarcity::Model::load().unwrap();
        let study = Study::load().unwrap();
        let mut wallets = [[600; 4], [1200; 4], [600; 4]];
        let mut paths = [const { Vec::new() }; 4];
        let modes = [
            ("outlook", Mode::Full),
            ("no_risk", Mode::NoRisk),
            ("no_option", Mode::NoOption),
            ("neither", Mode::Neither),
        ];
        for row in rows(&raw).filter(|r| r["passed"] == false) {
            let tick = row["tick"].as_u64().unwrap() as u32;
            let (_, _, _, _, world) = World::hidden(SEED, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            let context = incident.context(world.original());
            let f = &row["snapshot"]["horizon"];
            let forecast = speed::Forecast {
                p: serde_json::from_value(row["snapshot"]["joint"]["p"].clone()).unwrap(),
                mode: serde_json::from_value(f["mode"].clone()).unwrap(),
                rate: f["rate"].as_f64().unwrap(),
                fixed: serde_json::from_value(f["fixed"].clone()).unwrap(),
            };
            for (i, wallet) in wallets.iter_mut().enumerate() {
                let run = &row["runs"][i];
                let prices = serde_json::from_value(run["prices"].clone()).unwrap();
                for (j, ((name, mode), cash)) in modes.into_iter().zip(wallet).enumerate() {
                    let paid = &run[name];
                    assert_eq!(paid["before"], *cash, "{name}");
                    let mut evidence = [None; 3];
                    let (decision, rate) = model.acquire(
                        &context,
                        forecast,
                        prices,
                        179 - tick,
                        cash,
                        (&base, mode),
                        |k| {
                            let reading = context.read(&world, k);
                            assert!(evidence[k].replace(reading).is_none());
                            reading
                        },
                    );
                    assert_eq!(paid["path"], json!(decision.path), "{name}");
                    assert_eq!(paid["premium"], rate, "{name}");
                    assert_eq!(paid["evidence"], json!(evidence), "{name}");
                    assert_eq!(paid["after"], *cash, "{name}");
                    let [a, b, c] = forecast.p;
                    let (prediction, confidence) = study
                        .net
                        .diagnosis(&context.features(evidence), &[a, b, c, a * a, b * b, c * c]);
                    assert_eq!(paid["prediction"], prediction, "{name}");
                    assert!((paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
                    if i == 0 {
                        paths[j].push(decision.path);
                    }
                }
            }
        }
        assert!(paths[0].iter().any(|path| path.len() == 2));
        for (i, group) in paths.iter().enumerate() {
            assert!(!paths[..i].contains(group));
        }
    }
}
