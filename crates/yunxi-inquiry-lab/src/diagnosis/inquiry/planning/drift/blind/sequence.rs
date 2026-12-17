// SPDX-License-Identifier: GPL-3.0-only
//! Estimate the gain of the next reading, including whether two readings
//! complement each other or the second one would suffice on its own.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::outlook::{self, FollowUp};
use super::speed::Forecast;
use super::{Context, Decision, PRICES, Prices, Result, opportunity, regret, scarcity};
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Full,
    NoBonus,
    NoPreview,
    Single,
    WaitOnly,
    Residual,
    Stacked,
    Rare,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    weight: u16,
    bonus: u16,
    option: u16,
    blend: u16,
    early: u16,
    // Forecast and update speed, ten-tick horizon, balance, proposed channel.
    losses: [Vec<Vec<[i32; 3]>>; 12],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    heads: Box<[Head<18, 16>; 3]>,
    standard: Curve,
    costly: Curve,
}

impl Curve {
    fn valid(&self, prices: Prices, unit: usize, width: usize) -> bool {
        matches!(self.weight, 0 | 25 | 50)
            && matches!(self.bonus, 25 | 100 | 250)
            && matches!(self.option, 50 | 100)
            && matches!(self.blend, 0 | 25 | 50 | 100)
            && matches!(self.early, 0 | 25 | 50)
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
            Mode::WaitOnly => (100, 0),
            Mode::Residual => (0, 100),
            Mode::Stacked => (100, 100),
            _ => (100 - self.blend, self.blend),
        }
    }

    fn bids(
        &self,
        scores: [f64; 18],
        losses: [i32; 3],
        value: u16,
        first_price: Option<u16>,
        mode: Mode,
    ) -> [f64; 3] {
        std::array::from_fn(|i| {
            let clipped = |start: usize| scores[start + i].clamp(0., 1.);
            let extra = match first_price {
                None => 0.25 * clipped(9),
                Some(_) if mode == Mode::NoBonus => 0.,
                Some(price) => {
                    let substitute = f64::from(price) / 100. * clipped(15);
                    f64::from(self.bonus) / 100. * (clipped(6) + clipped(12) - substitute)
                }
            };
            scores[i] + f64::from(self.weight) / 100. * scores[i + 3]
                - f64::from(value) * f64::from(losses[i]) / 10000.
                + extra
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Detector {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    head: Box<Head<3, 16>>,
}

pub(super) struct Model {
    policy: Policy,
    detector: Box<Head<3, 16>>,
}

const POLICY_HASH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../training/inquiry/sequence/model.sha256"
));

impl Detector {
    fn decode(raw: &[u8], hash: &str) -> Result<Box<Head<3, 16>>> {
        if checksum(raw) != hash.trim() {
            return Err("invalid sequence detector checksum".into());
        }
        let detector: Self = serde_json::from_slice(raw)?;
        if detector.format != "yunxi-sequence-rare/1"
            || detector.domain != "synthetic"
            || detector.dataset.len() != 64
            || !detector.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || detector.source != POLICY_HASH.trim()
            || !detector.head.finite()
        {
            return Err("invalid sequence detector".into());
        }
        Ok(detector.head)
    }
}

impl Policy {
    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid sequence checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if !model.valid() {
            return Err("invalid sequence model".into());
        }
        Ok(model)
    }

    fn valid(&self) -> bool {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/realize/model.sha256"
        ));
        self.format == "yunxi-sequence/1"
            && self.domain == "synthetic"
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && self.source == source.trim()
            && self.heads.iter().all(Head::finite)
            && self.standard.valid(PRICES[0], 2, 301)
            && self.costly.valid(PRICES[2], 5, 241)
    }
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        let policy = Policy::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/sequence/model.json"
            )),
            POLICY_HASH,
        )?;
        let detector = Detector::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/sequence/rare.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/sequence/rare.sha256"
            )),
        )?;
        Ok(Self { policy, detector })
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
            (&self.policy.standard, 2)
        } else {
            (&self.policy.costly, 5)
        };
        let (wait, value) = curve.charges(mode);
        let early = if left >= 90 { curve.early } else { 0 };
        let premium = |balance| {
            let (_, rate) = base.terms(forecast, prices, left, balance, scarcity::Mode::Adaptive);
            (u32::from(rate) * u32::from(wait) / 100) as u16 + early
        };
        let history = opportunity::history(forecast);
        let h = regret::inputs(context, history);
        let state = scarcity::bucket(forecast) + 6 * usize::from(forecast.rate >= 0.80);
        let losses = &curve.losses[state][left.div_ceil(10) as usize];
        let bids = |balance: u16, evidence: [Option<u8>; 3]| {
            let x = context.features(evidence);
            let scores = opportunity::values(&self.policy.heads, &x, &h);
            let first = evidence.iter().position(Option::is_some).map(|i| prices[i]);
            let mut values = curve.bids(
                scores,
                losses[usize::from(balance / unit)],
                value,
                first,
                mode,
            );
            if mode == Mode::Rare && first.is_some() {
                // The cost-sensitive classifier supplies an incentive, not a
                // calibrated probability. Use the same rule during preview.
                for (bid, logit) in values.iter_mut().zip(self.detector.eval(&x, &h)) {
                    *bid += 1. / (1. + (-logit).exp());
                }
            }
            values
        };
        let follow_up = match mode {
            Mode::Single => FollowUp::Single,
            Mode::NoPreview => FollowUp::Sequential,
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
    use Mode::*;
    use serde_json::{Value, json};

    #[test]
    fn rejects_incompatible_lineage_pricing_and_loss_cells() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/sequence/model.json"
        ));
        assert!(Policy::decode(raw, "bad").is_err());
        let mut m = Model::load().unwrap().policy;
        macro_rules! reject {
            ($field:expr, $bad:expr) => {{
                let original = std::mem::replace(&mut $field, $bad);
                assert!(!m.valid(), stringify!($field));
                $field = original;
            }};
        }
        reject!(m.format, "yunxi-sequence/2".into());
        reject!(m.domain, "live".into());
        reject!(m.dataset, "a".repeat(63));
        reject!(m.dataset, "g".repeat(64));
        reject!(m.source, "b".repeat(64));
        reject!(m.standard.weight, 75);
        reject!(m.costly.bonus, 0);

        reject!(m.standard.blend, 75);
        reject!(m.costly.early, 75);
        reject!(m.standard.option, 0);
        reject!(m.standard.losses[11], vec![vec![[0; 3]; 301]; 18]);
        reject!(m.costly.losses[0][2], vec![[0; 3]; 240]);
        reject!(m.standard.losses[10][0][300][0], 1);
        reject!(m.costly.losses[1][17][12][1], -1);
        reject!(m.standard.losses[2][1][4][2], 1);
        reject!(m.standard.losses[2][1][5][2], -125301);
        reject!(m.costly.losses[9][17][13][1], 125301);
        m.costly.losses[1][17][13][1] = -125300;
        m.standard.losses[2][1][5][2] = 125300;
        assert!(m.valid());
    }

    #[test]
    fn bids_separate_single_success_from_pair_advantage_and_substitution() {
        let mut curve = Model::load().unwrap().policy.costly;
        curve.weight = 25;
        curve.bonus = 250;
        let scores = [
            1., 0., -0.25, 2., -1., 0., 1.2, -0.25, 0.2, -0.1, 1.1, 0.4, -0.1, 1.1, 0.4, 2., -0.5,
            0.5,
        ];
        for (mode, paid, expected) in [
            (Full, None, [1.375, 0.20, -0.15]),
            (NoBonus, None, [1.375, 0.20, -0.15]),
            (Full, Some(20), [3.375, 2.45, 1.]),
            (NoBonus, Some(20), [1.375, -0.05, -0.25]),
        ] {
            let bids = curve.bids(scores, [25, -40, 0], 50, paid, mode);
            for (got, want) in bids.into_iter().zip(expected) {
                assert!(
                    (got - want).abs() < 1e-12,
                    "{mode:?} {paid:?} {got} vs {want}"
                );
            }
        }
    }

    fn head() -> Value {
        json!({
            "hidden": {"weight": vec![[0.; 32]; 32], "bias": vec![0.; 32]},
            "history": vec![[0.; 16]; 32],
            "output": {"weight": vec![[0.; 32]; 18], "bias": vec![0.; 18]}
        })
    }

    fn fixture() -> (Model, scarcity::Model, outlook::Model, Context, Forecast) {
        let mut m = Model::load().unwrap();
        for curve in [&mut m.policy.standard, &mut m.policy.costly] {
            curve.weight = 0;
            curve.blend = 25;
            curve.early = 25;
            curve.bonus = 100;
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
            rate: 0.8,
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
    fn forecast_and_half_boundaries_select_one_reserve_without_charging_cash() {
        let (mut m, base, prior, c, mut f) = fixture();
        m.policy.costly.losses[10][9][120][0] = 20;
        m.policy.costly.losses[4][9][120][0] = -10;
        m.policy.standard.losses[10][9][300][0] = -4;
        // At the last first-half decision the old costly rate is 64,
        // followed by 63 on the next device. The new early premium ends there.
        for (mode, prices, left, speed, premium, hurdle) in [
            (Full, PRICES[2], 90, 0.80, 73, 0.396),
            (Full, PRICES[2], 89, 0.80, 47, 0.344),
            (Full, PRICES[2], 89, 0.79, 47, 0.269),
            (Stacked, PRICES[2], 90, 0.80, 89, 0.578),
            (WaitOnly, PRICES[2], 90, 0.80, 89, 0.378),
            (Residual, PRICES[2], 90, 0.80, 25, 0.45),
            (Single, PRICES[0], 90, 0.80, 89, 0.0656),
        ] {
            f.rate = speed;
            for (gain, take) in [(hurdle, false), (hurdle + 1e-5, true)] {
                let mut h = head();
                h["history"][0][1] = json!(1.);
                h["output"]["weight"][0][0] = json!(3. * gain / 0.7f64.tanh());
                m.policy.heads = serde_json::from_value(json!([head(), h, head()])).unwrap();
                let mut cash = 600;
                let (decision, rate) =
                    m.acquire(&c, f, prices, left, &mut cash, (&base, &prior, mode), |_| 0);
                assert_eq!(rate, premium, "{mode:?}");
                assert_eq!(
                    decision.path,
                    if take { vec![0] } else { vec![] },
                    "{mode:?} {gain} {speed}"
                );
                assert_eq!(cash, if take { 600 - prices[0] } else { 600 });
            }
        }
    }

    #[test]
    fn preview_and_paid_follow_up_reprice_the_remainder_and_respect_the_mode() {
        let (mut m, base, prior, c, f) = fixture();
        m.policy.costly.blend = 100;
        m.policy.costly.losses[10][1][14][0] = -5;
        m.policy.costly.losses[10][1][10][2] = 10;
        let mut h = head();
        h["hidden"]["weight"][0][0] = json!(1.);
        // A first reading costs 0.20 minus 0.05. The next costs 0.50 plus
        // 0.10 after the debit. Its bonus is 0.10 + 0.20 - 0.20 * 0.50.
        // Thus half of a (0.55 + 0.20 - 0.60) surplus funds the first bid.
        for (mode, gain, repeat, path) in [
            (Full, 0.075, 0.55, vec![]),
            (Full, 0.0751, 0.55, vec![0, 2]),
            (Full, 0.16, 0.39, vec![0]),
            (NoBonus, 0.16, 0.55, vec![0]),
            (NoBonus, 0.16, 0.61, vec![0, 2]),
            (NoPreview, 0.10, 0.55, vec![]),
            (NoPreview, 0.16, 0.55, vec![0, 2]),
            (Single, 0.10, 0.55, vec![]),
            (Single, 0.16, 0.55, vec![0]),
        ] {
            h["output"]["bias"][0] = json!(gain);
            for (j, y) in [(2, repeat), (8, 0.1), (14, 0.2), (17, 0.5)] {
                h["output"]["weight"][j][0] = json!(y / 1f64.tanh());
            }
            m.policy.heads = serde_json::from_value(json!(vec![h.clone(); 3])).unwrap();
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
            assert_eq!(reads, path, "{mode:?} {gain} {repeat}");
            assert_eq!(decision.path, path);
            assert_eq!(
                cash,
                70 - path.iter().map(|&j| PRICES[2][j as usize]).sum::<u16>()
            );
        }
    }

    #[test]
    fn rejects_incompatible_or_unlinked_rare_detector() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/sequence/rare.json"
        ));
        assert!(Detector::decode(raw, "bad").is_err());
        for (key, value) in [
            ("format", "yunxi-sequence/1".into()),
            ("domain", "live".into()),
            ("source", "f".repeat(64)),
            ("dataset", "a".repeat(63)),
            ("dataset", "g".repeat(64)),
        ] {
            let mut model: Value = serde_json::from_slice(raw).unwrap();
            model[key] = json!(value);
            let bytes = serde_json::to_vec(&model).unwrap();
            assert!(
                Detector::decode(&bytes, &checksum(&bytes)).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn rare_incentive_changes_only_the_predicted_and_paid_follow_up() {
        let (mut m, base, prior, c, f) = fixture();
        m.policy.costly.blend = 100;
        let mut detector = head();
        detector["hidden"]["weight"][0][0] = json!(1.);
        detector["history"][0][1] = json!(1.);
        detector["output"]["weight"] = json!(vec![[0.; 32]; 3]);
        detector["output"]["weight"][2][0] = json!(3f64.ln() / 1.7f64.tanh());
        detector["output"]["bias"] = json!([-30., -30., 0.]);
        m.detector = serde_json::from_value(detector).unwrap();

        // After the first purchase, sigmoid(log(3)) adds 0.75 to the
        // repeat. Half its 0.25 surplus lowers the first threshold to 0.075.
        let mut h = head();
        for (mode, opening, gain, path) in [
            (Rare, 70, 0.075, vec![]),
            (Rare, 70, 0.0751, vec![0, 2]),
            (Rare, 50, 0.10, vec![]),
            (Full, 70, 0.10, vec![]),
            (Full, 70, 0.21, vec![0]),
            (NoBonus, 70, 0.10, vec![]),
            (Single, 70, 0.10, vec![]),
            (NoPreview, 70, 0.21, vec![0]),
            (Residual, 70, 0.10, vec![]),
            (Stacked, 70, 0.10, vec![]),
            (WaitOnly, 70, 0.10, vec![]),
        ] {
            h["output"]["bias"][0] = json!(gain);
            m.policy.heads = serde_json::from_value(json!(vec![h.clone(); 3])).unwrap();
            let mut cash = opening;
            let (decision, _) = m.acquire(
                &c,
                f,
                PRICES[2],
                10,
                &mut cash,
                (&base, &prior, mode),
                |_| c.raw,
            );
            assert_eq!(decision.path, path, "{mode:?} {gain}");
            assert_eq!(
                cash,
                opening - path.iter().map(|&j| PRICES[2][j as usize]).sum::<u16>()
            );
        }
    }
}
