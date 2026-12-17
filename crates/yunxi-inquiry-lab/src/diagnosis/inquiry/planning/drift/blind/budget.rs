// SPDX-License-Identifier: GPL-3.0-only
//! The opportunity price changes selection but only actual readings debit cash.
use super::{Adaptive, Context, Decision, PRICES, Prices};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Budget {
    events: u32,
    premium: [u16; 24],
    costly: [u32; 24],
    standard: [u32; 24],
}

impl Budget {
    pub(super) fn valid(&self) -> bool {
        self.events == 96 * 180
            && self.premium[0] == 0
            && self.premium.windows(2).all(|w| w[0] < w[1])
            && self.premium[23] <= 4000
            && [&self.costly, &self.standard]
                .iter()
                .all(|demand| demand[0] > 0 && demand.iter().all(|&v| v <= self.events * 115))
    }

    pub(super) fn premium(&self, prices: Prices, left: u32, cash: u16) -> u16 {
        let demand = if prices == PRICES[0] {
            self.standard
        } else {
            self.costly
        };
        // Estimate future demand per device, including successes. The final
        // device has no future opportunity cost. No change times are exposed.
        let i = demand.iter().position(|&cost| {
            u64::from(cost) * u64::from(left) <= u64::from(cash) * u64::from(self.events)
        });
        self.premium[i.unwrap_or(self.premium.len() - 1)]
    }
}

pub(super) fn best(
    values: [f64; 3],
    prices: Prices,
    premium: u16,
    cash: u16,
    evidence: [Option<u8>; 3],
) -> Option<usize> {
    let mut choice = None;
    let mut high = 0.;
    for i in 0..3 {
        let price = f64::from(prices[i]) * (100. + f64::from(premium)) / 10000.;
        let net = values[i] - price;
        if evidence[i].is_none() && prices[i] <= cash && net > high + 1e-12 {
            choice = Some(i);
            high = net;
        }
    }
    choice
}

pub(super) struct Terms {
    pub(super) premium: u16,
    pub(super) surcharge: [u16; 3],
}

