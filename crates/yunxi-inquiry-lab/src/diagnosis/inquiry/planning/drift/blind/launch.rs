// SPDX-License-Identifier: GPL-3.0-only
//! Gate a purchase on its expected realized net value before choosing its order.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::speed::Forecast;
use super::{
    Context, Decision, PRICES, Prices, Result, budget, launch_trial, opportunity, regret, scarcity,
};
use serde::Deserialize;
use std::array::from_fn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Full,
    Optimistic,
    Myopic,
    Single,
    RunnerUp,
    Ungated,
    Blind,
    NoExtra,
    Alert,
    Screened,
    Flipped,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    scale: u16,
    early: u16,
    loss: u16,
    future: u16,
    floor: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    source: String,
    dataset: String,
    heads: Box<[Head<21, 23>; 3]>,
    follow_scale: u16,
    boost: u16,
    costly: Curve,
    standard: Curve,
}

const ORDERS: [(usize, usize); 6] = [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)];

fn downside(v: &[f64]) -> f64 {
    (1. - 1. / (1. + (-v[0]).exp())) * v[2].clamp(0., 7.)
}

impl Curve {
    fn valid(&self) -> bool {
        matches!(self.scale, 65 | 95 | 125)
            && matches!(self.early, 0 | 40)
            && matches!(self.loss, 90 | 100 | 110)
            && matches!(self.future, 0 | 50 | 100)
            && matches!(self.floor, 0 | 10)
    }
    fn score(&self, v: &[f64], available: bool, wait: f64, mode: Mode) -> f64 {
        let fixed = wait + f64::from(self.floor) / 100.;
        if matches!(mode, Mode::Myopic | Mode::Single) {
            return v[3] - fixed;
        }
        let up = v[1].clamp(0., 5.) / (1. + (-v[0]).exp());
        let loss = if mode == Mode::Optimistic {
            0.
        } else {
            downside(v) * f64::from(self.loss) / 100.
        };
        let extra = if available && mode != Mode::NoExtra {
            v[4]
        } else {
            0.
        };
        let reserve = if available { v[6].max(0.) } else { 0. };
        // Both estimates already include both actual debits.
        0.5 * (up - loss + v[3] + extra) + v[5] * f64::from(self.future) / 100. - fixed - reserve
    }
}

fn choose(scores: [f64; 3], mode: Mode) -> Option<usize> {
    let mut best = None;
    let mut next = None;
    for (i, score) in scores.into_iter().enumerate() {
        if !score.is_finite() {
            continue;
        }
        if best.is_none_or(|j: usize| score > scores[j] + 1e-12) {
            next = best;
            best = Some(i);
        } else if next.is_none_or(|j: usize| score > scores[j] + 1e-12) {
            next = Some(i);
        }
    }
    let winner = best?;
    if mode != Mode::Ungated && scores[winner] <= 1e-12 {
        return None;
    }
    if mode == Mode::RunnerUp {
        next.or(best)
    } else {
        best
    }
}

