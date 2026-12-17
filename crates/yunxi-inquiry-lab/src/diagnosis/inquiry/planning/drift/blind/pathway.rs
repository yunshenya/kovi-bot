// SPDX-License-Identifier: GPL-3.0-only
//! Price the policy that will act after a reading, before buying it. The root
//! sees only the proposal and quotes. The second network sees paid evidence.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::speed::Forecast;
use super::{Context, Decision, PRICES, Prices, Result, budget, opportunity, regret, scarcity};
use serde::Deserialize;
use std::array::from_fn;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Full,
    Single,
    Commit,
    Fixed,
    Myopic,
    NoReserve,
    Eager,
    Focused,
    Locked,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    scale: u16,
    early: u16,
    option: u16,
    buffer: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    after: Box<[Head<9, 16>; 3]>,
    root: Box<[Head<9, 20>; 3]>,
    costly: Curve,
    standard: Curve,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Focus {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    root: Box<Head<3, 16>>,
    after: Box<Head<3, 16>>,
}

pub(super) struct Model {
    policy: Policy,
    focus: Focus,
}

const POLICY_HASH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../training/inquiry/pathway/model.sha256"
));

impl Curve {
    fn valid(&self) -> bool {
        matches!(self.scale, 65 | 95 | 125)
            && matches!(self.early, 0 | 50)
            && matches!(self.option, 50 | 100)
            && matches!(self.buffer, 0 | 5 | 10)
    }

    fn opening(
        &self,
        y: [f64; 9],
        quotes: [f64; 3],
        mode: Mode,
        focus: Option<(usize, [f64; 3])>,
    ) -> (f64, Option<usize>) {
        // For the committed controls, choose a pair against buying just i.
        // y[2+j] already includes the first gain. Pay each price only once.
        let mut fixed = 0.;
        let mut plan = None;
        for (j, price) in quotes.into_iter().enumerate() {
            let extra = y[2 + j] - y[0] - price;
            if price >= 0. && extra > fixed + 1e-12 {
                fixed = extra;
                plan = Some(j);
            }
        }
        let extra = match mode {
            Mode::Single | Mode::Myopic => 0.,
            Mode::Fixed => fixed,
            _ if quotes.iter().all(|&q| q < 0.) => 0.,
            // The frozen continuation can make mistakes. Keep its signed
            // net value, including the cost of any second experiment.
            _ => f64::from(self.option) / 100. * y[1] + incentive(y[8], mode),
        };
        // Cost-sensitive logits are incentives, not calibrated probabilities.
        // A positive pair margin also overrides the Locked control's plan.
        let mut margin = 0.;
        if let Some((i, scores)) = focus {
            for (j, price) in quotes.into_iter().enumerate() {
                if price < 0. {
                    continue;
                }
                // The excluded channel indexes an unordered pair at the root.
                let gain = y[5 + j] + emphasis(scores[3 - i - j]);
                if gain > margin + 1e-12 {
                    margin = gain;
                    plan = Some(j);
                }
            }
        }
        (y[0] + extra + margin - f64::from(self.buffer) / 100., plan)
    }
}

fn incentive(score: f64, mode: Mode) -> f64 {
    if mode == Mode::Eager {
        5. * score.clamp(0., 1.)
    } else {
        0.
    }
}

fn emphasis(logit: f64) -> f64 {
    3. / (1. + (-logit).exp())
}

impl Focus {
    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid pathway focus checksum".into());
        }
        let aux: Self = serde_json::from_slice(raw)?;
        if aux.format != "yunxi-pathway-focus/1"
            || aux.domain != "synthetic"
            || aux.dataset.len() != 64
            || !aux.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || aux.source != POLICY_HASH.trim()
            || !aux.root.finite()
            || !aux.after.finite()
        {
            return Err("invalid pathway focus model".into());
        }
        Ok(aux)
    }
}

