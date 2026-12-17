// SPDX-License-Identifier: GPL-3.0-only
//! Price the future opportunities a frozen policy would actually realize.
//! The signed estimates are learned offline. Only the current wallet and
//! receipts, including a paid first reading, enter the next decision.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::outlook::{self, FollowUp};
use super::speed::Forecast;
use super::{Context, Decision, PRICES, Prices, Result, opportunity, regret, scarcity};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Full,
    Stacked,
    WaitOnly,
    ValueOnly,
    Neither,
    NoPair,
    Single,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    weight: u16,
    wait: u16,
    value: u16,
    penalty: u16,
    pair: u16,
    option: u16,
    // Forecast state, remaining time bin, cash, proposed channel.
    losses: [Vec<Vec<[i32; 3]>>; 6],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    heads: Box<[Head<12, 16>; 3]>,
    standard: Curve,
    costly: Curve,
}

impl Curve {
    fn valid(&self, prices: Prices, unit: usize, width: usize) -> bool {
        matches!(self.weight, 0 | 25 | 50)
            && matches!(
                (self.wait, self.value),
                (0, 0 | 50 | 100) | (50, 0 | 25 | 50) | (75, 0 | 25) | (100, 0 | 50)
            )
            && matches!(self.penalty, 0 | 10 | 25)
            && matches!(self.pair, 50 | 100)
            && matches!(self.option, 50 | 100)
            && self.losses.iter().all(|table| {
                table.len() == 19
                    && table.iter().enumerate().all(|(bin, row)| {
                        row.len() == width
                            && row.iter().enumerate().all(|(cash, loss)| {
                                loss.iter().zip(prices).all(|(&v, price)| {
                                    if bin == 0 || cash * unit < usize::from(price) {
                                        v == 0
                                    } else {
                                        (-125300..=125300).contains(&v)
                                    }
                                })
                            })
                    })
            })
    }

    fn charges(&self, mode: Mode) -> (u16, u16) {
        match mode {
            Mode::Stacked => (100, 100),
            Mode::WaitOnly => (100, 0),
            Mode::ValueOnly => (0, 100),
            Mode::Neither => (0, 0),
            Mode::Full | Mode::NoPair | Mode::Single => (self.wait, self.value),
        }
    }

