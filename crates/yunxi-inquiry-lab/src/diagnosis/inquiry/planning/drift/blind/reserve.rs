// SPDX-License-Identifier: GPL-3.0-only
//! A practice-fitted value of keeping cash for later anonymous devices.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::lead::Lead;
use super::speed::Forecast;
use super::{Context, Decision, PRICES, Prices, Result, opportunity};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Schedule {
    source: String,
    first: u16,
    late: u16,
}

impl Schedule {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/horizon/schedule.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/horizon/schedule.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("wrong schedule checksum".into());
        }
        let plan: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/horizon/model.sha256"
        ));
        if plan.source != source.trim()
            || ![plan.first, plan.late]
                .iter()
                .all(|v| [40, 55, 70, 85, 100, 110, 125, 140, 160].contains(v))
        {
            return Err("invalid reserve schedule".into());
        }
        Ok(plan)
    }
}

pub(super) enum Pacing<'a> {
    Even(&'a Schedule),
    Dynamic,
    Calibrated(u16),
    Off,
    Flat,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    weight: u16,
    scale: u16,
    flat: u16,
    table: Vec<Vec<u16>>,
}

impl Curve {
    fn valid(&self, width: usize) -> bool {
        matches!(self.weight, 0 | 25 | 60 | 100)
            && matches!(
                self.scale,
                25 | 50 | 75 | 90 | 100 | 110 | 125 | 150 | 175 | 200 | 250
            )
            && matches!(
                self.flat,
                0 | 10
                    | 20
                    | 30
                    | 40
                    | 50
                    | 65
                    | 80
                    | 100
                    | 125
                    | 150
                    | 175
                    | 200
                    | 250
                    | 300
                    | 400
                    | 500
                    | 600
                    | 800
            )
            && self.table.len() == 180
            && self
                .table
                .iter()
                .all(|r| r.len() == width && r[0] == 0 && r.iter().all(|&v| v <= 4000))
            && self.table[0].iter().all(|&v| v == 0)
            && self.table[179].iter().any(|&v| v > 0)
    }

