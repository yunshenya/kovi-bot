// SPDX-License-Identifier: GPL-3.0-only
//! Predict a first reading to price the option of a second one. Only a
//! purchase can reveal a reading or change the evidence for the next choice.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::speed::Forecast;
use super::{Context, Decision, PRICES, Prices, Result, budget, opportunity, scarcity};
use serde::Deserialize;
use std::array::from_fn;

#[derive(Clone, Copy, Debug)]
pub(super) enum Mode {
    Full,
    NoRisk,
    NoOption,
    Neither,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    weight: u16,
    scale: u16,
    risk: u16,
    option: u16,
    tables: RiskTables,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    heads: Box<[Head<12, 8>; 3]>,
    standard: Curve,
    costly: Curve,
}

impl Curve {
    fn valid(&self, width: usize) -> bool {
        matches!(self.weight, 0 | 25 | 50)
            && matches!(self.scale, 80 | 100 | 120)
            && matches!(self.risk, 50 | 100 | 200 | 400)
            && matches!(self.option, 50 | 100)
            && valid_risks(&self.tables, width)
    }

    fn premium(&self, base: u16, probability: u16, mode: Mode) -> u16 {
        let reserve = u32::from(base) * u32::from(self.scale) / 100;
        let extra = match mode {
            Mode::Full | Mode::NoOption => u32::from(probability) * u32::from(self.risk) / 10000,
            Mode::NoRisk | Mode::Neither => 0,
        };
        (reserve + extra) as u16
    }
}

pub(super) type RiskTables = [Vec<Vec<u16>>; 6];

pub(super) fn valid_risks(tables: &RiskTables, width: usize) -> bool {
    tables.iter().all(|table| {
        table.len() == 180
            && table
                .iter()
                .all(|row| row.len() == width && row[0] <= 10000 && row.is_sorted_by(|a, b| a >= b))
            && table[0][0] == 0
    })
}

pub(super) enum FollowUp {
    Single,
    Sequential,
    Lookahead(f64),
}

// The classifier predicts symbols relative to the context. Its class order
// must be a permutation even when several reference signals coincide.
fn symbols(priority: [u8; 5]) -> [u8; 4] {
    let mut result = [0; 4];
    let mut count = 0;
    for v in priority.into_iter().chain(0..4) {
        if !result[..count].contains(&v) {
            result[count] = v;
            count += 1;
        }
    }
    result
}

pub(super) type Distribution = [(u8, f64); 4];

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/outlook/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/outlook/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid outlook checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if !model.valid() {
            return Err("invalid outlook model".into());
        }
        Ok(model)
    }

    fn valid(&self) -> bool {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/scarcity/model.sha256"
        ));
        self.format == "yunxi-outlook/1"
            && self.domain == "synthetic"
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && self.source == source.trim()
            && self.heads.iter().all(Head::finite)
            && self.standard.valid(301)
            && self.costly.valid(241)
    }

    pub(super) fn readings(&self, c: &Context, history: &[f64; 8]) -> [Distribution; 3] {
        let test = c.original[c.test as usize];
        let top = crate::policy::best(&c.state) as u8;
        let mut x = c.features([None; 3]);
        x[..3].copy_from_slice(&[c.raw, c.emitted, top].map(|v| f64::from(test == v)));
        let mut logits = [0.; 12];
        for head in self.heads.iter() {
            for (sum, v) in logits.iter_mut().zip(head.eval(&x, history)) {
                *sum += v;
            }
        }
        let obs = symbols([c.raw, c.emitted, top, c.last, test]);
        let repeat = symbols([test, c.raw, c.emitted, top, c.last]);
        from_fn(|i| {
            let order = if i == 2 { repeat } else { obs };
            let row: [f64; 4] = from_fn(|j| logits[4 * i + j] / self.heads.len() as f64);
            let peak = row.into_iter().fold(f64::NEG_INFINITY, f64::max);
            let unscaled = row.map(|v| (v - peak).exp());
            let sum = unscaled.iter().sum::<f64>();
            from_fn(|j| (order[j], unscaled[j] / sum))
        })
    }

    fn curve(&self, prices: Prices) -> (&Curve, u16) {
        if prices == PRICES[0] {
            (&self.standard, 2)
        } else {
            (&self.costly, 5)
        }
    }

    pub(super) fn risks(&self, prices: Prices, state: usize, left: usize) -> &[u16] {
        &self.curve(prices).0.tables[state][left]
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn acquire(
        &self,
        context: &Context,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: &mut u16,
        (base, mode): (&scarcity::Model, Mode),
        read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let (curve, unit) = self.curve(prices);
        let risks = self.risks(prices, scarcity::bucket(forecast), left as usize);
        let premium = |balance| {
            let (_, prior) = base.terms(forecast, prices, left, balance, scarcity::Mode::Adaptive);
            curve.premium(prior, risks[usize::from(balance / unit)], mode)
        };
        let history = opportunity::history(forecast);
        let bids = |_, evidence| {
            let x = context.features(evidence);
            let values = opportunity::values(&base.heads, &x, &history);
            opportunity::utility(values, f64::from(curve.weight) / 100.)
        };

        let follow_up = match mode {
            Mode::Full | Mode::NoRisk => FollowUp::Lookahead(f64::from(curve.option) / 100.),
            Mode::NoOption | Mode::Neither => FollowUp::Sequential,
        };
        self.purchase(
            context, history, prices, cash, follow_up, premium, bids, read,
        )
    }

    // Both controllers price hypothetical and realized second purchases
    // against the balance *after* the first payment. Only the real path reads.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn purchase(
        &self,
        context: &Context,
        history: [f64; 8],
        prices: Prices,
        cash: &mut u16,
        follow_up: FollowUp,
        premium: impl Fn(u16) -> u16,
        bids: impl Fn(u16, [Option<u8>; 3]) -> [f64; 3],
        mut read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let opening = premium(*cash);
        let mut evidence = [None; 3];
        let mut first = bids(*cash, evidence);
        if let FollowUp::Lookahead(weight) = follow_up {
            let readings = self.readings(context, &history);
            for (i, bid) in first.iter_mut().enumerate() {
                if let Some(after) = cash.checked_sub(prices[i]) {
                    let gain = continuation(i, readings[i], prices, after, premium(after), |e| {
                        bids(after, e)
                    });
                    *bid += gain * weight;
                }
            }
        }

        let mut path = vec![];
        let limit = if matches!(follow_up, FollowUp::Single) {
            1
        } else {
            2
        };
        for step in 0..limit {
            let (values, rate) = if step == 0 {
                (first, opening)
            } else {
                (bids(*cash, evidence), premium(*cash))
            };
            let Some(k) = budget::best(values, prices, rate, *cash, evidence) else {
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
            opening,
        )
    }
}

