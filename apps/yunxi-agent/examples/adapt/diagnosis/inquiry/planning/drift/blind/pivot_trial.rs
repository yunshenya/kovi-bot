// SPDX-License-Identifier: GPL-3.0-only
//! Cross the selective correction and the new allocation policy on independent wallets.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Study, horizon, pivot, reserve::Pacing, review,
    revise_trial, speed, trust,
};
use serde::Serialize;

#[derive(Clone, Copy)]
pub(super) struct Prediction<'a> {
    pub(super) model: &'a pivot::Model,
    pub(super) corrected: pivot::Forecast,
    pub(super) review: Option<review::Forecast>,
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    pivot: Paid,
    correct: Paid,
    allocate: Paid,
    belief: Paid,
    fast: Paid,
    trust: Paid,
    revise: Paid,
    #[serde(skip_serializing_if = "Option::is_none")]
    flat: Option<Paid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<Paid>,
}

impl horizon::Frame<'_> {
    pub(super) fn pivot(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        previous: revise_trial::Prediction<'_>,
        (trust, baseline): (&trust::Model, trust::Forecast),
        Prediction {
            model,
            corrected,
            review,
        }: Prediction<'_>,
    ) -> Run {
        let prices = accounts.prices;
        let percent = trust.percent(
            prices,
            accounts.limit,
            accounts.wallets[5].cash,
            failure.future_devices,
        );
        let revised = previous.adjusted;
        let old = previous.model.percent(revised, prices);
        let mut choose = |i, p, policy| {
            let forecast = speed::Forecast { p, ..self.forecast };
            study.inquire(accounts, failure, i, forecast, policy)
        };
        let new = |pacing| Inquiry::Pivot(&model.policy, pacing);
        let original = |pacing| Inquiry::Horizon(self.reserve, pacing);
        Run {
            prices,
            pivot: choose(0, corrected.p, new(Pacing::Dynamic)),
            correct: choose(1, corrected.p, original(Pacing::Dynamic)),
            allocate: choose(2, baseline.p, new(Pacing::Dynamic)),
            belief: choose(3, baseline.p, original(Pacing::Dynamic)),
            fast: choose(4, corrected.fast, new(Pacing::Dynamic)),
            trust: choose(5, baseline.p, original(Pacing::Calibrated(percent))),
            revise: choose(6, revised.p, original(Pacing::Calibrated(old))),
            // Reuse only the final wallet. The other seven arms are paired
            // controls whose forecasts and spending must be unchanged.
            flat: review
                .is_none()
                .then(|| choose(7, corrected.p, new(Pacing::Flat))),
            review: review.map(|r| choose(7, r.p, new(Pacing::Dynamic))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, Opportunity, PRICES, Reserve, World, gate, revise};
    use super::*;
    use serde_json::Value;

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    #[test]
    fn pivot_uses_completed_receipts_and_keeps_three_controls_unchanged() {
        verify_prefix(None);
    }

    #[test]
    fn review_uses_the_same_prefix_and_preserves_seven_controls() {
        verify_prefix(Some(review::Model::load().unwrap()));
    }

    fn verify_prefix(reviewer: Option<review::Model>) {
        let mut raw = vec![];
        let mut baseline = vec![];
        if reviewer.is_some() {
            review(&mut raw, 53, 2).unwrap();
            pivot(&mut baseline, 53, 2).unwrap();
        } else {
            pivot(&mut raw, 53, 2).unwrap();
            trust(&mut baseline, 53, 2).unwrap();
        }
        let mut rows = events(&raw);
        let mut controls = events(&baseline);
        let tempo = Opportunity::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let gate = gate::Gate::load().unwrap();
        let revision = revise::Model::load().unwrap();
        let reliability = trust::Model::load(&revision).unwrap();
        let model = pivot::Model::load().unwrap();
        for _ in 0..2 {
            let mut motion = tempo.speed.initial();
            let mut memory = reserve.lead.initial();
            let mut switching = gate.initial();
            let mut errors = revision.initial();
            let mut trust = reliability.initial();
            let mut state = model.initial();
            for _ in 0..180 {
                let mut row = rows.next().unwrap();
                let mut control = controls.next().unwrap();
                let prior = tempo.speed.predict(&motion);
                let lead = reserve.lead.predict(&memory, prior);
                let belief = gate.predict(&switching, prior, lead);
                let revised = revision.predict(&errors, prior, lead, belief);
                let trusted = reliability.predict(&trust, revised, belief, lead);
                let estimate = model.predict(&state, trusted, revised, belief, lead);
                let (key, serialized) = if let Some(r) = &reviewer {
                    let x = state.inputs(trusted, revised, belief, lead);
                    let result = r.predict(&x, trusted.p, estimate.p);
                    ("review", serde_json::to_vec(&result).unwrap())
                } else {
                    ("pivot", serde_json::to_vec(&estimate).unwrap())
                };
                let expected: Value = serde_json::from_slice(&serialized).unwrap();
                assert_eq!(
                    row["snapshot"].as_object_mut().unwrap().remove(key),
                    Some(expected)
                );
                if control["passed"] == false {
                    let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                    let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                    assert_eq!(runs.as_array().unwrap().len(), 3);
                    for j in 0..3 {
                        for key in ["prices", "belief", "trust", "revise"] {
                            assert_eq!(runs[j][key], reference[j][key], "{key}");
                        }
                        if reviewer.is_some() {
                            for key in ["pivot", "correct", "allocate", "fast"] {
                                assert_eq!(runs[j][key], reference[j][key], "{key}");
                            }
                            assert!(
                                runs[j].get("flat").is_none() && runs[j].get("review").is_some()
                            );
                            assert!(
                                reference[j].get("flat").is_some()
                                    && reference[j].get("review").is_none()
                            );
                        }
                    }
                }
                assert_eq!(row, control);
                let changed = usize::from(control["expected"] != control["emitted"]);
                let symbol = control["echo"]
                    .as_u64()
                    .map_or(changed, |n| 2 + 5 * changed + n as usize);
                model.advance(&mut state, &revision, symbol);
                reliability.advance(&mut trust, trusted, symbol);
                revision.advance(&mut errors, revised, symbol);
                gate.advance(&mut switching, belief, symbol);
                reserve.lead.advance(&mut memory, prior, symbol);
                tempo.speed.advance(&mut motion, symbol);
            }
        }
        assert!(rows.next().is_none() && controls.next().is_none());
    }

    #[test]
    fn each_crossed_policy_spends_its_own_budget_using_its_own_forecast() {
        let mut raw = vec![];
        pivot(&mut raw, 53, 1).unwrap();
        verify_wallets(&raw, "flat");
    }

    #[test]
    fn review_spends_its_own_wallet_at_dynamic_prices() {
        let mut raw = vec![];
        review(&mut raw, 53, 1).unwrap();
        verify_wallets(&raw, "review");
    }

    fn verify_wallets(raw: &[u8], final_arm: &str) {
        let mut rows = events(raw);
        let study = Study::load().unwrap();
        let reserve = Reserve::load().unwrap();
        let model = pivot::Model::load().unwrap();
        let conditions = [(PRICES[2], 600), (PRICES[2], 1200), (PRICES[0], 600)];
        let mut cash = conditions.map(|(_, limit)| [limit; 5]);
        for tick in 0..180 {
            let row = rows.next().unwrap();
            if row["passed"] == true {
                continue;
            }
            let (_, _, _, _, world) = World::hidden(53, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            let c = incident.context(world.original());
            let estimate = &row["snapshot"]["pivot"];
            let lead = &row["snapshot"]["horizon"];
            let left = 179 - tick;
            for (j, (prices, _)) in conditions.into_iter().enumerate() {
                let run = &row["runs"][j];
                assert_eq!(run.as_object().unwrap().len(), 9);
                for (i, name) in ["pivot", "correct", "allocate", "fast", final_arm]
                    .into_iter()
                    .enumerate()
                {
                    let p = match name {
                        "allocate" => &row["snapshot"]["trust"]["p"],
                        "fast" => &estimate["fast"],
                        "review" => &row["snapshot"]["review"]["p"],
                        _ => &estimate["p"],
                    };
                    let f = speed::Forecast {
                        p: serde_json::from_value(p.clone()).unwrap(),
                        mode: serde_json::from_value(lead["mode"].clone()).unwrap(),
                        rate: lead["rate"].as_f64().unwrap(),
                        fixed: serde_json::from_value(lead["fixed"].clone()).unwrap(),
                    };
                    let wallet = &mut cash[j][i];
                    let paid = &run[name];
                    assert_eq!(paid["before"], *wallet, "{name}");
                    let read = |k| c.read(&world, k);
                    let (decision, premium) = if name == "correct" {
                        reserve.acquire(&c, f, prices, left, wallet, Pacing::Dynamic, read)
                    } else {
                        let pacing = if name == "flat" {
                            Pacing::Flat
                        } else {
                            Pacing::Dynamic
                        };
                        model
                            .policy
                            .acquire(&c, f, prices, left, wallet, pacing, read)
                    };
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
