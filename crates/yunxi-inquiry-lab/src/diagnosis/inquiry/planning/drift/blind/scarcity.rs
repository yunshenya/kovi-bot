// SPDX-License-Identifier: GPL-3.0-only
//! Estimate the value of retaining cash from the pre-device forecast.
//! All four prices share the same action heads and evidence boundary.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::speed::Forecast;
use super::{Context, Decision, PRICES, Prices, Result, gate, opportunity};
use serde::Deserialize;

const POOLED: usize = 6;

#[derive(Clone, Copy, Debug)]
pub(super) enum Mode {
    Adaptive,
    Pooled,
    Flat,
    Greedy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    weight: u16,
    scale: u16,
    flat: u16,
    tables: [Vec<Vec<u16>>; POOLED + 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    pub(super) heads: Box<[Head<9, 8>; 3]>,
    costly: Curve,
    standard: Curve,
    cutoffs: [[f64; 6]; POOLED + 1],
}

pub(super) fn bucket(f: Forecast) -> usize {
    let top = gate::argmax(f.p);
    let uncertain = f.p[top] < 0.75 || gate::argmax(f.mode) != 0;
    top + 3 * usize::from(uncertain)
}

impl Curve {
    fn valid(&self, width: usize) -> bool {
        matches!(self.weight, 0 | 25 | 50 | 75 | 100)
            && matches!(self.scale, 50 | 65 | 80 | 90 | 100 | 110 | 125 | 150)
            && self.flat <= 4000
            && self.tables.iter().all(|table| {
                table.len() == 180
                    && table.iter().all(|row| {
                        row.len() == width && row[0] == 0 && row.iter().all(|&rate| rate <= 4000)
                    })
                    && table[0].iter().all(|&rate| rate == 0)
            })
    }

    fn terms(&self, mode: Mode, forecast: Forecast, left: u32, balance: usize) -> (f64, u16) {
        let scaled = |index: usize| {
            let rate = self.tables[index][left as usize][balance];
            (u32::from(rate) * u32::from(self.scale) / 100) as u16
        };
        let premium = match mode {
            Mode::Adaptive => scaled(bucket(forecast)),
            Mode::Pooled => scaled(POOLED),
            Mode::Flat => self.flat,
            Mode::Greedy => 0,
        };
        (f64::from(self.weight) / 100., premium)
    }
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/scarcity/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/scarcity/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid scarcity checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if !model.valid() {
            return Err("invalid scarcity model".into());
        }
        Ok(model)
    }