pub(super) fn decide<O>(
    net: &Adaptive<O>,
    context: &Context,
    history: [f64; 6],
    prices: Prices,
    terms: Terms,
    cash: &mut u16,
    mut read: impl FnMut(usize) -> u8,
) -> (Decision, u8, f64) {
    let mut evidence = [None; 3];
    let mut path = Vec::new();
    for step in 0..2 {
        let mut gains = net.values(
            &context.features(evidence),
            &history,
            (step == 0).then_some(prices),
        );
        for (v, fee) in gains.iter_mut().zip(terms.surcharge) {
            *v -= f64::from(fee) / 100.;
        }
        let Some(channel) = best(gains, prices, terms.premium, *cash, evidence) else {
            break;
        };
        *cash -= prices[channel];
        evidence[channel] = Some(read(channel));
        path.push(channel as u8);
    }
    let (prediction, confidence) = net.diagnosis(&context.features(evidence), &history);
    let cause = (net.threshold < 1. && confidence >= net.threshold).then_some(prediction);
    (
        Decision {
            path,
            evidence,
            cause,
        },
        prediction,
        confidence,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn curve() -> Budget {
        let events = 96 * 180;
        let mut costly = [events; 24];
        // Non-monotone realized demand is possible if the preferred
        // experiment changes. Each quote needs the first feasible point.
        costly[..4].copy_from_slice(&[events * 100, events * 8, events * 10, events * 6]);
        let mut standard = [events * 2; 24];
        standard[0] = events * 4;
        Budget {
            events,
            premium: std::array::from_fn(|i| i as u16 * 10),
            costly,
            standard,
        }
    }

    #[test]
    fn fitted_prices_and_demand_have_finite_physical_limits() {
        let mut b = curve();
        b.premium[23] = 4000;
        b.costly[8] = b.events * 115;
        assert!(b.valid());
        b.costly[8] += 1;
        assert!(!b.valid());
        for change in [
            |b: &mut Budget| b.events += 1,
            |b: &mut Budget| b.premium[0] = 1,
            |b: &mut Budget| b.premium[7] = b.premium[6],
            |b: &mut Budget| b.premium[23] = 4001,
            |b: &mut Budget| b.costly[0] = 0,
            |b: &mut Budget| b.standard[0] = 0,
            |b: &mut Budget| b.standard[23] = b.events * 115 + 1,
        ] {
            let mut b = curve();
            change(&mut b);
            assert!(!b.valid());
        }
    }

    #[test]
    fn opportunity_cost_uses_remaining_horizon_and_actual_quote() {
        let b = curve();
        assert_eq!(b.premium(PRICES[0], 3, 24), 0);
        assert_eq!(b.premium(PRICES[2], 3, 24), 10);
        assert_eq!(b.premium(PRICES[2], 3, 23), 30);
        assert_eq!(b.premium(PRICES[2], 4, 23), 40);
        assert_eq!(b.premium(PRICES[2], 179, 0), 230);
        assert_eq!(b.premium(PRICES[2], 0, 0), 0);
    }

    #[test]
    fn rank_only_affordable_unread_channels_and_stop_on_ties_with_zero() {
        let choose = |values, fee, cash, evidence| best(values, PRICES[2], fee, cash, evidence);
        let empty = [None; 3];
        let values = [0.4, 0.9, 0.4];
        assert_eq!(choose(values, 0, 65, empty), Some(1));
        assert_eq!(choose(values, 0, 64, empty), Some(0));
        assert_eq!(choose(values, 0, 65, [None, Some(0), None]), Some(0));
        assert_eq!(choose(values, 50, 65, empty), Some(0));
        assert_eq!(choose(values, 50, 20, empty), Some(0));
        assert_eq!(choose(values, 50, 19, empty), None);
        assert_eq!(choose([0.2, 0.65, 0.5], 0, 100, empty), None);
        assert_eq!(choose([0.2 + 5e-13, 0., 0.], 0, 20, empty), None);
        assert_eq!(choose([0.2 + 2e-12, 0., 0.], 0, 20, empty), Some(0));
        assert_eq!(choose([0.3, 0.75, 0.6], 0, 100, empty), Some(0));
    }

    #[test]
    fn paying_face_value_reveals_a_reading_before_the_second_purchase() {
        let layer = |n: usize| json!({"weight": vec![[0.;32];n], "bias": vec![0.;n]});
        let head = |n| json!({"hidden": layer(32), "history": vec![[0.;6];32], "output": layer(n)});
        let mut m = json!({
            "format":"fixture", "domain":"synthetic", "dataset":"ab".repeat(32), "observer":null,
            "gain":head(3), "option":head(3), "cause":head(15),
            "temperature":1., "reserve":0., "threshold":0.6,
        });
        // At a 20% premium, cross beats observe 0.96 to 0.95 with the
        // first-step bonus. Agreement then makes a test worth 1.4*tanh(1).
        m["gain"]["output"]["bias"] = json!([0.7, 1.18, 0.]);
        m["option"]["output"]["bias"] = json!([0.49, 0.56, 0.]);
        m["gain"]["hidden"]["weight"][0][13] = json!(1.);
        m["gain"]["output"]["weight"][2][0] = json!(1.4);
        m["cause"]["hidden"]["weight"][0][2] = json!(1.);
        m["cause"]["output"]["weight"][3][0] = json!(8.);
        let net: Adaptive<()> = serde_json::from_value(m).unwrap();
        let c = Context {
            original: [0, 1, 2, 3],
            test: 2,
            initial: 0,
            emitted: 2,
            raw: 1,
            quality: 0.9,
            confidence: 0.7,
            state: [0.7, 0.1, 0.1, 0.1],
            expired: false,
            last: 0,
            last_raw: 0,
            last_pass: true,
            successes: 4,
        };
        for (initial, fee, cross, expected, left) in [
            (19, 20, 1, vec![], 19),
            (65, 20, 1, vec![1], 0),
            (114, 20, 1, vec![1, 0], 29),
            (115, 20, 1, vec![1, 2], 0),
            (180, 20, 1, vec![1, 2], 65),
            (115, 20, 0, vec![1, 0], 30),
            (115, 50, 1, vec![0, 1], 30),
        ] {
            let mut cash = initial;
            let mut reads = Vec::new();
            let readings = [3, cross, 0];
            let (choice, prediction, confidence) = decide(
                &net,
                &c,
                [0.; 6],
                PRICES[2],
                Terms {
                    premium: fee,
                    surcharge: [0; 3],
                },
                &mut cash,
                |i| {
                    reads.push(i as u8);
                    readings[i]
                },
            );
            assert_eq!(reads, expected);
            assert_eq!(choice.path, expected);
            assert_eq!(cash, left);
            let paid =
                std::array::from_fn(|i| expected.contains(&(i as u8)).then_some(readings[i]));
            assert_eq!(choice.evidence, paid);
            assert_eq!(
                (prediction, confidence),
                net.diagnosis(&c.features(paid), &[0.; 6])
            );
            assert_eq!(choice.cause, expected.contains(&2).then_some(4));
        }
    }
}