    fn terms(&self, pacing: Pacing<'_>, left: u32, index: usize) -> (f64, u16) {
        let dynamic = |scale: u16| {
            let price = u32::from(self.table[left as usize][index]);
            (price * u32::from(scale) / 100) as u16
        };
        let rate = match pacing {
            Pacing::Off => 0,
            Pacing::Flat => self.flat,
            Pacing::Dynamic => dynamic(self.scale),
            // Apply the percentage to the integer premium the control would
            // have paid at this balance, after its original truncation.
            Pacing::Calibrated(percent) => {
                (u32::from(dynamic(self.scale)) * u32::from(percent) / 100) as u16
            }
            Pacing::Even(plan) => dynamic(if left >= 90 { plan.first } else { plan.late }),
        };
        (f64::from(self.weight) / 100., rate)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    lead: Lead,
    heads: Box<[Head<9, 8>; 3]>,
    standard: Curve,
    costly: Curve,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    heads: Box<[Head<9, 8>; 3]>,
    standard: Curve,
    costly: Curve,
}

pub(super) struct Reserve {
    pub(super) lead: Lead,
    policy: Policy,
}

impl Reserve {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/horizon/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/horizon/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid horizon checksum".into());
        }
        // Keep the original flat archive strict while allowing a new policy
        // to price evidence using the very same frozen observer.
        let model: Archive = serde_json::from_slice(raw)?;
        let policy = Policy {
            heads: model.heads,
            standard: model.standard,
            costly: model.costly,
        };
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/tempo/model.sha256"
        ));
        if model.format != "yunxi-horizon/1"
            || model.domain != "synthetic"
            || model.source != source.trim()
            || model.dataset.len() != 64
            || !model.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !model.lead.valid()
            || !policy.valid()
        {
            return Err("invalid horizon model".into());
        }
        Ok(Self {
            lead: model.lead,
            policy,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn acquire(
        &self,
        context: &Context,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: &mut u16,
        pacing: Pacing<'_>,
        read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        self.policy
            .acquire(context, forecast, prices, left, cash, pacing, read)
    }
}

impl Policy {
    // In the matched-spend experiment the only choice is when to buy the
    // first repeat test. Its cost is constant across all eligible positions.
    pub(super) fn test_value(&self, context: &Context, forecast: Forecast) -> f64 {
        let x = context.features([None; 3]);
        let h = opportunity::history(forecast);
        let values = opportunity::values(&self.heads, &x, &h);
        values[2] + 0.5 * values[5]
    }

    pub(super) fn valid(&self) -> bool {
        self.heads.iter().all(Head::finite) && self.standard.valid(301) && self.costly.valid(241)
    }

    pub(super) fn terms(
        &self,
        prices: Prices,
        left: u32,
        cash: u16,
        pacing: Pacing<'_>,
    ) -> (f64, u16) {
        // Each table indexes the exact reachable balances, in units of
        // the greatest common divisor of the three quoted prices.
        let (curve, unit) = if prices == PRICES[0] {
            (&self.standard, 2)
        } else {
            (&self.costly, 5)
        };
        curve.terms(pacing, left, usize::from(cash / unit))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn acquire(
        &self,
        context: &Context,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: &mut u16,
        pacing: Pacing<'_>,
        read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let terms = self.terms(prices, left, *cash, pacing);
        opportunity::purchase(&self.heads, context, forecast, prices, cash, terms, read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn quota_score_prices_a_repeat_from_the_unpaid_prefix() {
        use super::super::{Incident, Study, World, pivot};
        let study = Study::load().unwrap();
        let policy = pivot::Model::load().unwrap().policy;
        let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
        let incident = Incident::begin(&world, &study.controller);
        let context = incident.context(world.original());
        let f = Forecast {
            p: [0.2, 0.3, 0.5],
            mode: [0.1, 0.3, 0.6],
            rate: 0.75,
            fixed: [0.4, 0.2, 0.4],
        };
        let x = context.features([None; 3]);
        let h = [0.2, 0.3, 0.5, 0.1, 0.3, 0.6, 0.75, 0.62];
        let mut value = 0.;
        for head in policy.heads.iter() {
            let estimate = head.eval(&x, &h);
            value += (estimate[2] + estimate[5] / 2.) / 3.;
        }
        assert!((policy.test_value(&context, f) - value).abs() < 1e-12);
    }

    #[test]
    fn recheck_changes_the_price_at_the_halfway_boundary_only() {
        let plan = Schedule::load().unwrap();
        let model = Reserve::load().unwrap();
        let price = |left| {
            model
                .policy
                .terms(PRICES[2], left, 600, Pacing::Even(&plan))
                .1
        };
        assert_eq!(price(90), 70);
        assert_eq!(price(89), 57);
        assert_eq!(price(0), 0);
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/horizon/schedule.json"
        ));
        assert!(Schedule::decode(raw, "bad").is_err());
        for (key, bad) in [
            ("source", json!("wrong")),
            ("late", json!(72)),
            ("first", json!(1000)),
        ] {
            let mut value: Value = serde_json::from_slice(raw).unwrap();
            value[key] = bad;
            let bytes = serde_json::to_vec(&value).unwrap();
            assert!(
                Schedule::decode(&bytes, &checksum(&bytes)).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn horizon_requires_a_linked_observer_and_bounded_tables() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/horizon/model.json"
        ));
        assert!(Reserve::decode(raw, "bad").is_err());
        assert!(Reserve::load().is_ok());
        let original: Value = serde_json::from_slice(raw).unwrap();
        for (field, bad) in [
            ("/format", json!("yunxi-horizon/2")),
            ("/domain", json!("live")),
            ("/source", json!("b".repeat(64))),
            ("/dataset", json!("g".repeat(64))),
            ("/lead/shift", json!(2.5)),
            ("/costly/weight", json!(15)),
            ("/costly/scale", json!(105)),
            ("/standard/flat", json!(101)),
            ("/costly/table/0/1", json!(1)),
            ("/standard/table/5/0", json!(5)),
            ("/standard/table/89/8", json!(4001)),
            ("/costly/table/179", json!(vec![0; 241])),
            ("/costly/table/75", json!(vec![0; 240])),
        ] {
            let mut value = original.clone();
            *value.pointer_mut(field).unwrap() = bad;
            let bytes = serde_json::to_vec(&value).unwrap();
            assert!(
                Reserve::decode(&bytes, &checksum(&bytes)).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn calibration_scales_the_integer_premium_after_rounding() {
        let model = Reserve::load().unwrap();
        let price = |left, cash, pct| {
            model
                .policy
                .terms(PRICES[2], left, cash, Pacing::Calibrated(pct))
        };
        // The control quotes 147. Scaling the unrounded curve would give 103.
        assert_eq!(price(179, 600, 70), (0.25, 102));
        assert_eq!(price(179, 600, 150), (0.25, 220));
        assert_eq!(price(179, 1200, 100), (0.25, 86));
        assert_eq!(price(0, 600, 150), (0.25, 0));
    }

    #[test]
    fn time_and_cash_change_only_the_dynamic_reserve() {
        let model = Reserve::load().unwrap();
        let high = |left, cash, pacing| model.policy.terms(PRICES[2], left, cash, pacing);
        // Independently calculated from the frozen practice demand distribution.
        assert_eq!(high(179, 600, Pacing::Dynamic), (0.25, 147));
        assert_eq!(high(179, 1200, Pacing::Dynamic), (0.25, 86));
        assert_eq!(high(51, 600, Pacing::Dynamic), (0.25, 41));
        assert_eq!(high(0, 600, Pacing::Dynamic), (0.25, 0));
        assert_eq!(high(179, 600, Pacing::Off), (0.25, 0));
        assert_eq!(high(179, 600, Pacing::Flat), (0.25, 65));
        assert_eq!(high(0, 1200, Pacing::Flat), (0.25, 65));
        assert_eq!(
            model.policy.terms(PRICES[0], 179, 600, Pacing::Dynamic),
            (0.25, 531)
        );
        assert_eq!(
            model.policy.terms(PRICES[0], 89, 128, Pacing::Dynamic),
            (0.25, 608)
        );
    }
}