    fn valid(&self) -> bool {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/joint/model.sha256"
        ));
        self.format == "yunxi-scarcity/1"
            && self.domain == "synthetic"
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && self.source == source.trim()
            && self.heads.iter().all(Head::finite)
            && self.costly.valid(241)
            && self.standard.valid(301)
            && self
                .cutoffs
                .iter()
                .all(|row| row.is_sorted() && row.iter().all(|v| v.is_finite()))
    }

    pub(super) fn terms(
        &self,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: u16,
        mode: Mode,
    ) -> (f64, u16) {
        let (curve, unit) = if prices == PRICES[0] {
            (&self.standard, 2)
        } else {
            (&self.costly, 5)
        };
        curve.terms(mode, forecast, left, usize::from(cash / unit))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn acquire(
        &self,
        context: &Context,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: &mut u16,
        mode: Mode,
        read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let terms = self.terms(forecast, prices, left, *cash, mode);
        opportunity::purchase(&self.heads, context, forecast, prices, cash, terms, read)
    }

    // Only the waiting thresholds change in the matched-spend comparison.
    pub(super) fn fixed(
        &self,
        context: &Context,
        forecast: Forecast,
        pooled: bool,
    ) -> (f64, &[f64; 6]) {
        let x = context.features([None; 3]);
        let history = opportunity::history(forecast);
        let values = opportunity::values(&self.heads, &x, &history);
        let bid = values[2] + 0.5 * (values[5] + 0.5 * values[8].clamp(0., 1.));
        let index = if pooled { POOLED } else { bucket(forecast) };
        (bid, &self.cutoffs[index])
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, Study, World};
    use super::*;
    use serde_json::json;

    fn context() -> Context {
        let study = Study::load().unwrap();
        let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
        Incident::begin(&world, &study.controller).context(world.original())
    }

    fn forecast(p: [f64; 3], mode: [f64; 3]) -> Forecast {
        Forecast {
            p,
            mode,
            rate: 0.1,
            fixed: [1., 0., 0.],
        }
    }

    #[test]
    fn rejects_unlinked_fits_or_bad_wait_tables() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/scarcity/model.json"
        ));
        assert!(Model::decode(raw, "bad").is_err());
        let mut m = Model::load().unwrap();
        macro_rules! reject {
            ($field:expr, $bad:expr) => {{
                let original = std::mem::replace(&mut $field, $bad);
                assert!(!m.valid(), stringify!($field));
                $field = original;
            }};
        }
        reject!(m.format, "yunxi-scarcity/2".into());
        reject!(m.domain, "live".into());
        reject!(m.source, "ab".repeat(32));
        reject!(m.dataset, "ab".repeat(31));
        reject!(m.dataset, "g".repeat(64));
        reject!(m.cutoffs[6], [0., 0., 0., 1., 0., 1.]);
        reject!(m.cutoffs[4][5], f64::INFINITY);
        reject!(m.costly.weight, 26);
        reject!(m.standard.scale, 130);
        reject!(m.costly.flat, 4001);
        reject!(m.standard.tables[0][179][300], 4001);
        reject!(m.standard.tables[6][0][300], 1);
        reject!(m.costly.tables[3][179][0], 1);
        reject!(m.standard.tables[4][179], vec![0; 300]);
        reject!(m.costly.tables[1], vec![vec![0; 241]; 179]);
        m.costly.flat = 4000;
        m.standard.tables[0][179][300] = 4000;
        assert!(m.valid());
    }

    #[test]
    fn uncertainty_or_predicted_change_selects_the_other_three_tables() {
        let steady = [0.5, 0.5, 0.];
        for i in 0..3 {
            let mut p = [0.125; 3];
            p[i] = 0.75;
            assert_eq!(bucket(forecast(p, steady)), i);
            assert_eq!(bucket(forecast(p, [0.2, 0.5, 0.3])), i + 3);
            assert_eq!(bucket(forecast(p, [0.2, 0.3, 0.5])), i + 3);
            p[i] -= 0.001;
            p[(i + 1) % 3] += 0.001;
            assert_eq!(bucket(forecast(p, steady)), i + 3);
        }
        assert_eq!(bucket(forecast([0.2, 0.4, 0.4], steady)), 4);
    }

    fn heads(total: f64, future: f64, major: f64) -> Box<[Head<9, 8>; 3]> {
        let mut history = [[0.; 8]; 32];
        history[0][1] = 1.;
        let mut hidden = [[0.; 32]; 32];
        hidden[0][..3].fill(5.);
        let mut output = [[0.; 32]; 9];
        output[2][0] = 1.;
        let head = json!({
            "hidden":{"bias":vec![0.;32], "weight":hidden},
            "history":history,
            "output":{"bias":[0.,0.,total,0.,0.,future,0.,0.,major],"weight":output}
        });
        serde_json::from_value(json!(vec![head; 3])).unwrap()
    }

    #[test]
    fn cash_denomination_horizon_and_reserve_change_the_bid_threshold() {
        let mut m = Model::load().unwrap();
        let f = forecast([0.2, 0., 0.8], [0., 1., 0.]);
        let c = context();
        m.heads = heads(0.4, 0.6, 0.);
        m.costly.weight = 50;
        m.costly.scale = 125;
        m.costly.flat = 40;
        m.costly.tables[5][91][120] = 31;
        m.costly.tables[6][91][120] = 33;
        m.costly.tables[5][179][240] = 4000;
        assert_eq!(m.costly.terms(Mode::Adaptive, f, 91, 120), (0.5, 38));
        m.standard.scale = 150;
        m.standard.tables[5][91][300] = 65;
        for (mode, prices, left, mut cash, rate, buys) in [
            (Mode::Adaptive, PRICES[2], 91, 600, 38, true),
            (Mode::Pooled, PRICES[2], 91, 600, 41, false),
            (Mode::Flat, PRICES[2], 91, 600, 40, false),
            (Mode::Greedy, PRICES[2], 91, 600, 0, true),
            (Mode::Adaptive, PRICES[2], 179, 1200, 5000, false),
            (Mode::Adaptive, PRICES[2], 0, 45, 0, false),
            (Mode::Adaptive, PRICES[0], 91, 600, 97, true),
        ] {
            let before = cash;
            let mut reads = Vec::new();
            let (decision, premium) = m.acquire(&c, f, prices, left, &mut cash, mode, |i| {
                reads.push(i);
                1
            });
            assert_eq!(premium, rate, "{mode:?}");
            assert_eq!(reads, vec![2; usize::from(buys)]);
            assert_eq!(decision.path, vec![2; usize::from(buys)]);
            assert_eq!(before - cash, prices[2] * u16::from(buys));
        }
    }

    #[test]
    fn fixed_spend_compares_the_unpaid_repeat_to_the_selected_wait_value() {
        let mut m = Model::load().unwrap();
        let f = forecast([0.1, 0.8, 0.1], [0.9, 0.1, 0.]);
        let c = context();
        m.cutoffs = std::array::from_fn(|i| [i as f64; 6]);
        for (major, bonus) in [(-0.5, 0.), (0.4, 0.1), (1.5, 0.25)] {
            m.heads = heads(-0.1, 0.6, major);
            let expected = -0.1 + 0.8_f64.tanh() + 0.3 + bonus;
            for (pooled, id) in [(false, 1.), (true, 6.)] {
                let (bid, cuts) = m.fixed(&c, f, pooled);
                assert!((bid - expected).abs() < 1e-12);
                assert_eq!(*cuts, [id; 6]);
            }
        }
    }
}