// Average the best affordable *net* return for each hypothetical reading.
// Keeping the remaining cash is always available, at zero incremental value.
fn continuation(
    first: usize,
    readings: Distribution,
    prices: Prices,
    cash: u16,
    premium: u16,
    bids: impl Fn([Option<u8>; 3]) -> [f64; 3],
) -> f64 {
    let feasible = |i: &usize| *i != first && prices[*i] <= cash;
    if !(0..3).any(|i| feasible(&i)) {
        return 0.;
    }
    let prices = prices.map(|p| f64::from(p) * (100. + f64::from(premium)) / 10000.);
    let mut expected = 0.;
    for (v, probability) in readings {
        let mut evidence = [None; 3];
        evidence[first] = Some(v);
        let values = bids(evidence);
        let best = (0..3)
            .filter(feasible)
            .map(|i| values[i] - prices[i])
            .fold(0., f64::max);
        expected += probability * best;
    }
    expected
}

#[cfg(test)]
mod tests {
    use super::super::{Incident, Study, World};
    use super::*;
    use serde_json::{Value, json};

    fn context() -> Context {
        let study = Study::load().unwrap();
        let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
        let mut c = Incident::begin(&world, &study.controller).context(world.original());
        c.raw = 3;
        c.emitted = 2;
        c.last = 0;
        c.state = [0., 0.4, 0.4 + 1e-14, 0.2 - 1e-14];
        c
    }

    fn head(outputs: usize) -> Value {
        json!({
            "hidden": {"weight": vec![[0.; 32]; 32], "bias": vec![0.; 32]},
            "history": vec![[0.; 8]; 32],
            "output": {"weight": vec![[0.; 32]; outputs], "bias": vec![0.; outputs]}
        })
    }

