// SPDX-License-Identifier: GPL-3.0-only
//! Compare update speed and opportunity pricing on identical anonymous devices.
use super::{Accounts, Calibration, Failure, Opportunity, Paid, Policy, Prices, Study, speed};
use serde::Serialize;

pub(super) struct Frame<'a> {
    pub(super) calibration: &'a Calibration,
    pub(super) prior: [f64; 3],
    pub(super) opportunity: &'a Opportunity,
    pub(super) forecast: speed::Forecast,
}

#[derive(Serialize)]
pub(super) struct Run {
    prices: Prices,
    tempo: Paid,
    fixed: Paid,
    net_only: Paid,
    track: Paid,
    balanced: Paid,
    greedy: Paid,
}

impl Frame<'_> {
    pub(super) fn run(&self, study: &Study, accounts: &mut Accounts, failure: &Failure<'_>) -> Run {
        let prices = accounts.prices;
        let context = failure.context;
        let mut choose = |i: usize, forecast: speed::Forecast, net_only| {
            let cash = &mut accounts.wallets[i].cash;
            let before = *cash;
            let (mut decision, premium) = self.opportunity.acquire(
                context,
                forecast,
                prices,
                failure.future_devices,
                cash,
                net_only,
                |k| context.read(failure.world, k),
            );
            // Keep the frozen diagnostic and five-action controller common to all arms.
            let [a, b, c] = forecast.p;
            let features = context.features(decision.evidence);
            let (prediction, confidence) = study
                .net
                .diagnosis(&features, &[a, b, c, a * a, b * b, c * c]);
            let threshold = study.net.threshold;
            decision.cause = (threshold < 1. && confidence >= threshold).then_some(prediction);
            Paid {
                before,
                after: *cash,
                premium,
                choice: study.finish(failure, decision, prediction, confidence),
            }
        };
        let fixed = speed::Forecast {
            p: self.forecast.fixed,
            ..self.forecast
        };
        let old = || Policy::Dynamic(self.calibration);
        Run {
            prices,
            tempo: choose(0, self.forecast, false),
            fixed: choose(1, fixed, false),
            net_only: choose(2, self.forecast, true),
            track: study.choose(accounts, failure, 3, self.forecast.p, old()),
            balanced: study.choose(accounts, failure, 4, self.prior, old()),
            greedy: study.choose(
                accounts,
                failure,
                5,
                failure.snapshot.adaptive,
                Policy::Greedy,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FUTURE, Incident, PAST, PRICES, World, balance, generate, tempo};
    use super::*;
    use serde_json::Value;

    fn events(raw: &[u8]) -> impl Iterator<Item = Value> + '_ {
        serde_json::Deserializer::from_slice(raw)
            .into_iter::<Value>()
            .map(Result::unwrap)
    }

    fn expected_echo(world: &World, passed: bool) -> Value {
        if passed {
            return Value::Null;
        }
        let samples = (PAST..=PAST + FUTURE)
            .map(|i| world.observe(i, 0).value)
            .collect::<Vec<_>>();
        Value::from(samples[1..].iter().filter(|v| **v == samples[0]).count())
    }

    #[test]
    fn training_echo_counts_only_ordinary_signals_after_a_failed_initial_command() {
        let mut compact = vec![];
        let mut full = vec![];
        generate(&mut compact, 53, 2, true, true).unwrap();
        generate(&mut full, 53, 2, false, true).unwrap();
        let mut short = events(&compact);
        let mut detailed = events(&full);
        let mut seen = [false; 5];
        for i in 0..360 {
            let row = short.next().unwrap();
            let other = detailed.next().unwrap();
            let (id, _, _, _, world) = World::hidden(53, i / 180, i % 180, false);
            let passed = row["passed"].as_bool().unwrap();
            let want = expected_echo(&world, passed);
            assert_eq!(row["world"], id);
            assert_eq!(row.get("echo"), Some(&want));
            assert_eq!(other.get("echo"), Some(&want));
            assert!(row.get("x").is_none());
            assert_eq!(other.get("x").is_none(), passed);
            if let Some(n) = want.as_u64() {
                seen[n as usize] = true;
            }
        }
        assert!(short.next().is_none() && detailed.next().is_none());
        assert_eq!(seen, [true; 5]);
    }

    #[test]
    fn each_arm_uses_only_its_own_cash_and_the_preceding_completed_receipts() {
        let mut raw = vec![];
        let mut original = vec![];
        tempo(&mut raw, 53, 2).unwrap();
        balance(&mut original, 53, 2).unwrap();
        let mut rows = events(&raw);
        let mut controls = events(&original);
        let study = Study::load().unwrap();
        let sampler = Opportunity::load().unwrap();
        let calibration = Calibration::load().unwrap();
        for stream in 0..2 {
            let mut state = sampler.speed.initial();
            let mut cash = [[600; 3], [1200; 3], [600; 3]];
            let mut track = [
                Accounts::new(PRICES[2], 600),
                Accounts::new(PRICES[2], 1200),
                Accounts::new(PRICES[0], 600),
            ];
            for t in 0..180 {
                let row = rows.next().unwrap();
                let old = controls.next().unwrap();
                let (id, _, _, _, world) = World::hidden(53, stream, t, true);
                let e = Incident::begin(&world, &study.controller);
                let (expected, emitted) = e.receipt();
                let want = expected_echo(&world, e.passed());
                assert_eq!(row["world"], id);
                assert_eq!(row.get("echo"), Some(&want));
                assert!(old.get("echo").is_none());
                let forecast = sampler.speed.predict(&state);
                let mut snapshot = row["snapshot"].clone();
                let value: Value =
                    serde_json::from_slice(&serde_json::to_vec(&forecast).unwrap()).unwrap();
                assert_eq!(
                    snapshot.as_object_mut().unwrap().remove("tempo"),
                    Some(value)
                );
                assert_eq!(snapshot, old["snapshot"]);
                let changed = usize::from(expected != emitted);
                let k = want
                    .as_u64()
                    .map_or(changed, |n| 2 + 5 * changed + n as usize);
                sampler.speed.advance(&mut state, k);
                if e.passed() {
                    assert!(row.get("runs").is_none());
                    continue;
                }
                let c = e.context(world.original());
                for (j, prices) in [PRICES[2], PRICES[2], PRICES[0]].into_iter().enumerate() {
                    let run = &row["runs"][j];
                    assert_eq!(run.as_object().unwrap().len(), 7);
                    for key in ["prices", "balanced", "greedy"] {
                        assert_eq!(run[key], old["runs"][j][key]);
                    }
                    let track_wallet = &mut track[j].wallets[0];
                    let x = c.features([None; 3]);
                    let terms = calibration.terms(
                        forecast.p,
                        prices,
                        179 - t,
                        track_wallet.cash,
                        track_wallet.purchases.recent(t, &x),
                    );
                    let [a, b, d] = forecast.p;
                    let (kept, _, _) = super::super::budget::decide(
                        &study.net,
                        &c,
                        [a, b, d, a * a, b * b, d * d],
                        prices,
                        terms,
                        &mut track_wallet.cash,
                        |channel| c.read(&world, channel),
                    );
                    track_wallet.purchases.record(t, &x, &kept.path);
                    assert_eq!(
                        run["track"]["path"],
                        serde_json::to_value(&kept.path).unwrap()
                    );
                    assert_eq!(run["track"]["after"], track_wallet.cash);
                    for (i, name) in ["tempo", "fixed", "net_only"].into_iter().enumerate() {
                        let paid = &run[name];
                        let mut f = forecast;
                        if i == 1 {
                            f.p = f.fixed;
                        }
                        let [a, b, d] = f.p;
                        let before = cash[j][i];
                        let mut probe_cash = before;
                        let (decision, rate) = sampler.acquire(
                            &c,
                            f,
                            prices,
                            179 - t,
                            &mut probe_cash,
                            i == 2,
                            |channel| c.read(&world, channel),
                        );
                        let mut mask: usize = 0;
                        for channel in &decision.path {
                            mask |= 1 << *channel;
                            cash[j][i] -= prices[*channel as usize];
                        }
                        assert_eq!(paid["before"], before);
                        assert_eq!(paid["premium"], rate);
                        assert_eq!(paid["after"], cash[j][i]);
                        assert_eq!(paid["path"], serde_json::to_value(&decision.path).unwrap());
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
                        assert_eq!(paid["actions"], row["branches"][mask]["actions"]);
                    }
                }
            }
        }
        assert!(rows.next().is_none() && controls.next().is_none());
    }
}
