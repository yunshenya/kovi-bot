// SPDX-License-Identifier: GPL-3.0-only
//! Compare scarcity prices on identical streams, keeping a wallet per policy.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Study, horizon,
    joint_trial::Prediction,
    reserve::Pacing,
    revert_trial::Quota,
    scarcity::{Mode, Model},
    speed,
};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    adaptive: Paid,
    pooled: Paid,
    flat: Paid,
    greedy: Paid,
    unit: Paid,
    legacy: Paid,
    fixed: Paid,
    fixed_pool: Paid,
    previous: Paid,
    early: Paid,
}

impl horizon::Frame<'_> {
    pub(super) fn scarcity(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        next: Prediction<'_>,
        model: &Model,
        failures: u16,
    ) -> Run {
        let prices = accounts.prices;
        let p = next.forecast.p;
        let old = next.earlier;
        let mut choose = |i, p, pricing| {
            let forecast = speed::Forecast { p, ..self.forecast };
            study.inquire(accounts, failure, i, forecast, pricing)
        };
        let quota = |cutoffs| Inquiry::Quota(old.policy, Quota { failures, cutoffs });
        Run {
            prices,
            adaptive: choose(0, p, Inquiry::Scarcity(model, Mode::Adaptive)),
            pooled: choose(1, p, Inquiry::Scarcity(model, Mode::Pooled)),
            flat: choose(2, p, Inquiry::Scarcity(model, Mode::Flat)),
            greedy: choose(3, p, Inquiry::Scarcity(model, Mode::Greedy)),
            unit: choose(4, p, Inquiry::Unit(old.policy, &next.model.joint)),
            legacy: choose(
                5,
                old.forecast.p,
                Inquiry::Pivot(old.policy, Pacing::Dynamic),
            ),
            fixed: choose(6, p, Inquiry::Fixed(model, failures, false)),
            fixed_pool: choose(7, p, Inquiry::Fixed(model, failures, true)),
            previous: choose(8, old.forecast.p, quota(Some(old.cutoffs))),
            early: choose(9, p, quota(None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Correction, Experiment, Incident, World, correction, joint, revert, review, scarcity,
    };
    use super::*;
    use serde_json::{Value, json};

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    #[test]
    fn reuses_joint_history_and_the_three_frozen_controls() {
        let mut raw = vec![];
        let mut joint_cost = vec![];
        let mut joint_test = vec![];
        scarcity(&mut raw, 53, 1).unwrap();
        joint(&mut joint_cost, 53, 1, true).unwrap();
        joint(&mut joint_test, 53, 1, false).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&joint_cost);
        let mut matched = events(&joint_test);
        for _ in 0..180 {
            let mut row = rows.next().unwrap();
            let mut control = controls.next().unwrap();
            let reference = matched.next().unwrap();
            if control["passed"] == false {
                let arms = row.as_object_mut().unwrap().remove("runs").unwrap();
                let old = control.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(arms.as_array().unwrap().len(), 3);
                for i in 0..3 {
                    assert_eq!(arms[i].as_object().unwrap().len(), 11);
                    for key in ["prices", "unit", "legacy"] {
                        assert_eq!(arms[i][key], old[i][key], "{key}");
                    }
                    assert_eq!(arms[i]["previous"], reference["runs"][i]["previous"]);
                }
            }
            assert_eq!(row, control);
        }
        assert!(rows.next().is_none() && controls.next().is_none() && matched.next().is_none());
    }

    // Separate every tariff and the two stopping times even if fits coincide.
    fn distinct_terms() -> Model {
        let mut data: Value = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/scarcity/model.json"
        )))
        .unwrap();
        // A repeat scores exactly 0.75 at the two intended cutoffs.
        for head in data["heads"].as_array_mut().unwrap() {
            head["output"]["weight"] = json!(vec![[0.; 32]; 9]);
            let mut bias = [0.; 9];
            bias[2] = 0.75;
            head["output"]["bias"] = json!(bias);
        }
        let mut cuts = [[0.75; 6]; 7];
        for row in &mut cuts {
            row[4..].fill(1.);
        }
        cuts[6][2..].fill(1.);
        data["cutoffs"] = json!(cuts);
        for quote in ["standard", "costly"] {
            data[quote]["flat"] = json!(90);
            data[quote]["scale"] = json!(100);
            for (i, table) in data[quote]["tables"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .enumerate()
            {
                for (left, row) in table.as_array_mut().unwrap().iter_mut().enumerate().skip(1) {
                    for (cash, price) in row.as_array_mut().unwrap().iter_mut().enumerate().skip(1)
                    {
                        *price = json!(1 + 10 * i + left % 5 + cash % 3);
                    }
                }
            }
        }
        serde_json::from_value(data).unwrap()
    }

    fn triple(v: &Value) -> [f64; 3] {
        serde_json::from_value(v.clone()).unwrap()
    }

    #[test]
    fn prices_only_purchased_evidence_and_counts_failures_before_this_device() {
        let mut raw = vec![];
        let model = distinct_terms();
        let study = Study::load().unwrap();
        correction(
            &mut raw,
            53,
            1,
            Correction::Joint(
                &review::Model::load().unwrap(),
                &revert::Model::balanced().unwrap(),
                &joint::Model::load().unwrap(),
                Experiment::Scarcity(&model),
            ),
        )
        .unwrap();
        let mut wallets = [[600; 7], [1200; 7], [600; 7]];
        let mut failures = 0;
        for row in events(&raw) {
            if row["passed"] == true {
                continue;
            }
            let tick = row["tick"].as_u64().unwrap() as u32;
            let (_, _, _, _, world) = World::hidden(53, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            let context = incident.context(world.original());
            let f = &row["snapshot"]["horizon"];
            let p = triple(&row["snapshot"]["joint"]["p"]);
            let forecast = speed::Forecast {
                p,
                mode: triple(&f["mode"]),
                rate: f["rate"].as_f64().unwrap(),
                fixed: triple(&f["fixed"]),
            };
            for (j, wallet) in wallets.iter_mut().enumerate() {
                let runs = &row["runs"][j];
                let prices: Prices = serde_json::from_value(runs["prices"].clone()).unwrap();
                for (i, name) in [
                    "adaptive",
                    "pooled",
                    "flat",
                    "greedy",
                    "fixed",
                    "fixed_pool",
                    "early",
                ]
                .into_iter()
                .enumerate()
                {
                    let paid = &runs[name];
                    assert_eq!(paid["before"], wallet[i]);
                    let modes = [Mode::Adaptive, Mode::Pooled, Mode::Flat, Mode::Greedy];
                    let (path, premium) = if let Some(&mode) = modes.get(i) {
                        let (decision, rate) = model.acquire(
                            &context,
                            forecast,
                            prices,
                            179 - tick,
                            &mut wallet[i],
                            mode,
                            |k| context.read(&world, k),
                        );
                        (decision.path, rate)
                    } else if failures < 84 && failures % 7 == [2, 4, 0][i - 4] {
                        wallet[i] -= prices[2];
                        (vec![2], 0)
                    } else {
                        (vec![], 0)
                    };
                    assert_eq!(paid["path"], json!(path), "{name}");
                    assert_eq!(paid["premium"], premium, "{name}");
                    assert_eq!(paid["after"], wallet[i], "{name}");
                    let evidence = std::array::from_fn(|k| {
                        path.contains(&(k as u8)).then(|| context.read(&world, k))
                    });
                    assert_eq!(paid["evidence"], json!(evidence));
                    let [a, b, c] = p;
                    let (prediction, confidence) = study
                        .net
                        .diagnosis(&context.features(evidence), &[a, b, c, a * a, b * b, c * c]);
                    assert_eq!(paid["prediction"], prediction);
                    assert!((paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
                }
            }
            failures += 1;
        }
        assert!(failures > 84);
        assert_eq!(wallets[0][4..], [0; 3]);
        assert_eq!(wallets[1][4..], [600; 3]);
        assert_eq!(wallets[2][4..], [480; 3]);
    }
}
