// SPDX-License-Identifier: GPL-3.0-only
//! Cross forecasts and spending rules without sharing any of the seven budgets.
use super::{
    Accounts, Failure, Inquiry, Opportunity, Paid, Prices, Reserve, Schedule, Study,
    reserve::Pacing, speed,
};
use serde::Serialize;

pub(super) struct Frame<'a> {
    pub(super) opportunity: &'a Opportunity,
    pub(super) prior: speed::Forecast,
    pub(super) reserve: &'a Reserve,
    pub(super) forecast: speed::Forecast,
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    horizon: Paid,
    fixed: Paid,
    unpaced: Paid,
    track: Paid,
    budget: Paid,
    tempo: Paid,
    flat: Paid,
}

#[derive(Serialize)]
pub(super) struct Recheck {
    prices: Prices,
    even: Paid,
    horizon: Paid,
    tempo: Paid,
}

impl Frame<'_> {
    // Keep this comparison separate so the frozen experiment never loads
    // the new schedule, nor spends any of its wallets on the new policy.
    pub(super) fn recheck(
        &self,
        study: &Study,
        accounts: &mut Accounts,
        failure: &Failure<'_>,
        schedule: &Schedule,
    ) -> Recheck {
        let prices = accounts.prices;
        let mut choose = |i, f, p| study.inquire(accounts, failure, i, f, p);
        let reserve = |p| Inquiry::Horizon(self.reserve, p);
        Recheck {
            prices,
            even: choose(0, self.forecast, reserve(Pacing::Even(schedule))),
            horizon: choose(1, self.forecast, reserve(Pacing::Dynamic)),
            tempo: choose(2, self.prior, Inquiry::Tempo(self.opportunity)),
        }
    }

    pub(super) fn run(&self, study: &Study, accounts: &mut Accounts, failure: &Failure<'_>) -> Run {
        let prices = accounts.prices;
        let mut choose =
            |i, forecast, pricing| study.inquire(accounts, failure, i, forecast, pricing);
        // Isolate the belief update. The spending network still sees the same
        // predicted change probabilities and rate in the fixed-rate control.
        let fixed = speed::Forecast {
            p: self.forecast.fixed,
            ..self.forecast
        };
        let reserve = |pacing| Inquiry::Horizon(self.reserve, pacing);
        let old = || Inquiry::Tempo(self.opportunity);
        Run {
            prices,
            horizon: choose(0, self.forecast, reserve(Pacing::Dynamic)),
            fixed: choose(1, fixed, reserve(Pacing::Dynamic)),
            unpaced: choose(2, self.forecast, reserve(Pacing::Off)),
            track: choose(3, self.forecast, old()),
            budget: choose(4, self.prior, reserve(Pacing::Dynamic)),
            tempo: choose(5, self.prior, old()),
            flat: choose(6, self.forecast, reserve(Pacing::Flat)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, PRICES, World, horizon, recheck, tempo};
    use super::*;
    use serde_json::Value;

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    #[test]
    fn only_completed_receipts_advance_the_new_forecast_and_tempo_is_unchanged() {
        let mut raw = vec![];
        let mut baseline = vec![];
        horizon(&mut raw, 53, 2).unwrap();
        tempo(&mut baseline, 53, 2).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&baseline);
        let old = Opportunity::load().unwrap();
        let new = Reserve::load().unwrap();
        for _ in 0..2 {
            let mut state = old.speed.initial();
            let mut memory = new.lead.initial();
            for _ in 0..180 {
                let mut row = rows.next().unwrap();
                let mut control = controls.next().unwrap();
                let prior = old.speed.predict(&state);
                let forecast = new.lead.predict(&memory, prior);
                let expected: Value =
                    serde_json::from_slice(&serde_json::to_vec(&forecast).unwrap()).unwrap();
                let snapshot = row["snapshot"].as_object_mut().unwrap();
                assert_eq!(snapshot.remove("horizon"), Some(expected));
                if control["passed"] == false {
                    let live = row.as_object_mut().unwrap().remove("runs").unwrap();
                    let reference = control.as_object_mut().unwrap().remove("runs").unwrap();
                    assert_eq!(live.as_array().unwrap().len(), 3);
                    for j in 0..3 {
                        assert_eq!(live[j]["prices"], reference[j]["prices"]);
                        assert_eq!(live[j]["tempo"], reference[j]["tempo"]);
                    }
                }
                assert_eq!(row, control);
                let changed = usize::from(control["expected"] != control["emitted"]);
                let symbol = control["echo"]
                    .as_u64()
                    .map_or(changed, |n| 2 + 5 * changed + n as usize);
                new.lead.advance(&mut memory, prior, symbol);
                old.speed.advance(&mut state, symbol);
            }
        }
        assert!(rows.next().is_none() && controls.next().is_none());
    }

    fn forecast(s: &Value) -> speed::Forecast {
        speed::Forecast {
            p: serde_json::from_value(s["p"].clone()).unwrap(),
            mode: serde_json::from_value(s["mode"].clone()).unwrap(),
            rate: s["rate"].as_f64().unwrap(),
            fixed: serde_json::from_value(s["fixed"].clone()).unwrap(),
        }
    }

    #[test]
    fn seven_arms_cross_forecasts_and_prices_with_separate_wallets() {
        let mut raw = vec![];
        horizon(&mut raw, 53, 2).unwrap();
        let mut rows = events(&raw);
        let study = Study::load().unwrap();
        let old = Opportunity::load().unwrap();
        let new = Reserve::load().unwrap();
        let arms = [
            "horizon", "fixed", "unpaced", "track", "budget", "tempo", "flat",
        ];
        for stream in 0..2 {
            let mut cash = [[600; 7], [1200; 7], [600; 7]];
            for tick in 0..180 {
                let row = rows.next().unwrap();
                if row["passed"] == true {
                    continue;
                }
                let (_, _, _, _, world) = World::hidden(53, stream, tick, true);
                let incident = Incident::begin(&world, &study.controller);
                let c = incident.context(world.original());
                let prior = forecast(&row["snapshot"]["tempo"]);
                let lead = forecast(&row["snapshot"]["horizon"]);
                for (j, prices) in [PRICES[2], PRICES[2], PRICES[0]].into_iter().enumerate() {
                    let run = &row["runs"][j];
                    assert_eq!(run.as_object().unwrap().len(), arms.len() + 1);
                    for (i, name) in arms.into_iter().enumerate() {
                        let mut f = if matches!(name, "budget" | "tempo") {
                            prior
                        } else {
                            lead
                        };
                        if name == "fixed" {
                            f.p = f.fixed;
                        }
                        let read = |k| c.read(&world, k);
                        let before = cash[j][i];
                        let mut wallet = before;
                        let (decision, premium) = if matches!(name, "tempo" | "track") {
                            old.acquire(&c, f, prices, 179 - tick, &mut wallet, false, read)
                        } else {
                            let pacing = match name {
                                "flat" => Pacing::Flat,
                                "unpaced" => Pacing::Off,
                                _ => Pacing::Dynamic,
                            };
                            new.acquire(&c, f, prices, 179 - tick, &mut wallet, pacing, read)
                        };
                        let mut mask: usize = 0;
                        for channel in &decision.path {
                            mask |= 1 << *channel;
                            cash[j][i] -= prices[*channel as usize];
                        }
                        let paid = &run[name];
                        assert_eq!(paid["before"], before, "{name}");
                        assert_eq!(paid["after"], cash[j][i], "{name}");
                        assert_eq!(paid["premium"], premium, "{name}");
                        assert_eq!(paid["path"], serde_json::to_value(&decision.path).unwrap());
                        assert_eq!(
                            paid["evidence"],
                            serde_json::to_value(decision.evidence).unwrap()
                        );
                        assert_eq!(paid["actions"], row["branches"][mask]["actions"]);
                        let [a, b, d] = f.p;
                        let (prediction, confidence) = study.net.diagnosis(
                            &c.features(decision.evidence),
                            &[a, b, d, a * a, b * b, d * d],
                        );
                        assert_eq!(paid["prediction"], prediction);
                        assert!((paid["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
                        assert_eq!(
                            paid["cause"].as_u64(),
                            (study.net.threshold < 1. && confidence >= study.net.threshold)
                                .then_some(prediction.into())
                        );
                    }
                }
            }
        }
        assert!(rows.next().is_none());
    }

    #[test]
    fn recheck_adds_one_schedule_without_changing_the_frozen_high_price_arms() {
        let mut raw = vec![];
        let mut original = vec![];
        recheck(&mut raw, 53, 1).unwrap();
        horizon(&mut original, 53, 1).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&original);
        let study = Study::load().unwrap();
        let schedule = Schedule::load().unwrap();
        let model = Reserve::load().unwrap();
        let mut cash = 600;
        for tick in 0..180 {
            let mut row = rows.next().unwrap();
            let mut control = controls.next().unwrap();
            if control["passed"] == false {
                let runs = row.as_object_mut().unwrap().remove("runs").unwrap();
                let previous = control.as_object_mut().unwrap().remove("runs").unwrap();
                assert_eq!(runs.as_array().unwrap().len(), 1);
                let run = &runs[0];
                assert_eq!(run.as_object().unwrap().len(), 4);
                for key in ["prices", "tempo", "horizon"] {
                    assert_eq!(run[key], previous[0][key]);
                }
                let (_, _, _, _, world) = World::hidden(53, 0, tick, true);
                let incident = Incident::begin(&world, &study.controller);
                let c = incident.context(world.original());
                let f = forecast(&control["snapshot"]["horizon"]);
                let even = &run["even"];
                assert_eq!(even["before"], cash);
                let (decision, rate) = model.acquire(
                    &c,
                    f,
                    PRICES[2],
                    179 - tick,
                    &mut cash,
                    Pacing::Even(&schedule),
                    |k| c.read(&world, k),
                );
                assert_eq!(even["after"], cash);
                assert_eq!(even["premium"], rate);
                assert_eq!(even["path"], serde_json::to_value(&decision.path).unwrap());
                let [a, b, d] = f.p;
                let (_, confidence) = study.net.diagnosis(
                    &c.features(decision.evidence),
                    &[a, b, d, a * a, b * b, d * d],
                );
                assert!((even["confidence"].as_f64().unwrap() - confidence).abs() < 1e-10);
            }
            assert_eq!(row, control);
        }
        assert!(rows.next().is_none() && controls.next().is_none());
    }
}
