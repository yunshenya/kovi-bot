// SPDX-License-Identifier: GPL-3.0-only
//! Price an affordable action by the future learning value it displaces.
//! The curves depend on a forecast, time and wallet, never on the actual suffix.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::outlook::{self, FollowUp, RiskTables};
use super::speed::Forecast;
use super::{Context, Decision, PRICES, Prices, Result, opportunity, scarcity};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Full,
    Uncalibrated,
    NoLoss,
    NoOption,
    Direct,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    weight: u16,
    scale: u16,
    risk: u16,
    option: u16,
    loss: u16,
    tables: RiskTables,
    values: [Vec<Vec<u32>>; 6],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    heads: Box<[Head<9, 16>; 3]>,
    standard: Curve,
    costly: Curve,
}

impl Curve {
    fn valid(&self, width: usize) -> bool {
        matches!(self.weight, 0 | 25 | 50)
            && matches!(self.scale, 50 | 65 | 80 | 95 | 110)
            && matches!(self.risk, 25 | 50)
            && matches!(self.option, 50 | 100)
            && matches!(self.loss, 5 | 15 | 30)
            && outlook::valid_risks(&self.tables, width)
            && self.values.iter().all(|table| {
                table.len() == 180
                    && table.iter().all(|row| {
                        row.len() == width
                            && row[0] == 0
                            && row.is_sorted()
                            && row[width - 1] <= 125300
                    })
                    && table[0][width - 1] == 0
            })
    }
}

