// SPDX-License-Identifier: GPL-3.0-only
//! Price the next reading from the observed prefix, never from a latent branch.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::speed::{Forecast, Speed};
use super::{Budget, Context, Decision, PRICES, Prices, Result, budget};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    weight: u16,
    scale: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pricing {
    budget: Budget,
    costly: Schedule,
    standard: Schedule,
}

impl Pricing {
    fn valid(&self, net_only: bool) -> bool {
        self.budget.valid()
            && [&self.costly, &self.standard].iter().all(|s| {
                matches!(s.scale, 0 | 25 | 50 | 75 | 100 | 125 | 150 | 200)
                    && if net_only {
                        s.weight == 0
                    } else {
                        matches!(s.weight, 15 | 35 | 65 | 100)
                    }
            })
    }

    fn terms(&self, prices: Prices, left: u32, cash: u16) -> (f64, u16) {
        let schedule = if prices == PRICES[0] {
            &self.standard
        } else {
            &self.costly
        };
        let rate = self.budget.premium(prices, left, cash);
        let premium = (u32::from(rate) * u32::from(schedule.scale) / 100) as u16;
        (f64::from(schedule.weight) / 100., premium)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Opportunity {
    format: String,
    domain: String,
    dataset: String,
    pub(super) speed: Speed,
    heads: Box<[Head<9, 8>; 3]>,
    tempo: Pricing,
    net_only: Pricing,
}

pub(super) fn history(f: Forecast) -> [f64; 8] {
    let [x, y, z] = f.p;
    let [steady, jump, ramp] = f.mode;
    [
        x,
        y,
        z,
        steady,
        jump,
        ramp,
        f.rate,
        1. - (x * x + y * y + z * z),
    ]
}

pub(super) fn values<const H: usize, const N: usize>(
    heads: &[Head<N, H>; 3],
    x: &[f64; 32],
    h: &[f64; H],
) -> [f64; N] {
    let mut mean = [0.; N];
    for head in heads {
        for (sum, value) in mean.iter_mut().zip(head.eval(x, h)) {
            *sum += value;
        }
    }
    mean.map(|v| v / heads.len() as f64)
}

pub(super) fn utility(values: [f64; 9], weight: f64) -> [f64; 3] {
    std::array::from_fn(|i| {
        values[i] + weight * (values[i + 3] + 0.5 * values[i + 6].clamp(0., 1.))
    })
}

impl Opportunity {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/tempo/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/tempo/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid tempo checksum".into());
        }
        let m: Self = serde_json::from_slice(raw)?;
        if m.format != "yunxi-tempo/1"
            || m.domain != "synthetic"
            || m.dataset.len() != 64
            || !m.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !m.speed.valid()
            || !m.heads.iter().all(Head::finite)
            || !m.tempo.valid(false)
            || !m.net_only.valid(true)
        {
            return Err("invalid tempo weights".into());
        }
        Ok(m)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn acquire(
        &self,
        context: &Context,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: &mut u16,
        net_only: bool,
        read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let pricing = if net_only {
            &self.net_only
        } else {
            &self.tempo
        };
        let terms = pricing.terms(prices, left, *cash);
        purchase(&self.heads, context, forecast, prices, cash, terms, read)
    }
}

pub(super) fn purchase(
    heads: &[Head<9, 8>; 3],
    context: &Context,
    forecast: Forecast,
    prices: Prices,
    cash: &mut u16,
    (weight, premium): (f64, u16),
    mut read: impl FnMut(usize) -> u8,
) -> (Decision, u16) {
    let h = history(forecast);
    let mut evidence = [None; 3];
    let mut path = vec![];
    for _ in 0..2 {
        let x = context.features(evidence);
        let bids = utility(values(heads, &x, &h), weight);
        let Some(k) = budget::best(bids, prices, premium, *cash, evidence) else {
            break;
        };
        *cash -= prices[k];
        evidence[k] = Some(read(k));
        path.push(k as u8);
    }
    (
        Decision {
            path,
            evidence,
            cause: None,
        },
        premium,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn weights_require_separate_valid_schedules_and_three_heads() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/tempo/model.json"
        ));
        assert!(Opportunity::decode(raw, "bad").is_err());
        assert!(Opportunity::decode(raw, &checksum(raw)).is_ok());
        for (key, bad) in [
            ("/format", json!("yunxi-tempo/2")),
            ("/domain", json!("real")),
            ("/dataset", json!("g".repeat(64))),
            ("/dataset", json!("aa")),
            ("/speed/floor", json!(0.25)),
            ("/heads", json!([])),
            ("/tempo/budget/events", json!(1)),
            ("/tempo/standard/weight", json!(0)),
            ("/tempo/costly/scale", json!(99)),
            ("/net_only/costly/weight", json!(15)),
        ] {
            let mut v: Value = serde_json::from_slice(raw).unwrap();
            *v.pointer_mut(key).unwrap() = bad;
            let bytes = serde_json::to_vec(&v).unwrap();
            assert!(
                Opportunity::decode(&bytes, &checksum(&bytes)).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn future_value_uses_conditional_gains_and_clips_only_the_probability() {
        let forecast = Forecast {
            p: [0.5, 0.375, 0.125],
            mode: [0.25, 0.625, 0.125],
            fixed: [0., 1., 0.],
            rate: 0.9375,
        };
        assert_eq!(
            history(forecast),
            [0.5, 0.375, 0.125, 0.25, 0.625, 0.125, 0.9375, 0.59375]
        );
        let values = [1., 0., -1., -0.5, 1.5, 2., -0.5, 0.25, 1.5];
        assert_eq!(utility(values, 0.), [1., 0., -1.]);
        assert_eq!(utility(values, 0.5), [0.75, 0.8125, 0.25]);
        let m = Opportunity::load().unwrap();
        assert_eq!(m.tempo.terms(PRICES[2], 179, 600), (1., 150));
        assert_eq!(m.tempo.terms(PRICES[2], 179, 1200), (1., 100));
        assert_eq!(m.tempo.terms(PRICES[2], 0, 20), (1., 0));
        assert_eq!(m.tempo.terms(PRICES[0], 179, 600), (0.65, 600));
        assert_eq!(m.net_only.terms(PRICES[2], 179, 600), (0., 48));
    }
}
