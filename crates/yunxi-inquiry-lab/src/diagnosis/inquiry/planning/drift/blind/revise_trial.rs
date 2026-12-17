// SPDX-License-Identifier: GPL-3.0-only
//! Isolate belief correction from the price of another observation.
use super::{
    Accounts, Comparison, Failure, Inquiry, Paid, Prices, Study, gate, horizon, reserve::Pacing,
    revise, speed,
};
use serde::Serialize;

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Main,
    Recheck,
}

#[derive(Clone, Copy)]
pub(super) struct Prediction<'a> {
    pub(super) model: &'a revise::Model,
    pub(super) mode: Mode,
    pub(super) prior: gate::Forecast,
    pub(super) adjusted: revise::Forecast,
}

#[derive(Serialize)]
pub(super) struct Recheck {
    prices: Prices,
    raw: Paid,
    fixed: Paid,
    raw_scaled: Paid,
    revise: Paid,
    switch: Paid,
    horizon: Paid,
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    revise: Paid,
    fixed: Paid,
    blind: Paid,
    hard: Paid,
    switch: Paid,
    instant: Paid,
    horizon: Paid,
    tempo: Paid,
}

impl horizon::Frame<'_> {
    pub(super) fn revise(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        prediction: Prediction<'_>,
    ) -> Comparison {
        let Prediction {
            model,
            mode,
            prior,
            adjusted,
        } = prediction;
        let prices = accounts.prices;
        let percent = model.percent(adjusted, prices);
        let mut choose = |i, p, pacing| {
            let forecast = speed::Forecast { p, ..self.forecast };
            study.inquire(
                accounts,
                failure,
                i,
                forecast,
                Inquiry::Horizon(self.reserve, pacing),
            )
        };
        // Each posterior is paired with both prices. The scaled raw arm
        // must derive its confidence from the uncalibrated probabilities.
        if let Mode::Recheck = mode {
            let raw = model.raw_percent(adjusted, prices);
            return Comparison::Calibration(Recheck {
                prices,
                raw: choose(0, adjusted.raw, Pacing::Dynamic),
                fixed: choose(1, adjusted.p, Pacing::Dynamic),
                raw_scaled: choose(2, adjusted.raw, Pacing::Calibrated(raw)),
                revise: choose(3, adjusted.p, Pacing::Calibrated(percent)),
                switch: choose(4, prior.p, Pacing::Dynamic),
                horizon: choose(5, self.forecast.p, Pacing::Dynamic),
            });
        }
        Comparison::Revise(Run {
            prices,
            revise: choose(0, adjusted.p, Pacing::Calibrated(percent)),
            fixed: choose(1, adjusted.p, Pacing::Dynamic),
            blind: choose(2, adjusted.blind, Pacing::Dynamic),
            hard: choose(3, adjusted.hard, Pacing::Dynamic),
            switch: choose(4, prior.p, Pacing::Dynamic),
            instant: choose(5, prior.instant, Pacing::Dynamic),
            horizon: choose(6, self.forecast.p, Pacing::Dynamic),
            tempo: study.inquire(
                accounts,
                failure,
                7,
                self.prior,
                Inquiry::Tempo(self.opportunity),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, Opportunity, PRICES, Reserve, World, revise_recheck, switch};
    use super::*;
    use serde_json::Value;

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    // Independently walk the forecast chain from the serialized receipt prefix.
    fn replay(
        streams: u32,
        mut check: impl FnMut(Value, &revise::Model, revise::Forecast, speed::Forecast),
    ) {
        let mut raw = vec![];
        revise(&mut raw, 53, streams).unwrap();
        let mut rows = events(&raw);
        let old = Opportunity::load().unwrap();
        let new = Reserve::load().unwrap();
        let gate = gate::Gate::load().unwrap();
        let model = revise::Model::load().unwrap();
        for _ in 0..streams {
            let mut motion = old.speed.initial();
            let mut memory = new.lead.initial();
            let mut switching = gate.initial();
            let mut errors = model.initial();
            for _ in 0..180 {
                let row = rows.next().unwrap();
                let tempo = old.speed.predict(&motion);
                let lead = new.lead.predict(&memory, tempo);
                let prior = gate.predict(&switching, tempo, lead);
                let forecast = model.predict(&errors, tempo, lead, prior);
                let changed = usize::from(row["expected"] != row["emitted"]);
                let symbol = row["echo"]
                    .as_u64()
                    .map_or(changed, |n| 2 + 5 * changed + n as usize);
                check(row, &model, forecast, lead);
                model.advance(&mut errors, forecast, symbol);
                gate.advance(&mut switching, prior, symbol);
                new.lead.advance(&mut memory, tempo, symbol);
                old.speed.advance(&mut motion, symbol);
            }
        }
        assert!(rows.next().is_none());
    }

    #[test]
    fn corrections_follow_receipts_and_preserve_the_four_controls() {
        let mut baseline = vec![];
        switch(&mut baseline, 53, 2).unwrap();
        let mut controls = events(&baseline);
        replay(2, |mut row, _, forecast, _| {
            let mut control = controls.next().unwrap();
            let expected: Value =
                serde_json::from_slice(&serde_json::to_vec(&forecast).unwrap()).unwrap();
            assert_eq!(
                row["snapshot"].as_object_mut().unwrap().remove("revise"),
                Some(expected)
            );
            if control["passed"] == false {
                let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(runs.as_array().unwrap().len(), 3);
                for j in 0..3 {
                    for key in ["prices", "tempo", "horizon", "switch", "instant"] {
                        assert_eq!(runs[j][key], reference[j][key]);
                    }
                }
            }
            assert_eq!(row, control);
        });
        assert!(controls.next().is_none());
    }

    fn verify_wallets<const N: usize>(
        study: &Study,
        new: &Reserve,
        row: &Value,
        lead: speed::Forecast,
        cash: &mut [[u16; N]; 3],
        arms: [(&str, [f64; 3]); N],
        percent: impl Fn(Prices) -> u16,
    ) {
        let tick = row["tick"].as_u64().unwrap() as u32;
        let (_, _, _, _, world) = World::hidden(53, 0, tick, true);
        let incident = Incident::begin(&world, &study.controller);
        let c = incident.context(world.original());
        for (j, prices) in [PRICES[2], PRICES[2], PRICES[0]].into_iter().enumerate() {
            let run = &row["runs"][j];
            assert_eq!(run.as_object().unwrap().len(), N + 5);
            for (i, (name, p)) in arms.into_iter().enumerate() {
                let wallet = &mut cash[j][i];
                let paid = &run[name];
                assert_eq!(paid["before"], *wallet, "{name}");
                let pacing = if matches!(name, "revise" | "raw_scaled") {
                    Pacing::Calibrated(percent(prices))
                } else {
                    Pacing::Dynamic
                };
                let (decision, premium) = new.acquire(
                    &c,
                    speed::Forecast { p, ..lead },
                    prices,
                    179 - tick,
                    wallet,
                    pacing,
                    |k| c.read(&world, k),
                );
                assert_eq!(paid["after"], *wallet, "{name}");
                assert_eq!(paid["premium"], premium, "{name}");
                assert_eq!(
                    paid["path"],
                    serde_json::to_value(&decision.path).unwrap(),
                    "{name}"
                );
                let mask = decision.path.iter().fold(0usize, |m, k| m | (1 << k));
                assert_eq!(paid["actions"], row["branches"][mask]["actions"]);
                let [a, b, d] = p;
                let (prediction, confidence) = study.net.diagnosis(
                    &c.features(decision.evidence),
                    &[a, b, d, a * a, b * b, d * d],
                );
                assert_eq!(paid["prediction"], prediction, "{name}");
                assert!(
                    (paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10,
                    "assertion failed for {name} confidence"
                );
            }
        }
    }

    #[test]
    fn only_the_corrected_arm_prices_uncertainty_on_its_own_balance() {
        let study = Study::load().unwrap();
        let new = Reserve::load().unwrap();
        let mut cash = [[600; 4], [1200; 4], [600; 4]];
        replay(1, |row, model, f, lead| {
            if row["passed"] == false {
                let arms = [
                    ("revise", f.p),
                    ("fixed", f.p),
                    ("blind", f.blind),
                    ("hard", f.hard),
                ];
                verify_wallets(&study, &new, &row, lead, &mut cash, arms, |prices| {
                    model.percent(f, prices)
                });
            }
        });
    }

    #[test]
    fn recheck_prices_raw_confidence_and_preserves_calibrated_controls() {
        let mut raw = vec![];
        revise_recheck(&mut raw, 53, 1).unwrap();
        let mut rows = events(&raw);
        let study = Study::load().unwrap();
        let new = Reserve::load().unwrap();
        let mut cash = [[600; 2], [1200; 2], [600; 2]];
        replay(1, |mut baseline, model, mut f, lead| {
            let mut row = rows.next().unwrap();
            if baseline["passed"] == false {
                f.p = f.raw;
                let arms = [("raw", f.raw), ("raw_scaled", f.raw)];
                verify_wallets(&study, &new, &row, lead, &mut cash, arms, |prices| {
                    model.percent(f, prices)
                });
                let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                let reference = baseline.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(runs.as_array().unwrap().len(), 3);
                for j in 0..3 {
                    for key in ["prices", "revise", "fixed", "switch", "horizon"] {
                        assert_eq!(runs[j][key], reference[j][key]);
                    }
                }
            }
            assert_eq!(row, baseline);
        });
        assert!(rows.next().is_none());
    }
}
