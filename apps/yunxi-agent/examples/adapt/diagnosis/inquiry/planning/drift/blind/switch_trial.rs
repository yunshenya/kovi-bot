// SPDX-License-Identifier: GPL-3.0-only
//! Cross a change in belief with two frozen ways of buying evidence.
use super::{
    Accounts, Failure, Inquiry, Paid, Prices, Study, gate, horizon, reserve::Pacing, speed,
};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    switch: Paid,
    instant: Paid,
    confirm: Paid,
    horizon: Paid,
    tempo: Paid,
    transfer: Paid,
}

impl horizon::Frame<'_> {
    pub(super) fn switch(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        belief: gate::Forecast,
    ) -> Run {
        let prices = accounts.prices;
        let mut choose = |i, f, pricing| study.inquire(accounts, failure, i, f, pricing);
        // Only replace p. In particular the price networks keep their own
        // change probabilities and learning rates, including on transfer.
        let lead = |p| speed::Forecast { p, ..self.forecast };
        let dynamic = || Inquiry::Horizon(self.reserve, Pacing::Dynamic);
        let old = || Inquiry::Tempo(self.opportunity);
        let transfer = speed::Forecast {
            p: belief.p,
            ..self.prior
        };
        Run {
            prices,
            switch: choose(0, lead(belief.p), dynamic()),
            instant: choose(1, lead(belief.instant), dynamic()),
            confirm: choose(2, lead(belief.confirm), dynamic()),
            horizon: choose(3, self.forecast, dynamic()),
            tempo: choose(4, self.prior, old()),
            transfer: choose(5, transfer, old()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, Opportunity, PRICES, Reserve, World, switch};
    use super::*;
    use serde_json::Value;

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    #[test]
    fn forecast_uses_only_completed_receipts_and_keeps_both_controls() {
        let mut raw = vec![];
        let mut baseline = vec![];
        switch(&mut raw, 53, 2).unwrap();
        horizon(&mut baseline, 53, 2).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&baseline);
        let old = Opportunity::load().unwrap();
        let new = Reserve::load().unwrap();
        let gate = gate::Gate::load().unwrap();
        for _ in 0..2 {
            let mut motion = old.speed.initial();
            let mut memory = new.lead.initial();
            let mut state = gate.initial();
            for _ in 0..180 {
                let mut row = rows.next().unwrap();
                let mut control = controls.next().unwrap();
                let prior = old.speed.predict(&motion);
                let forecast = gate.predict(&state, prior, new.lead.predict(&memory, prior));
                let expected: Value =
                    serde_json::from_slice(&serde_json::to_vec(&forecast).unwrap()).unwrap();
                assert_eq!(
                    row["snapshot"].as_object_mut().unwrap().remove("switch"),
                    Some(expected)
                );
                if control["passed"] == false {
                    let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                    let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                    assert_eq!(runs.as_array().unwrap().len(), 3);
                    for j in 0..3 {
                        for key in ["prices", "tempo", "horizon"] {
                            assert_eq!(runs[j][key], reference[j][key]);
                        }
                    }
                }
                assert_eq!(row, control);
                let changed = usize::from(control["expected"] != control["emitted"]);
                let symbol = control["echo"]
                    .as_u64()
                    .map_or(changed, |n| 2 + 5 * changed + n as usize);
                gate.advance(&mut state, forecast, symbol);
                new.lead.advance(&mut memory, prior, symbol);
                old.speed.advance(&mut motion, symbol);
            }
        }
        assert!(rows.next().is_none() && controls.next().is_none());
    }

    #[test]
    fn each_new_arm_changes_only_belief_and_spends_its_own_cash() {
        let mut raw = vec![];
        switch(&mut raw, 53, 1).unwrap();
        let study = Study::load().unwrap();
        let old = Opportunity::load().unwrap();
        let new = Reserve::load().unwrap();
        let mut cash = [[600; 4], [1200; 4], [600; 4]];
        let arms = [
            ("switch", "p"),
            ("instant", "instant"),
            ("confirm", "confirm"),
            ("transfer", "p"),
        ];
        let mut rows = events(&raw);
        for tick in 0..180 {
            let row = rows.next().unwrap();
            if row["passed"] == true {
                continue;
            }
            let (_, _, _, _, world) = World::hidden(53, 0, tick, true);
            let incident = Incident::begin(&world, &study.controller);
            let c = incident.context(world.original());
            let snapshot = &row["snapshot"];
            for (j, prices) in [PRICES[2], PRICES[2], PRICES[0]].into_iter().enumerate() {
                let run = &row["runs"][j];
                assert_eq!(run.as_object().unwrap().len(), arms.len() + 3);
                for (i, (name, key)) in arms.into_iter().enumerate() {
                    let transfer = name == "transfer";
                    let source = &snapshot[if transfer { "tempo" } else { "horizon" }];
                    let f = speed::Forecast {
                        p: serde_json::from_value(snapshot["switch"][key].clone()).unwrap(),
                        mode: serde_json::from_value(source["mode"].clone()).unwrap(),
                        rate: source["rate"].as_f64().unwrap(),
                        fixed: serde_json::from_value(source["fixed"].clone()).unwrap(),
                    };
                    let read = |k| c.read(&world, k);
                    let wallet = &mut cash[j][i];
                    let paid = &run[name];
                    assert_eq!(paid["before"], *wallet, "{name}");
                    let (decision, premium) = if transfer {
                        old.acquire(&c, f, prices, 179 - tick, wallet, false, read)
                    } else {
                        new.acquire(&c, f, prices, 179 - tick, wallet, Pacing::Dynamic, read)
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
                        "{name}"
                    );
                }
            }
        }
        assert!(rows.next().is_none());
    }
}