    fn bids(&self, scores: [f64; 12], losses: [i32; 3], value: u16, first_price: u16) -> [f64; 3] {
        // The first price is used only to discount a potentially redundant
        // combination. It never changes the amount debited from the wallet.
        let pair = f64::from(self.pair) * f64::from(first_price) / 10000.;
        std::array::from_fn(|i| {
            let waste = 1. - scores[i + 6].clamp(0., 1.);
            let redundant = 1. - scores[i + 9].clamp(0., 1.);
            scores[i] + f64::from(self.weight) / 100. * scores[i + 3]
                - f64::from(self.penalty) / 100. * waste
                - f64::from(value) * f64::from(losses[i]) / 10000.
                - pair * redundant
        })
    }
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/realize/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/realize/model.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid realize checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if !model.valid() {
            return Err("invalid realize model".into());
        }
        Ok(model)
    }

    fn valid(&self) -> bool {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/regret/model.sha256"
        ));
        self.format == "yunxi-realize/1"
            && self.domain == "synthetic"
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && self.source == source.trim()
            && self.heads.iter().all(Head::finite)
            && self.standard.valid(PRICES[0], 2, 301)
            && self.costly.valid(PRICES[2], 5, 241)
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
        let (wait, value) = curve.charges(mode);
        let premium = |balance| {
            let (_, rate) = base.terms(forecast, prices, left, balance, scarcity::Mode::Adaptive);
            (u32::from(rate) * u32::from(wait) / 100) as u16
        };
        let history = opportunity::history(forecast);
        let h = regret::inputs(context, history);
        let losses = &curve.losses[scarcity::bucket(forecast)][left.div_ceil(10) as usize];
        let bids = |balance: u16, evidence: [Option<u8>; 3]| {
            let scores = opportunity::values(&self.heads, &context.features(evidence), &h);
            let first_price = if mode == Mode::NoPair {
                0
            } else {
                evidence
                    .iter()
                    .position(Option::is_some)
                    .map_or(0, |i| prices[i])
            };
            curve.bids(
                scores,
                losses[usize::from(balance / unit)],
                value,
                first_price,
            )
        };
        let follow_up = if mode == Mode::Single {
            FollowUp::Single
        } else {
            FollowUp::Lookahead(f64::from(curve.option) / 100.)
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
    use Mode::*;
    use serde_json::{Value, json};

    #[test]
    fn rejects_incompatible_lineage_pricing_and_loss_cells() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/realize/model.json"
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
        reject!(m.format, "yunxi-realize/2".into());
        reject!(m.domain, "live".into());
        reject!(m.dataset, "a".repeat(63));
        reject!(m.dataset, "g".repeat(64));
        reject!(m.source, "b".repeat(64));
        reject!(m.standard.weight, 75);
        reject!(m.costly.penalty, 50);
        reject!(m.standard.pair, 0);
        reject!(m.costly.option, 25);
        m.standard.wait = 75;
        m.standard.value = 25;
        reject!(m.standard.value, 50);
        reject!(m.standard.losses[3], vec![vec![[0; 3]; 301]; 18]);
        reject!(m.costly.losses[0][2], vec![[0; 3]; 240]);
        reject!(m.standard.losses[3][0][300][0], 1);
        reject!(m.costly.losses[1][17][12][1], -1); // 60 cannot buy the 65 channel.
        reject!(m.standard.losses[2][1][4][2], 1);
        reject!(m.standard.losses[2][1][5][2], -125301);
        reject!(m.costly.losses[1][17][13][1], 125301);
        m.costly.losses[1][17][13][1] = -125300;
        m.standard.losses[2][1][5][2] = 125300;
        assert!(m.valid());
    }

    #[test]
    fn bids_distinguish_waste_redundancy_and_signed_displacement() {
        let mut c = Model::load().unwrap().costly;
        c.weight = 25;
        c.penalty = 10;
        c.pair = 50;
        let scores = [1., 0., 0., 2., -1., 0., -1., 1.5, 0.5, 2., -1., 0.25];
        let losses = [20, -60, 0];
        assert_eq!(
            c.bids(scores, losses, 25, 0),
            [1.5 - 0.1 - 0.05, -0.25 + 0.15, -0.05]
        );
        // Buying a 20-cent first reading only discounts subsequent bids.
        let bids = c.bids(scores, losses, 25, 20);
        for (bid, expected) in bids.into_iter().zip([1.35, -0.2, -0.125]) {
            assert!((bid - expected).abs() < 1e-12);
        }
    }

    fn head() -> Value {
        json!({
            "hidden": {"weight": vec![[0.; 32]; 32], "bias": vec![0.; 32]},
            "history": vec![[0.; 16]; 32],
            "output": {"weight": vec![[0.; 32]; 12], "bias": vec![0.; 12]}
        })
    }

    fn fixture() -> (Model, scarcity::Model, outlook::Model, Context, Forecast) {
        let mut m = Model::load().unwrap();
        for curve in [&mut m.standard, &mut m.costly] {
            curve.weight = 0;
            curve.wait = 75;
            curve.value = 25;
            curve.penalty = 0;
            curve.pair = 50;
            curve.option = 50;
            for row in curve.losses.iter_mut().flatten() {
                row.fill([0; 3]);
            }
        }
        let study = Study::load().unwrap();
        let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
        let c = Incident::begin(&world, &study.controller).context(world.original());
        let f = Forecast {
            p: [0.1, 0.7, 0.2],
            mode: [1., 0., 0.],
            rate: 0.2,
            fixed: [1., 0., 0.],
        };
        (
            m,
            scarcity::Model::load().unwrap(),
            outlook::Model::load().unwrap(),
            c,
            f,
        )
    }

    #[test]
    fn first_bid_crosses_wait_and_value_without_charging_the_wallet_twice() {
        let (mut m, base, prior, c, f) = fixture();
        m.costly.losses[4][10][120][0] = 20;
        m.standard.losses[4][10][300][0] = -4;
        // Check exact break-even and a strict win for each arm. The old
        // adaptive premiums at 91 ticks are 64 (costly) and 93 (standard).
        for (mode, prices, premium, hurdle) in [
            (Full, PRICES[2], 48, 0.346),
            (Stacked, PRICES[2], 64, 0.528),
            (WaitOnly, PRICES[2], 64, 0.328),
            (ValueOnly, PRICES[2], 0, 0.40),
            (Neither, PRICES[2], 0, 0.20),
            (NoPair, PRICES[2], 48, 0.346),
            (Single, PRICES[0], 69, 0.0576),
        ] {
            for (gain, take) in [(hurdle, false), (hurdle + 1e-5, true)] {
                let mut h = head();
                h["history"][0][1] = json!(1.);
                h["output"]["weight"][0][0] = json!(3. * gain / 0.7f64.tanh());
                m.heads = serde_json::from_value(json!([head(), h, head()])).unwrap();
                let mut cash = 600;
                let (decision, rate) =
                    m.acquire(&c, f, prices, 91, &mut cash, (&base, &prior, mode), |_| 0);
                assert_eq!(rate, premium, "{mode:?}");
                assert_eq!(
                    decision.path,
                    if take { vec![0] } else { vec![] },
                    "{mode:?} {gain}"
                );
                assert_eq!(cash, if take { 600 - prices[0] } else { 600 });
            }
        }
    }

    #[test]
    fn projected_and_paid_pairs_use_the_first_price_and_the_remaining_cash() {
        let (mut m, base, prior, c, f) = fixture();
        m.costly.wait = 0;
        m.costly.value = 100;
        m.costly.losses[4][1][14][0] = -5;
        m.costly.losses[4][1][10][2] = 10;
        let mut h = head();
        h["hidden"]["weight"][0][0] = json!(1.);
        // At 70 cents the first costs 0.20 with a predicted 0.05 future
        // improvement. With 50 left, a redundant repeat needs 0.50 plus
        // 0.10 lost value plus 0.10 redundancy. Half its surplus backs the first.
        for (mode, gain, repeat, useful, path) in [
            (Full, 0.10, 0.8, 0., vec![]),
            (Full, 0.1001, 0.8, 0., vec![0, 2]),
            (Full, 0.2, 0.69, 0., vec![0]),
            (Full, 0.2, 0.69, 1., vec![0, 2]),
            (NoPair, 0.1, 0.8, 0., vec![0, 2]),
            (Single, 0.1, 0.8, 1., vec![]),
            (Single, 0.2, 0.8, 1., vec![0]),
        ] {
            h["output"]["bias"][0] = json!(gain);
            h["output"]["weight"][2][0] = json!(repeat / 1f64.tanh());
            h["output"]["weight"][11][0] = json!(useful / 1f64.tanh());
            m.heads = serde_json::from_value(json!(vec![h.clone(); 3])).unwrap();
            let mut cash = 70;
            let mut reads = vec![];
            let (decision, _) = m.acquire(
                &c,
                f,
                PRICES[2],
                10,
                &mut cash,
                (&base, &prior, mode),
                |i| {
                    reads.push(i as u8);
                    c.raw
                },
            );
            assert_eq!(reads, path, "{mode:?} {gain} {repeat} {useful}");
            assert_eq!(decision.path, path);
            assert_eq!(
                cash,
                70 - path.iter().map(|&j| PRICES[2][j as usize]).sum::<u16>()
            );
        }
    }
}