pub(super) fn inputs(c: &Context, history: [f64; 8]) -> [f64; 16] {
    let test = c.original[c.test as usize];
    let initial = c.original[c.initial as usize];
    let top = crate::policy::best(&c.state) as u8;
    let mut x = [0.; 16];
    x[..8].copy_from_slice(&history);
    x[8..].copy_from_slice(&[
        c.state[test as usize],
        c.state[c.last as usize],
        c.state[initial as usize],
        f64::from(test == c.raw),
        f64::from(test == c.emitted),
        f64::from(test == top),
        f64::from(test == c.last),
        f64::from(initial == c.raw),
    ]);
    x
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/regret/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/regret/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid regret checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if !model.valid() {
            return Err("invalid regret model".into());
        }
        Ok(model)
    }

    fn valid(&self) -> bool {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/outlook/model.sha256"
        ));
        self.format == "yunxi-regret/1"
            && self.domain == "synthetic"
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && self.source == source.trim()
            && self.heads.iter().all(Head::finite)
            && self.standard.valid(301)
            && self.costly.valid(241)
    }

    fn utility(&self, x: &[f64; 32], h: &[f64; 16], weight: u16) -> [f64; 3] {
        opportunity::utility(
            opportunity::values(&self.heads, x, h),
            f64::from(weight) / 100.,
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
        (base, prior, mode): (&scarcity::Model, &outlook::Model, Mode),
        read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let (curve, unit) = if prices == PRICES[0] {
            (&self.standard, 2)
        } else {
            (&self.costly, 5)
        };
        let state = scarcity::bucket(forecast);
        let risk = if mode == Mode::Uncalibrated {
            prior.risks(prices, state, left as usize)
        } else {
            &curve.tables[state][left as usize]
        };
        let values = &curve.values[state][left as usize];
        let index = |balance: u16| usize::from(balance / unit);
        let premium = |balance| {
            let (_, rate) = base.terms(forecast, prices, left, balance, scarcity::Mode::Adaptive);
            let reserve = u32::from(rate) * u32::from(curve.scale) / 100;
            let extra = u32::from(risk[index(balance)]) * u32::from(curve.risk) / 10000;
            (reserve + extra) as u16
        };
        let history = opportunity::history(forecast);
        let h = inputs(context, history);
        let bids = |balance: u16, evidence| {
            let mut bids = self.utility(&context.features(evidence), &h, curve.weight);
            if mode != Mode::NoLoss {
                for (bid, cost) in bids.iter_mut().zip(prices) {
                    if let Some(after) = balance.checked_sub(cost) {
                        // Both the learned return and its coefficient use hundredths.
                        let lost = values[index(balance)] - values[index(after)];
                        *bid -= f64::from(lost) * f64::from(curve.loss) / 10000.;
                    }
                }
            }
            bids
        };
        let follow_up = match mode {
            Mode::Direct => FollowUp::Single,
            Mode::NoOption => FollowUp::Sequential,
            _ => FollowUp::Lookahead(f64::from(curve.option) / 100.),
        };
        prior.purchase(
            context, history, prices, cash, follow_up, premium, bids, read,
        )
    }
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
        c.state = [0.33, 0.21, 0.13, 0.33 + 1e-14];
        c.original = [1, 3, 2, 0];
        c.initial = 0;
        c.test = 1;
        c.raw = 2;
        c.emitted = 3;
        c.last = 1;
        c
    }

    fn forecast() -> Forecast {
        Forecast {
            p: [0.1, 0.7, 0.2],
            mode: [1., 0., 0.],
            rate: 0.2,
            fixed: [1., 0., 0.],
        }
    }

    fn head() -> Value {
        json!({
            "hidden": {"weight": vec![[0.; 32]; 32], "bias": vec![0.; 32]},
            "history": vec![[0.; 16]; 32],
            "output": {"weight": vec![[0.; 32]; 9], "bias": vec![0.; 9]}
        })
    }

    #[test]
    fn rejects_unlinked_or_nonmonotone_counterfactuals() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/regret/model.json"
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
        reject!(m.format, "yunxi-regret/2".into());
        reject!(m.domain, "live".into());
        reject!(m.dataset, "a".repeat(63));
        reject!(m.dataset, "g".repeat(64));
        reject!(m.source, "b".repeat(64));
        reject!(m.costly.weight, 75);
        reject!(m.standard.scale, 90);
        reject!(m.costly.risk, 100);
        reject!(m.standard.option, 0);
        reject!(m.costly.loss, 0);
        reject!(m.standard.tables[3][0][0], 1);
        reject!(m.costly.tables[0][4][0], 10001);
        reject!(m.standard.values[2][1], vec![0; 300]);
        reject!(m.costly.values[0], vec![vec![0; 241]; 179]);
        reject!(m.standard.values[4][0][300], 1);
        reject!(m.standard.values[1][2], vec![1; 301]);
        m.costly.values[5][3].fill(0);
        reject!(m.costly.values[5][3][1], 1);
        reject!(m.costly.values[5][3][240], 125301);
        m.costly.values[5][3][240] = 125300;
        assert!(m.valid());
    }

    #[test]
    fn context_features_and_returns_use_all_three_heads_before_clipping() {
        let mut m = Model::load().unwrap();
        let mut c = context();
        let h = [0.1, 0.7, 0.2, 1., 0., 0., 0.2, 0.46];
        for i in 0..4 {
            c.test = i;
            c.initial = (i + 1) % 4;
            let lamp = [1, 3, 2, 0][i as usize];
            let initial = [3, 2, 0, 1][i as usize];
            let input = inputs(&c, h);
            assert_eq!(input[..8], h);
            assert_eq!(
                input[8..],
                [
                    c.state[lamp],
                    0.21,
                    c.state[initial],
                    f64::from(lamp == 2),
                    f64::from(lamp == 3),
                    f64::from(lamp == 0),
                    f64::from(lamp == 1),
                    f64::from(initial == 2)
                ]
            );
        }
        let mut net = head();
        net["hidden"]["weight"][0][3] = json!(1.);
        net["history"][0][11] = json!(1.);
        net["output"]["weight"][0][0] = json!(3.);
        net["output"]["bias"] = json!([0., 0., 3., 6., 0., -3., 6., 1.5, -2.]);
        m.heads = serde_json::from_value(json!([net, head(), head()])).unwrap();
        let mut x = [0.; 32];
        x[3] = 0.5;
        c.test = 2;
        let result = m.utility(&x, &inputs(&c, h), 25);
        assert!((result[0] - (1.5f64.tanh() + 0.625)).abs() < 1e-12);
        assert_eq!(&result[1..], &[0.0625, 0.75]);
    }

    #[test]
    fn calibration_changes_only_the_risk_component_of_the_rate() {
        use Mode::*;
        let mut m = Model::load().unwrap();
        let base = scarcity::Model::load().unwrap();
        let prior = outlook::Model::load().unwrap();
        let c = context();
        m.standard.scale = 95;
        m.standard.risk = 50;
        m.standard.tables[4][91].fill(10000);
        m.standard.tables[4][91][300] = 9999;
        m.costly.scale = 65;
        m.costly.risk = 25;
        m.costly.tables[4][91].fill(5001);
        m.costly.tables[4][91][..120].fill(10000);
        // Base rates 93 and 64. Each term is rounded down before addition.
        for (prices, cash, adjusted, raw) in [
            (PRICES[0], 600, 88 + 49, 88),
            (PRICES[2], 600, 41 + 12, 41),
            (PRICES[2], 70, 83 + 25, 83 + 23),
        ] {
            for mode in [Full, NoLoss, NoOption, Direct, Uncalibrated] {
                let mut balance = cash;
                let (_, rate) = m.acquire(
                    &c,
                    forecast(),
                    prices,
                    91,
                    &mut balance,
                    (&base, &prior, mode),
                    |_| 0,
                );
                assert_eq!(
                    rate,
                    if mode == Uncalibrated { raw } else { adjusted },
                    "{mode:?}"
                );
            }
        }
    }

    fn budget() -> Model {
        let mut m = Model::load().unwrap();
        m.costly.weight = 25;
        m.costly.loss = 15;
        m.costly.option = 50;
        m.costly.risk = 50;
        m.costly.tables[4][1].fill(0);
        let row = &mut m.costly.values[4][1];
        row[..107].fill(0);
        row[107..110].fill(50);
        row[110..116].fill(100);
        row[116] = 120;
        row[117..120].fill(130);
        row[120..].fill(200);
        m
    }

    #[test]
    fn lost_value_depends_on_each_channel_price_and_actual_cash() {
        use Mode::*;
        let mut m = budget();
        let base = scarcity::Model::load().unwrap();
        let prior = outlook::Model::load().unwrap();
        let c = context();
        // With 600 left the three purchases displace 0.80, 1.50 and 1.00
        // future points respectively, on top of the posted price.
        for (i, hurdle) in [0.32, 0.875, 0.65].into_iter().enumerate() {
            for (mode, gain, take) in [
                (Direct, hurdle, false),
                (Direct, hurdle + 1e-5, true),
                (NoLoss, hurdle, true),
            ] {
                let mut h = head();
                h["output"]["bias"][i] = json!(gain);
                m.heads = serde_json::from_value(json!(vec![h; 3])).unwrap();
                let mut cash = 600;
                let (decision, _) = m.acquire(
                    &c,
                    forecast(),
                    PRICES[2],
                    1,
                    &mut cash,
                    (&base, &prior, mode),
                    |_| 0,
                );
                assert_eq!(
                    decision.path,
                    if take { vec![i as u8] } else { vec![] },
                    "{i} {mode:?}"
                );
                assert_eq!(cash, if take { 600 - PRICES[2][i] } else { 600 });
            }
        }
    }

    #[test]
    fn option_and_real_second_purchase_reprice_after_the_first_debit() {
        use Mode::*;
        let mut m = budget();
        let base = scarcity::Model::load().unwrap();
        let prior = outlook::Model::load().unwrap();
        let c = context();
        m.costly.tables[4][1][..120].fill(10000);
        let mut h = head();
        h["hidden"]["weight"][0][0] = json!(1.);
        // After buying channel zero, the repeat has a 1.13 point return.
        // It costs 0.75 including its premium, plus 15% of 1.20 displaced.
        // This adds 0.10 to the first bid, reducing its threshold to 0.22.
        for (mode, gain, repeat, path) in [
            (Full, 0.22, 1.13, vec![]),
            (Full, 0.2205, 1.13, vec![0, 2]),
            (NoLoss, 0.02, 1.13, vec![0, 2]),
            (Uncalibrated, 0.21, 1.13, vec![0, 2]),
            (NoOption, 0.3, 1.13, vec![]),
            (NoOption, 0.4, 1.13, vec![0, 2]),
            // Either stale premium or stale opportunity loss admits a bad repeat.
            (NoOption, 0.4, 0.915, vec![0]),
            (Direct, 0.4, 1.13, vec![0]),
        ] {
            h["output"]["weight"][2][0] = json!(repeat / 1f64.tanh());
            h["output"]["bias"][3] = json!(gain * 4.);
            m.heads = serde_json::from_value(json!(vec![h.clone(); 3])).unwrap();
            let mut cash = 600;
            let mut reads = vec![];
            let (decision, _) = m.acquire(
                &c,
                forecast(),
                PRICES[2],
                1,
                &mut cash,
                (&base, &prior, mode),
                |i| {
                    reads.push(i as u8);
                    c.raw
                },
            );
            assert_eq!(reads, path, "{gain} {mode:?}");
            assert_eq!(decision.path, path);
            assert_eq!(
                cash,
                600 - path.iter().map(|&j| PRICES[2][j as usize]).sum::<u16>()
            );
        }
    }
}