impl Policy {
    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid pathway checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if !model.valid() {
            return Err("invalid pathway model".into());
        }
        Ok(model)
    }

    fn valid(&self) -> bool {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/sequence/model.sha256"
        ));
        self.format == "yunxi-pathway/1"
            && self.domain == "synthetic"
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && self.source == source.trim()
            && self.after.iter().all(Head::finite)
            && self.root.iter().all(Head::finite)
            && self.costly.valid()
            && self.standard.valid()
    }
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        let policy = Policy::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/pathway/model.json"
            )),
            POLICY_HASH,
        )?;
        let focus = Focus::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/pathway/focus.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/pathway/focus.sha256"
            )),
        )?;
        Ok(Self { policy, focus })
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
        mut read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let costly = prices != PRICES[0];
        let curve = if costly {
            &self.policy.costly
        } else {
            &self.policy.standard
        };
        let premium = |balance| {
            if mode == Mode::NoReserve {
                return 0;
            }
            let (_, rate) = base.terms(forecast, prices, left, balance, scarcity::Mode::Adaptive);
            let early = if left >= 90 { curve.early } else { 0 };
            (u32::from(rate) * u32::from(curve.scale) / 100) as u16 + early
        };
        let opening = premium(*cash);
        let history = regret::inputs(context, opportunity::history(forecast));
        let mut h = [0.; 20];
        h[..16].copy_from_slice(&history);
        h[19] = f64::from(costly);
        let empty = context.features([None; 3]);
        let focus = matches!(mode, Mode::Focused | Mode::Locked)
            .then(|| self.focus.root.eval(&empty, &history));
        let mut bids = [0.; 3];
        let mut plans = [None; 3];
        for i in 0..3 {
            let Some(balance) = cash.checked_sub(prices[i]) else {
                continue;
            };
            let rate = premium(balance);
            let quotes = from_fn(|j| {
                if i == j || prices[j] > balance {
                    -1.
                } else {
                    f64::from(prices[j]) / 100. * (1. + f64::from(rate) / 100.)
                }
            });
            h[16..19].copy_from_slice(&quotes);
            // The three acquisition flags are zero at the root. Mark only
            // the proposed channel, leaving all reading features empty.
            let mut x = empty;
            x[i] = 1.;
            let y = opportunity::values(&self.policy.root, &x, &h);
            (bids[i], plans[i]) = curve.opening(y, quotes, mode, focus.map(|scores| (i, scores)));
        }

        let mut evidence = [None; 3];
        let mut path = vec![];
        if let Some(i) = budget::best(bids, prices, opening, *cash, evidence) {
            *cash -= prices[i];
            evidence[i] = Some(read(i));
            path.push(i as u8);
            let second = match mode {
                Mode::Single => None,
                Mode::Commit | Mode::Fixed | Mode::Locked => plans[i],
                _ => {
                    let x = context.features(evidence);
                    let y = opportunity::values(&self.policy.after, &x, &history);
                    let mut gains = from_fn(|j| y[j] + 0.25 * y[3 + j] + incentive(y[6 + j], mode));
                    if mode == Mode::Focused {
                        for (gain, logit) in
                            gains.iter_mut().zip(self.focus.after.eval(&x, &history))
                        {
                            *gain += emphasis(logit);
                        }
                    }
                    budget::best(gains, prices, premium(*cash), *cash, evidence)
                }
            };
            if let Some(j) = second {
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
    use super::super::{Incident, Study, World};
    use super::*;
    use Mode::*;
    use serde_json::{Value, json};

    #[test]
    fn rejects_changed_lineage_and_out_of_grid_prices() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pathway/model.json"
        ));
        assert!(Policy::decode(raw, "bad").is_err());
        let mut m = Model::load().unwrap().policy;
        macro_rules! reject {
            ($field:expr, $bad:expr) => {{
                let saved = std::mem::replace(&mut $field, $bad);
                assert!(!m.valid(), stringify!($field));
                $field = saved;
            }};
        }
        reject!(m.format, "yunxi-pathway/2".into());
        reject!(m.domain, "live".into());
        reject!(m.source, "e".repeat(64));
        reject!(m.dataset, "a".repeat(63));
        reject!(m.dataset, "g".repeat(64));
        reject!(m.standard.scale, 100);
        reject!(m.costly.early, 25);
        reject!(m.standard.option, 0);
        reject!(m.costly.buffer, 15);
    }

    fn head(size: usize) -> Value {
        json!({
            "hidden": {"weight": vec![[0.; 32]; 32], "bias": vec![0.; 32]},
            "history": vec![vec![0.; size]; 32],
            "output": {"weight": vec![[0.; 32]; 9], "bias": vec![0.; 9]}
        })
    }

    struct Trial {
        model: Model,
        base: scarcity::Model,
        c: Context,
    }

    impl Trial {
        fn new() -> Self {
            let mut model = Model::load().unwrap();
            model.policy.costly = Curve {
                scale: 95,
                early: 50,
                option: 50,
                buffer: 5,
            };
            model.policy.standard = Curve {
                scale: 65,
                early: 0,
                option: 100,
                buffer: 0,
            };
            let study = Study::load().unwrap();
            let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
            Self {
                model,
                base: scarcity::Model::load().unwrap(),
                c: Incident::begin(&world, &study.controller).context(world.original()),
            }
        }

        fn run(
            &self,
            mode: Mode,
            cash: u16,
            reading: u8,
            prices: Prices,
            left: u32,
        ) -> (Vec<u8>, u16) {
            let f = Forecast {
                p: [0.1, 0.7, 0.2],
                mode: [1., 0., 0.],
                rate: 0.8,
                fixed: [1., 0., 0.],
            };
            let mut balance = cash;
            let mut path = vec![];
            let mut evidence = [None; 3];
            let (decision, rate) = self.model.acquire(
                &self.c,
                f,
                prices,
                left,
                &mut balance,
                (&self.base, mode),
                |i| {
                    assert_eq!(evidence[i], None);
                    path.push(i as u8);
                    let v = (reading + i as u8) % 4;
                    evidence[i] = Some(v);
                    v
                },
            );
            assert_eq!(decision.path, path);
            assert_eq!(decision.evidence, evidence);
            assert_eq!(
                balance,
                cash - path.iter().map(|&i| prices[i as usize]).sum::<u16>()
            );
            (path, rate)
        }
    }

    #[test]
    fn signed_continuation_and_fixed_pairs_have_distinct_thresholds() {
        let mut t = Trial::new();
        let mut after = head(16);
        after["output"]["bias"] = json!([9., 9., 0.4, 0., 0., 0., 0., 0., 0.03]);
        t.model.policy.after = serde_json::from_value(json!(vec![after; 3])).unwrap();
        // Channel zero costs 0.20 plus a 0.05 margin. Only the 0+2 pair
        // fits in 70. Its committed gross return is 0.76. Neither repeated
        // readings nor the expensive channel may benefit from the high bids.
        for (mode, cash, direct, extra, path) in [
            (Full, 70, 0.20, 0.10, vec![]),
            (Full, 70, 0.20, 0.1001, vec![0]),
            (Full, 70, 0.26, -0.03, vec![]),
            (Full, 69, 0.20, 0.40, vec![]),
            (Full, 69, 0.26, -0.40, vec![0]),
            (Commit, 70, 0.20, 0.10, vec![]),
            (Commit, 70, 0.20, 0.1001, vec![0, 2]),
            (Fixed, 70, 0.20, -0.40, vec![0, 2]),
            (Fixed, 69, 0.20, 0.40, vec![]),
            (Eager, 70, 0.15, 0., vec![]),
            (Eager, 70, 0.16, 0., vec![0, 2]),
            (Eager, 69, 0.16, 0., vec![]),
            (Myopic, 70, 0.20, 0.40, vec![]),
            (Single, 70, 0.20, 0.40, vec![]),
        ] {
            let mut root = head(20);
            root["output"]["bias"] = json!([direct, extra, 0.76, 9., 0.76, 8., 8., 8., 0.02]);
            t.model.policy.root = serde_json::from_value(json!(vec![root; 3])).unwrap();
            assert_eq!(
                t.run(mode, cash, t.c.raw, PRICES[2], 0).0,
                path,
                "{mode:?} {direct} {extra}"
            );
        }
    }

    #[test]
    fn paid_reading_can_redirect_or_stop_only_conditional_policies() {
        let mut t = Trial::new();
        let mut root = head(20);
        root["hidden"]["weight"][0][0] = json!(1.);
        // Ignoring prices would favor channel 1. With the quotes, channel 2
        // wins by 0.03, unless a paid reading lifts channel 1 above its cost.
        for (k, v) in [(0, 0.3), (3, 1.0), (4, 0.88)] {
            root["output"]["weight"][k][0] = json!(v / 1f64.tanh());
        }
        t.model.policy.root = serde_json::from_value(json!(vec![root; 3])).unwrap();
        let mut h = head(16);
        h["hidden"]["weight"][0][11] = json!(1.);
        h["output"]["bias"][1] = json!(0.64);
        h["output"]["weight"][4][0] = json!(0.08 / 1f64.tanh());
        t.model.policy.after = serde_json::from_value(json!(vec![h; 3])).unwrap();
        for (mode, yes, no) in [
            (Full, vec![0, 1], vec![0]),
            (Myopic, vec![0, 1], vec![0]),
            (Single, vec![0], vec![0]),
            (Commit, vec![0, 2], vec![0, 2]),
            (Fixed, vec![0, 2], vec![0, 2]),
        ] {
            assert_eq!(t.run(mode, 85, t.c.raw, PRICES[2], 0).0, yes, "{mode:?}");
            assert_eq!(t.run(mode, 85, t.c.raw ^ 1, PRICES[2], 0).0, no, "{mode:?}");
        }
    }

    #[test]
    fn reserve_uses_the_remainder_in_both_the_proposal_and_the_paid_branch() {
        let mut t = Trial::new();
        // At 600 the costly rate before scaling is 64, then 17 at 580.
        // The boundary at 90 adds 50 to both rates only in the first half.
        for (mode, prices, left, rate, hurdle, quote) in [
            (Full, PRICES[2], 90, 110, 0.47, 0.83),
            (Full, PRICES[2], 89, 59, 0.368, 0.58),
            (NoReserve, PRICES[2], 90, 0, 0.25, 0.50),
            (Full, PRICES[0], 90, 55, 0.062, 0.155),
        ] {
            for (offset, path) in [(0., vec![]), (1e-6, vec![0]), (2e-6, vec![0, 2])] {
                let mut root = head(20);
                root["history"][0][1] = json!(1.);
                root["history"][0][18] = json!(1.);
                root["history"][0][19] = json!(-1.);
                let input = 0.7 + quote - f64::from(prices == PRICES[2]);
                root["output"]["weight"][0][0] = json!(3. * (hurdle + offset) / input.tanh());
                t.model.policy.root =
                    serde_json::from_value(json!([head(20), root, head(20)])).unwrap();
                let mut h = head(16);
                h["history"][0][1] = json!(1.);
                h["output"]["weight"][2][0] = json!(3. * (quote + offset - 1e-6) / 0.7f64.tanh());
                t.model.policy.after =
                    serde_json::from_value(json!([head(16), h, head(16)])).unwrap();
                assert_eq!(
                    t.run(mode, 600, t.c.raw, prices, left),
                    (path, rate),
                    "{mode:?} {left}"
                );
            }
        }
    }

    #[test]
    fn focus_must_be_linked_to_the_current_two_stage_policy() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pathway/focus.json"
        ));
        assert!(Focus::decode(raw, "bad").is_err());
        for (field, value) in [
            ("format", "yunxi-pathway/1".into()),
            ("domain", "live".into()),
            ("dataset", "f".repeat(63)),
            ("dataset", "g".repeat(64)),
            ("source", "e".repeat(64)),
        ] {
            let mut m: Value = serde_json::from_slice(raw).unwrap();
            m[field] = json!(value);
            let bytes = serde_json::to_vec(&m).unwrap();
            assert!(Focus::decode(&bytes, &checksum(&bytes)).is_err(), "{field}");
        }
    }

    #[test]
    fn focus_indexes_pairs_before_purchase_and_channels_afterwards() {
        let mut t = Trial::new();
        let mut rare = head(16);
        rare["output"]["weight"] = json!(vec![[0.; 32]; 3]);
        rare["output"]["bias"] = json!([-20., 0., -20.]);
        rare["history"][0][1] = json!(1.);
        rare["output"]["weight"][1][0] = json!(-3f64.ln() / 0.7f64.tanh());
        t.model.focus.root = serde_json::from_value(rare.clone()).unwrap();
        rare["hidden"]["weight"][0][11] = json!(1.);
        rare["output"]["bias"][1] = json!(-4.);
        rare["output"]["weight"][1][0] = json!((4. - 3f64.ln()) / 1.7f64.tanh());
        t.model.focus.after = serde_json::from_value(rare).unwrap();

        let mut h = head(16);
        h["output"]["bias"][1] = json!(-0.09);
        t.model.policy.after = serde_json::from_value(json!(vec![h; 3])).unwrap();
        let mut root = head(20);
        root["hidden"]["weight"][0][0] = json!(1.);
        for k in 5..8 {
            root["output"]["bias"][k] = json!(-4.);
        }
        // At the root output 1 identifies pair 0+2. The incentive minus
        // the predicted shortfall adds 0.75 - 0.60. After a matching
        // reading the same output now makes channel 1 worth 0.75 - 0.09.
        for (mode, cash, direct, shortfall, yes, no) in [
            (Focused, 85, 0.08, 0.60, vec![], vec![]),
            (Focused, 85, 0.0801, 0.60, vec![0, 1], vec![0]),
            (Locked, 85, 0.0801, 0.60, vec![0, 2], vec![0, 2]),
            (Locked, 85, 0.30, 0.80, vec![0, 1], vec![0, 1]),
            (Locked, 69, 0.0801, 0.60, vec![], vec![]),
            (Full, 85, 0.0801, 0.60, vec![], vec![]),
            (Commit, 85, 0.0801, 0.60, vec![], vec![]),
        ] {
            for (k, v) in [
                (0, direct),
                (1, 0.04),
                (3, 1.),
                (5, 9.),
                (6, 3.),
                (7, 4. - shortfall),
            ] {
                root["output"]["weight"][k][0] = json!(v / 1f64.tanh());
            }
            t.model.policy.root = serde_json::from_value(json!(vec![root.clone(); 3])).unwrap();
            assert_eq!(t.run(mode, cash, t.c.raw, PRICES[2], 0).0, yes, "{mode:?}");
            assert_eq!(
                t.run(mode, cash, t.c.raw ^ 1, PRICES[2], 0).0,
                no,
                "{mode:?}"
            );
        }
    }
}
