// SPDX-License-Identifier: GPL-3.0-only
//! Price evidence using the cash available before this decision.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Study, horizon, reserve::Pacing,
    revise_trial::Prediction, speed, trust,
};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    trust: Paid,
    belief: Paid,
    eager: Paid,
    cold: Paid,
    raw: Paid,
    revise: Paid,
    fixed: Paid,
    switch: Paid,
}

impl horizon::Frame<'_> {
    pub(super) fn trust(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        previous: Prediction<'_>,
        model: &trust::Model,
        forecast: trust::Forecast,
    ) -> Run {
        let prices = accounts.prices;
        // Equal quotes can have different starting budgets. Keep the original
        // limit separate from cash, which belongs to just this policy.
        let percent = model.percent(
            prices,
            accounts.limit,
            accounts.wallets[0].cash,
            failure.future_devices,
        );
        let eager = previous.model.percent_for(forecast.p, prices);
        let revised = previous.adjusted;
        let old = previous.model.percent(revised, prices);
        let mut choose = |i, p, pacing| {
            let f = speed::Forecast { p, ..self.forecast };
            study.inquire(
                accounts,
                failure,
                i,
                f,
                Inquiry::Horizon(self.reserve, pacing),
            )
        };
        Run {
            prices,
            trust: choose(0, forecast.p, Pacing::Calibrated(percent)),
            belief: choose(1, forecast.p, Pacing::Dynamic),
            eager: choose(2, forecast.p, Pacing::Calibrated(eager)),
            cold: choose(3, forecast.cold, Pacing::Dynamic),
            raw: choose(4, revised.raw, Pacing::Dynamic),
            revise: choose(5, revised.p, Pacing::Calibrated(old)),
            fixed: choose(6, revised.p, Pacing::Dynamic),
            switch: choose(7, previous.prior.p, Pacing::Dynamic),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Incident, Opportunity, PRICES, Reserve, World, gate, revise, revise_recheck,
    };
    use super::*;
    use serde_json::Value;

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    #[test]
    fn trust_uses_the_completed_prefix_and_preserves_four_controls() {
        let mut raw = vec![];
        let mut baseline = vec![];
        trust(&mut raw, 53, 2).unwrap();
        revise_recheck(&mut baseline, 53, 2).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&baseline);
        let tempo = Opportunity::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let gate = gate::Gate::load().unwrap();
        let revision = revise::Model::load().unwrap();
        let model = trust::Model::load(&revision).unwrap();
        for _ in 0..2 {
            let mut motion = tempo.speed.initial();
            let mut memory = reserve.lead.initial();
            let mut switching = gate.initial();
            let mut errors = revision.initial();
            let mut state = model.initial();
            for _ in 0..180 {
                let mut row = rows.next().unwrap();
                let mut control = controls.next().unwrap();
                let prior = tempo.speed.predict(&motion);
                let lead = reserve.lead.predict(&memory, prior);
                let belief = gate.predict(&switching, prior, lead);
                let corrected = revision.predict(&errors, prior, lead, belief);
                let result = model.predict(&state, corrected, belief, lead);
                let expected: Value =
                    serde_json::from_slice(&serde_json::to_vec(&result).unwrap()).unwrap();
                assert_eq!(
                    row["snapshot"].as_object_mut().unwrap().remove("trust"),
                    Some(expected)
                );
                if control["passed"] == false {
                    let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                    let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                    assert_eq!(runs.as_array().unwrap().len(), 3);
                    for j in 0..3 {
                        for key in ["prices", "raw", "revise", "fixed", "switch"] {
                            assert_eq!(runs[j][key], reference[j][key]);
                        }
                    }
                }
                assert_eq!(row, control);
                let changed = usize::from(control["expected"] != control["emitted"]);
                let symbol = control["echo"]
                    .as_u64()
                    .map_or(changed, |n| 2 + 5 * changed + n as usize);
                model.advance(&mut state, result, symbol);
                revision.advance(&mut errors, corrected, symbol);
                gate.advance(&mut switching, belief, symbol);
                reserve.lead.advance(&mut memory, prior, symbol);
                tempo.speed.advance(&mut motion, symbol);
            }
        }
        assert!(rows.next().is_none() && controls.next().is_none());
    }

    #[test]
    fn learned_prices_and_posteriors_match_each_paid_decision() {
        let revision = revise::Model::load().unwrap();
        let model = trust::Model::load(&revision).unwrap();
        let mut raw = vec![];
        trust(&mut raw, 53, 1).unwrap();
        verify_wallets(&raw, &revision, &model);
    }

    #[test]
    fn trust_prices_its_own_cash_against_the_initial_limit() {
        // The fitted plan can be neutral. Keep the learned estimates but
        // exercise a nonconstant schedule so a swapped balance is observable.
        let mut weights: Value = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/trust/model.json"
        )))
        .unwrap();
        weights["costly"] = serde_json::json!([70, 110, 150]);
        weights["standard"] = serde_json::json!([85, 125, 150]);
        let model: trust::Model = serde_json::from_value(weights).unwrap();
        let revision = revise::Model::load().unwrap();
        let mut raw = vec![];
        super::super::trial(
            &mut raw,
            53,
            1,
            super::super::Trial::Trust(&gate::Gate::load().unwrap(), &revision, &model),
        )
        .unwrap();
        verify_wallets(&raw, &revision, &model);
    }

    fn verify_wallets(raw: &[u8], revision: &revise::Model, model: &trust::Model) {
        let mut rows = events(raw);
        let study = Study::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let conditions = [(PRICES[2], 600), (PRICES[2], 1200), (PRICES[0], 600)];
        let mut cash = conditions.map(|(_, limit)| [limit; 4]);
        for tick in 0..180 {
            let row = rows.next().unwrap();
            if row["passed"] == true {
                continue;
            }
            let (_, _, _, _, world) = World::hidden(53, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            let c = incident.context(world.original());
            let estimate = &row["snapshot"]["trust"];
            let lead = &row["snapshot"]["horizon"];
            let left = 179 - tick;
            for (j, (prices, limit)) in conditions.into_iter().enumerate() {
                let run = &row["runs"][j];
                assert_eq!(run.as_object().unwrap().len(), 9);
                for (i, name) in ["trust", "belief", "eager", "cold"].into_iter().enumerate() {
                    let key = if name == "cold" { "cold" } else { "p" };
                    let f = speed::Forecast {
                        p: serde_json::from_value(estimate[key].clone()).unwrap(),
                        mode: serde_json::from_value(lead["mode"].clone()).unwrap(),
                        rate: lead["rate"].as_f64().unwrap(),
                        fixed: serde_json::from_value(lead["fixed"].clone()).unwrap(),
                    };
                    let wallet = &mut cash[j][i];
                    let paid = &run[name];
                    assert_eq!(paid["before"], *wallet, "{name}");
                    let pacing = match name {
                        "trust" => Pacing::Calibrated(model.percent(prices, limit, *wallet, left)),
                        "eager" => Pacing::Calibrated(revision.percent_for(f.p, prices)),
                        _ => Pacing::Dynamic,
                    };
                    let (decision, premium) =
                        reserve.acquire(&c, f, prices, left, wallet, pacing, |k| c.read(&world, k));
                    assert_eq!(paid["after"], *wallet, "{name}");
                    assert_eq!(paid["premium"], premium, "{name}");
                    assert_eq!(
                        paid["path"],
                        serde_json::to_value(&decision.path).unwrap(),
                        "{name}"
                    );
                    let mask = decision.path.iter().fold(0usize, |m, k| m | (1 << k));
                    assert_eq!(paid["actions"], row["branches"][mask]["actions"]);
                    let [a, b, d] = f.p;
                    let (prediction, confidence) = study.net.diagnosis(
                        &c.features(decision.evidence),
                        &[a, b, d, a * a, b * b, d * d],
                    );
                    assert_eq!(paid["prediction"], prediction, "{name}");
                    assert!(
                        (paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10,
                        "confidence assertion failed for {name}"
                    );
                }
            }
        }
        assert!(rows.next().is_none());
    }
}