impl Model {
    fn decode(raw: &[u8], hash: &str) -> Result<Self> {
        if checksum(raw) != hash.trim() {
            return Err("invalid launch checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/orient/model.sha256"
        ));
        if model.format != "yunxi-launch/1"
            || model.domain != "synthetic"
            || model.source != source.trim()
            || model.dataset.len() != 64
            || !model.dataset.bytes().all(|v| v.is_ascii_hexdigit())
            || !model.heads.iter().all(Head::finite)
            || !model.costly.valid()
            || !model.standard.valid()
            || model.follow_scale != 50
            || model.boost != 24
        {
            return Err("invalid launch policy".into());
        }
        Ok(model)
    }
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/launch/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/launch/model.sha256"
            )),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn acquire(
        &self,
        context: &Context,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: &mut u16,
        models: &launch_trial::Models,
        mode: Mode,
        mut read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let base = &models.prior.prior.prior;
        let costly = prices != PRICES[0];
        let curve = if costly { &self.costly } else { &self.standard };
        let fee = |balance, scale: u16| {
            let (_, rate) =
                base.scarcity
                    .terms(forecast, prices, left, balance, scarcity::Mode::Adaptive);
            (u32::from(rate) * u32::from(scale) / 100) as u16
        };
        let opening = fee(*cash, curve.scale) + if left >= 90 { curve.early } else { 0 };
        let history = opportunity::history(forecast);
        let mut h = [0.; 17];
        h[..16].copy_from_slice(&regret::inputs(context, history));
        h[16] = f64::from(costly);
        let mut full = [0.; 23];
        full[..17].copy_from_slice(&h);
        let mut possible = [false; 3];
        for (k, (i, j)) in ORDERS.into_iter().enumerate() {
            full[17 + k] = if *cash >= prices[i] + prices[j] {
                possible[i] = true;
                f64::from(prices[j]) / 100.
                    * (1. + f64::from(fee(*cash - prices[i], self.follow_scale)) / 100.)
            } else {
                -1.
            };
        }
        let mut evidence = [None; 3];
        let mut path = vec![];
        let x = context.features(evidence);
        let y = opportunity::values(&self.heads, &x, &full);
        let values = |i: usize| &y[i * 7..i * 7 + 7];
        let scores = from_fn(|i| {
            if *cash >= prices[i] {
                curve.score(
                    values(i),
                    possible[i],
                    f64::from(prices[i]) * f64::from(opening) / 10000.,
                    mode,
                )
            } else {
                f64::NEG_INFINITY
            }
        });
        let alert = if matches!(mode, Mode::Alert | Mode::Screened | Mode::Flipped) {
            models
                .orient
                .alert(&x, &h, prices, *cash, mode == Mode::Flipped)
                .filter(|&i| mode != Mode::Screened || downside(values(i)) <= 0.25)
        } else {
            None
        };
        if let Some(i) = alert.or_else(|| choose(scores, mode)) {
            *cash -= prices[i];
            let rate = fee(*cash, self.follow_scale);
            let after = |value| {
                let mut prefix = [None; 3];
                prefix[i] = Some(value);
                models
                    .orient
                    .follow(&context.features(prefix), &h, f64::from(self.boost))
            };
            let locked = match mode {
                Mode::Single => Some(None),
                Mode::Blind => {
                    let mut mean = [0.; 3];
                    for (value, p) in base.outlook.readings(context, &history)[i] {
                        for (sum, bid) in mean.iter_mut().zip(after(value)) {
                            *sum += p * bid;
                        }
                    }
                    let mut prefix = [None; 3];
                    prefix[i] = Some(0);
                    Some(budget::best(mean, prices, rate, *cash, prefix))
                }
                _ => None,
            };
            let value = read(i);
            evidence[i] = Some(value);
            path.push(i as u8);
            if let Some(j) =
                locked.unwrap_or_else(|| budget::best(after(value), prices, rate, *cash, evidence))
            {
                *cash -= prices[j];
                evidence[j] = Some(read(j));
                path.push(j as u8);
            }
        }
        (
            Decision {
                path,
                evidence,
                cause: None,
            },
            opening,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Mode::*;

    #[test]
    fn refuses_a_different_continuation_or_tariff() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/launch/model.json"
        ));
        assert!(Model::decode(raw, "bad").is_err());
        let mut value: serde_json::Value = serde_json::from_slice(raw).unwrap();
        for (key, bad) in [
            ("source", serde_json::json!("other")),
            ("domain", serde_json::json!("live")),
            ("boost", serde_json::json!(12)),
            ("follow_scale", serde_json::json!(51)),
        ] {
            let old = value[key].take();
            value[key] = bad;
            let bytes = serde_json::to_vec(&value).unwrap();
            assert!(Model::decode(&bytes, &checksum(&bytes)).is_err(), "{key}");
            value[key] = old;
        }
        value["costly"]["loss"] = serde_json::json!(50);
        let bytes = serde_json::to_vec(&value).unwrap();
        assert!(Model::decode(&bytes, &checksum(&bytes)).is_err());
    }

    #[test]
    fn values_loss_and_increment_once() {
        let curve = Curve {
            scale: 65,
            early: 0,
            loss: 110,
            future: 50,
            floor: 10,
        };
        let v = [3f64.ln(), 2., 0.8, 0.4, -0.2, 0.6, 0.05];
        assert!((downside(&v) - 0.2).abs() < 1e-12);
        for (mode, available, want) in [
            (Full, true, 0.69),
            (Full, false, 0.84),
            (NoExtra, true, 0.79),
            (Optimistic, true, 0.8),
            (Myopic, true, 0.1),
            (Single, true, 0.1),
        ] {
            assert!(
                (curve.score(&v, available, 0.2, mode) - want).abs() < 1e-12,
                "{mode:?}"
            );
        }
    }

    #[test]
    fn requires_a_positive_affordable_launch_before_ordering() {
        let none = f64::NEG_INFINITY;
        assert_eq!(choose([none; 3], Ungated), None);
        assert_eq!(choose([0., -0.2, none], Full), None);
        assert_eq!(choose([-0.3, -0.2, none], Ungated), Some(1));
        assert_eq!(choose([none, -0.1, 1e-13], RunnerUp), None);
        assert_eq!(choose([0.4, 0.4 + 1e-13, 0.1], Full), Some(0));
        assert_eq!(choose([0.4, 0.3, 0.7], RunnerUp), Some(0));
        assert_eq!(choose([none, 0.3, none], RunnerUp), Some(1));
    }
}