    #[test]
    fn rejects_wrong_sources_and_invalid_risk_distributions() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/outlook/model.json"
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
        reject!(m.format, "yunxi-outlook/2".into());
        reject!(m.domain, "live".into());
        reject!(m.dataset, "a".repeat(63));
        reject!(m.dataset, "g".repeat(64));
        reject!(m.source, "b".repeat(64));
        reject!(m.costly.weight, 75);
        reject!(m.standard.scale, 90);
        reject!(m.costly.risk, 0);
        reject!(m.standard.option, 0);
        reject!(m.standard.tables[1][0][0], 1);
        reject!(m.costly.tables[3][1][0], 10001);
        reject!(m.standard.tables[1][4], vec![0; 300]);
        reject!(m.costly.tables[2], vec![vec![0; 241]; 179]);
        m.costly.tables[4][10].fill(0);
        reject!(m.costly.tables[4][10][240], 1);
    }

    #[test]
    fn relative_symbols_use_the_empty_prefix_and_mean_logits_per_channel() {
        let mut m = Model::load().unwrap();
        let mut c = context();
        let mut h = head(12);
        for i in 0..3 {
            h["hidden"]["weight"][i][i] = json!(1.);
            h["history"][i][7] = json!(1.);
            h["output"]["weight"][5 * i + 1][i] = json!(3.);
        }
        // A shared offset forces numerically stable per-channel normalization.
        h["output"]["bias"] = json!(vec![3000.; 12]);
        m.heads = serde_json::from_value(json!([h, head(12), head(12)])).unwrap();
        let mut history = [0.; 8];
        history[7] = 0.5;
        for test in 0..4 {
            c.test = test;
            let lamp = c.original[test as usize];
            let rows = m.readings(&c, &history);
            for (i, row) in rows.into_iter().enumerate() {
                let expected = if i == 2 {
                    [[0, 3, 2, 1], [1, 3, 2, 0], [2, 3, 1, 0], [3, 2, 1, 0]][lamp as usize]
                } else {
                    [3, 2, 1, 0]
                };
                assert_eq!(row.map(|(symbol, _)| symbol), expected);
                let odds = (0.5 + f64::from(lamp == [3, 2, 1][i])).tanh().exp();
                for (j, (_, p)) in row.into_iter().enumerate() {
                    let want = if j == i + 1 { odds } else { 1. } / (odds + 3.);
                    assert!((p - want).abs() < 1e-12);
                }
            }
        }
        assert_eq!(symbols([3, 3, 3, 3, 2]), [3, 2, 0, 1]);
    }

    #[test]
    fn expected_option_chooses_a_different_second_channel_or_stops() {
        let readings = [(2, 0.4), (1, 0.3), (3, 0.2), (0, 0.1)];
        let bids = |e: [Option<u8>; 3]| {
            assert!(e[0].is_none() && e[2].is_none());
            match e[1].unwrap() {
                2 => [1.5, 8., 1.8],
                1 => [0.8, 8., 2.1],
                _ => [0.1, 8., 0.2],
            }
        };
        // Effective costs are 0.30 and 0.75, with 0.65 already spent.
        let value = |cash| continuation(1, readings, PRICES[2], cash, 50, bids);
        assert!((value(65) - (0.4 * 1.2 + 0.3 * 1.35)).abs() < 1e-12);
        assert!((value(20) - (0.4 * 1.2 + 0.3 * 0.5)).abs() < 1e-12);
        assert_eq!(value(19), 0.);
    }

    #[test]
    fn price_and_replan_from_the_debited_balance_and_actual_observation() {
        use Mode::*;
        let mut m = Model::load().unwrap();
        let mut base = scarcity::Model::load().unwrap();
        let c = context();
        let f = Forecast {
            p: [0.1, 0.7, 0.2],
            mode: [1., 0., 0.],
            rate: 0.2,
            fixed: [1., 0., 0.],
        };
        m.standard.scale = 80;
        m.standard.risk = 400;
        m.standard.tables[4][91][..300].fill(10000);
        m.standard.tables[4][91][300] = 9999;
        let mut cash = 600;
        let (_, premium) = m.acquire(&c, f, PRICES[0], 91, &mut cash, (&base, NoOption), |_| 0);
        // Each component is rounded down separately, including the old 93% quote.
        assert_eq!(premium, 74 + 399);

        m.heads = serde_json::from_value(json!(vec![head(12); 3])).unwrap();
        m.costly.weight = 25;
        m.costly.risk = 100;
        m.costly.scale = 120;
        m.costly.tables[4][1][..120].fill(10000);
        m.costly.tables[4][1][120..].fill(1000);

        // Only an observation matching the raw symbol makes a repeat worth
        // 0.90. The classifier predicts it with probability 1/4.
        let mut h = head(9);
        h["hidden"]["weight"][0][11] = json!(1.);
        h["output"]["weight"][2][0] = json!(0.9 / 1f64.tanh());
        for (future, option, mode, raw, before, premium, path) in [
            (0.6, 100, NoRisk, true, 600, 0, vec![0, 2]),
            (0.402, 100, NoRisk, true, 600, 0, vec![0, 2]),
            (0.6, 100, NoRisk, false, 600, 0, vec![0]),
            (0.6, 100, NoRisk, true, 65, 31, vec![]),
            (0.6, 50, NoRisk, true, 600, 0, vec![]),
            (0.6, 100, Full, true, 600, 10, vec![]),
            (0.6, 100, Neither, true, 600, 0, vec![]),
            (0.6, 100, NoOption, true, 600, 10, vec![]),
            (1.2, 100, Full, true, 600, 10, vec![0]),
            (1.2, 100, NoOption, true, 600, 10, vec![0]),
            (0.802, 100, Neither, true, 600, 0, vec![0, 2]),
        ] {
            m.costly.option = option;
            h["output"]["bias"][3] = json!(future);
            base.heads = serde_json::from_value(json!(vec![h.clone(); 3])).unwrap();
            let mut cash = before;
            let mut reads = vec![];
            let (choice, rate) = m.acquire(&c, f, PRICES[2], 1, &mut cash, (&base, mode), |i| {
                reads.push(i as u8);
                if raw { c.raw } else { c.last }
            });
            assert_eq!(rate, premium, "{mode:?}");
            assert_eq!(reads, path, "{mode:?}");
            assert_eq!(choice.path, path);
            assert_eq!(
                before - cash,
                path.iter().map(|&i| PRICES[2][i as usize]).sum::<u16>()
            );
        }
    }
}
