// SPDX-License-Identifier: GPL-3.0-only
//! Compare opening orders without peeking at a reading. Only the blind
//! control commits to the second decision before receiving the first result.
use super::super::super::super::network::checksum;
use super::super::network::Head;
use super::speed::Forecast;
use super::{
    Context, Decision, PRICES, Prices, Result, budget, opportunity, outlook, regret, scarcity,
};
use serde::Deserialize;
use std::array::from_fn;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Full,
    Symmetric,
    Reverse,
    NoRare,
    Blind,
    Single,
    Myopic,
    Eager,
    Selective,
    Flipped,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Curve {
    scale: u16,
    early: u16,
    penalty: u16,
    boost: u16,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    format: String,
    domain: String,
    source: String,
    dataset: String,
    root: Box<[Head<21, 17>; 3]>,
    after: Box<[Head<12, 17>; 3]>,
    standard: Curve,
    costly: Curve,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Priority {
    format: String,
    domain: String,
    source: String,
    dataset: String,
    heads: Box<[Head<6, 17>; 3]>,
    standard: f64,
    costly: f64,
}

pub(super) struct Model {
    policy: Policy,
    priority: Priority,
}

const POLICY_HASH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../training/inquiry/orient/model.sha256"
));
const ORDERS: [(usize, usize); 6] = [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)];

// Undo the 32-fold weight of positive examples before pricing their gain.
fn rare(logit: f64, gain: f64) -> f64 {
    gain.clamp(0., 5.) / (1. + 32. * (-logit).exp())
}

// Skip the diagonal in row-major order: 01, 02, 10, 12, 20, 21.
fn directed(y: &[f64; 21], i: usize, j: usize) -> f64 {
    let k = 2 * i + j - usize::from(j > i);
    rare(y[9 + k], y[15 + k])
}

impl Curve {
    fn valid(&self) -> bool {
        matches!(self.scale, 80 | 95 | 110 | 125)
            && matches!(self.early, 0 | 25 | 50)
            && matches!(self.penalty, 0 | 10 | 25)
            && matches!(self.boost, 4 | 12 | 24 | 48 | 96)
    }

    fn boost(&self, mode: Mode) -> f64 {
        match mode {
            Mode::Eager => 192.,
            Mode::NoRare => 0.,
            _ => f64::from(self.boost),
        }
    }

    fn opening(&self, y: [f64; 21], prices: Prices, cash: u16, mode: Mode) -> [f64; 3] {
        from_fn(|i| {
            let direct = y[i] + 0.25 * y[3 + i]
                - f64::from(self.penalty) / 100. * (1. - y[6 + i].clamp(0., 1.));
            if matches!(mode, Mode::Single | Mode::Myopic | Mode::NoRare) {
                return direct;
            }
            // The directional target already subtracts both sticker prices.
            // Quotes constrain feasibility, without debiting projected costs.
            let mut best: f64 = 0.;
            for j in 0..3 {
                if i == j || prices[i] + prices[j] > cash {
                    continue;
                }
                let gain = match mode {
                    Mode::Symmetric => 0.5 * (directed(&y, i, j) + directed(&y, j, i)),
                    Mode::Reverse => directed(&y, j, i),
                    _ => directed(&y, i, j),
                };
                best = best.max(gain);
            }
            direct + self.boost(mode) * best
        })
    }
}

impl Priority {
    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid orient priority checksum".into());
        }
        let aux: Self = serde_json::from_slice(raw)?;
        if aux.format != "yunxi-orient-priority/1"
            || aux.domain != "synthetic"
            || aux.source != POLICY_HASH.trim()
            || aux.dataset.len() != 64
            || !aux.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !aux.heads.iter().all(Head::finite)
            || !aux.costly.is_finite()
            || !aux.standard.is_finite()
        {
            return Err("invalid orient priority model".into());
        }
        Ok(aux)
    }

    fn first(&self, logits: [f64; 6], prices: Prices, cash: u16, mode: Mode) -> Option<usize> {
        // Select among all six before checking feasibility. A runner-up
        // cannot inherit the confidence of an unaffordable winner.
        let mut best = 0;
        for k in 1..6 {
            if logits[k] > logits[best] + 1e-12 {
                best = k;
            }
        }
        let (i, j) = ORDERS[best];
        let cutoff = if prices == PRICES[0] {
            self.standard
        } else {
            self.costly
        };
        (logits[best] >= cutoff && prices[i] + prices[j] <= cash)
            .then_some(if mode == Mode::Flipped { j } else { i })
    }
}

impl Policy {
    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid orient checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        if !model.valid() {
            return Err("invalid orient model".into());
        }
        Ok(model)
    }

    fn valid(&self) -> bool {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pathway/model.sha256"
        ));
        self.format == "yunxi-orient/1"
            && self.domain == "synthetic"
            && self.source == source.trim()
            && self.dataset.len() == 64
            && self.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            && self.root.iter().all(Head::finite)
            && self.after.iter().all(Head::finite)
            && self.standard.valid()
            && self.costly.valid()
    }
}

impl Model {
    pub(super) fn alert(
        &self,
        x: &[f64; 32],
        h: &[f64; 17],
        prices: Prices,
        cash: u16,
        flip: bool,
    ) -> Option<usize> {
        let logits = opportunity::values(&self.priority.heads, x, h);
        self.priority.first(
            logits,
            prices,
            cash,
            if flip { Mode::Flipped } else { Mode::Selective },
        )
    }

    pub(super) fn follow(&self, x: &[f64; 32], h: &[f64; 17], boost: f64) -> [f64; 3] {
        let y = opportunity::values(&self.policy.after, x, h);
        from_fn(|j| y[j] + 0.25 * y[3 + j] + boost * rare(y[6 + j], y[9 + j]))
    }

    pub(super) fn load() -> Result<Self> {
        let policy = Policy::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/orient/model.json"
            )),
            POLICY_HASH,
        )?;
        let priority = Priority::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/orient/priority.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/orient/priority.sha256"
            )),
        )?;
        Ok(Self { policy, priority })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn acquire(
        &self,
        context: &Context,
        forecast: Forecast,
        prices: Prices,
        left: u32,
        cash: &mut u16,
        (base, observer, mode): (&scarcity::Model, &outlook::Model, Mode),
        mut read: impl FnMut(usize) -> u8,
    ) -> (Decision, u16) {
        let costly = prices != PRICES[0];
        let curve = if costly {
            &self.policy.costly
        } else {
            &self.policy.standard
        };
        let premium = |balance| {
            let (_, rate) = base.terms(forecast, prices, left, balance, scarcity::Mode::Adaptive);
            let early = if left >= 90 { curve.early } else { 0 };
            (u32::from(rate) * u32::from(curve.scale) / 100) as u16 + early
        };
        let opening = premium(*cash);
        let history = opportunity::history(forecast);
        let mut h = [0.; 17];
        h[..16].copy_from_slice(&regret::inputs(context, history));
        h[16] = f64::from(costly);
        let mut evidence = [None; 3];
        let mut path = vec![];
        let x = context.features(evidence);
        let forced = if matches!(mode, Mode::Selective | Mode::Flipped) {
            let logits = opportunity::values(&self.priority.heads, &x, &h);
            self.priority.first(logits, prices, *cash, mode)
        } else {
            None
        };
        let first = forced.or_else(|| {
            let y = opportunity::values(&self.policy.root, &x, &h);
            let bids = curve.opening(y, prices, *cash, mode);
            budget::best(bids, prices, opening, *cash, evidence)
        });
        if let Some(i) = first {
            *cash -= prices[i];
            // A priority match buys only the opening. Evaluate the paid prefix
            // under the same list-price rule that produced the order labels.
            let (rate, boost) = if forced.is_some() {
                (0, 12.)
            } else {
                (premium(*cash), curve.boost(mode))
            };
            let after = |value| {
                let mut prefix = [None; 3];
                prefix[i] = Some(value);
                self.follow(&context.features(prefix), &h, boost)
            };
            let locked = match mode {
                Mode::Single => Some(None),
                Mode::Blind => {
                    // Average the entire bid for each possible symbol before
                    // choosing a channel. No live observation is available here.
                    let mut mean = [0.; 3];
                    for (value, p) in observer.readings(context, &history)[i] {
                        for (sum, bid) in mean.iter_mut().zip(after(value)) {
                            *sum += p * bid;
                        }
                    }
                    mean[i] = f64::NEG_INFINITY;
                    Some(budget::best(mean, prices, rate, *cash, evidence))
                }
                _ => None,
            };
            let value = read(i);
            evidence[i] = Some(value);
            path.push(i as u8);
            let second =
                locked.unwrap_or_else(|| budget::best(after(value), prices, rate, *cash, evidence));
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
    fn rejects_wrong_source_and_unregistered_bids() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/orient/model.json"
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
        reject!(m.format, "yunxi-orient/2".into());
        reject!(m.domain, "live".into());
        reject!(m.source, "e".repeat(64));
        reject!(m.dataset, "a".repeat(63));
        reject!(m.dataset, "g".repeat(64));
        reject!(m.standard.scale, 100);
        reject!(m.costly.early, 75);
        reject!(m.standard.penalty, 5);
        reject!(m.costly.boost, 192);
    }

    fn costly() -> Curve {
        Curve {
            scale: 95,
            early: 50,
            penalty: 10,
            boost: 4,
        }
    }

    #[test]
    fn prices_only_the_best_payable_order_with_corrected_odds() {
        assert!((rare(32f64.ln(), 7.) - 2.5).abs() < 1e-12);
        assert_eq!(rare(10., -1.), 0.);
        let mut y = [0.; 21];
        y[..9].copy_from_slice(&[0.3, 0.4, 0.5, 0.4, -0.4, 0.8, -0.2, 0.25, 1.2]);
        y[9..15].fill(32f64.ln());
        y[15..].copy_from_slice(&[0.02, 0.04, 0.06, 0.08, 0.10, 0.12]);
        for (k, (i, j)) in ORDERS.into_iter().enumerate() {
            assert!((directed(&y, i, j) - (k + 1) as f64 / 100.).abs() < 1e-12);
        }
        let direct = [0.3, 0.225, 0.7];
        for (mode, cash, expected) in [
            (Full, 115, [0.38, 0.385, 0.94]),
            (Blind, 85, [0.38, 0.345, 0.9]),
            (Full, 70, [0.38, 0.225, 0.9]),
            (Full, 69, direct),
            (Symmetric, 115, [0.44, 0.425, 0.9]),
            (Reverse, 115, [0.5, 0.465, 0.86]),
            (Single, 115, direct),
            (Myopic, 115, direct),
            (NoRare, 115, direct),
            (Eager, 115, [4.14, 7.905, 12.22]),
        ] {
            let bids = costly().opening(y, PRICES[2], cash, mode);
            for (bid, target) in bids.into_iter().zip(expected) {
                assert!((bid - target).abs() < 1e-12, "{mode:?} {cash} {bids:?}");
            }
        }
    }

    fn head(n: usize) -> Value {
        json!({
            "hidden": {"weight": vec![[0.; 32]; 32], "bias": vec![0.; 32]},
            "history": vec![[0.; 17]; 32],
            "output": {"weight": vec![[0.; 32]; n], "bias": vec![0.; n]}
        })
    }

    struct Trial {
        model: Model,
        base: scarcity::Model,
        observer: outlook::Model,
        c: Context,
        f: Forecast,
    }

    impl Trial {
        fn new() -> Self {
            let mut model = Model::load().unwrap();
            model.policy.costly = costly();
            model.policy.standard = Curve {
                scale: 80,
                early: 0,
                penalty: 0,
                boost: 12,
            };
            let study = Study::load().unwrap();
            let (_, _, _, _, world) = World::hidden(53, 0, 0, true);
            Self {
                model,
                base: scarcity::Model::load().unwrap(),
                observer: outlook::Model::load().unwrap(),
                c: Incident::begin(&world, &study.controller).context(world.original()),
                f: Forecast {
                    p: [0.1, 0.7, 0.2],
                    mode: [1., 0., 0.],
                    rate: 0.8,
                    fixed: [1., 0., 0.],
                },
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
            let mut balance = cash;
            let mut path = vec![];
            let mut evidence = [None; 3];
            let (decision, rate) = self.model.acquire(
                &self.c,
                self.f,
                prices,
                left,
                &mut balance,
                (&self.base, &self.observer, mode),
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
    fn changing_direction_reverses_the_actual_purchases() {
        let mut t = Trial::new();
        let mut root = head(21);
        root["output"]["bias"][10] = json!(32f64.ln());
        root["output"]["bias"][16] = json!(0.32);
        t.model.policy.root = serde_json::from_value(json!(vec![root; 3])).unwrap();
        let mut h = head(12);
        for k in 0..3 {
            h["output"]["bias"][k] = json!(1.);
        }
        t.model.policy.after = serde_json::from_value(json!(vec![h; 3])).unwrap();
        for (mode, cash, path) in [
            (Full, 70, vec![0, 2]),
            (Full, 69, vec![]),
            (Symmetric, 70, vec![0, 2]),
            (Reverse, 70, vec![2, 0]),
            (NoRare, 70, vec![]),
            (Blind, 70, vec![0, 2]),
            (Myopic, 70, vec![]),
        ] {
            assert_eq!(t.run(mode, cash, 0, PRICES[2], 0).0, path, "{mode:?}");
        }
    }

    #[test]
    fn blind_commits_to_the_mean_of_complete_bids_before_reading() {
        let mut t = Trial::new();
        let mut root = head(21);
        root["output"]["bias"][0] = json!(0.31);
        t.model.policy.root = serde_json::from_value(json!(vec![root; 3])).unwrap();
        let readings = t.observer.readings(&t.c, &opportunity::history(t.f));
        let p = readings[0].iter().find(|(v, _)| *v == t.c.raw).unwrap().1;
        assert!(p > 1e-5 && p < 1. - 1e-5);

        // Corrected odds give p(win) = 0.75 for a matching first reading,
        // 0.25 otherwise. The blind bonus is therefore 0.10 + 0.20 * p.
        for (mode, offset, yes, no) in [
            (Full, 0., vec![0, 2], vec![0]),
            (Myopic, 0., vec![0, 2], vec![0]),
            (Blind, 0., vec![0], vec![0]),
            (Blind, 1e-6, vec![0, 2], vec![0, 2]),
            (NoRare, 0., vec![0], vec![0]),
            (Single, 0., vec![0], vec![0]),
            (Eager, 0., vec![0, 2], vec![0, 2]),
        ] {
            let mut h = head(12);
            h["hidden"]["weight"][0][11] = json!(1.);
            h["output"]["bias"][0] = json!(9.);
            h["output"]["bias"][2] = json!(0.40 - 0.20 * p + offset);
            h["output"]["bias"][8] = json!(32f64.ln() - 3f64.ln());
            h["output"]["weight"][8][0] = json!(2. * 3f64.ln() / 1f64.tanh());
            h["output"]["bias"][11] = json!(0.1);
            t.model.policy.after = serde_json::from_value(json!(vec![h; 3])).unwrap();
            assert_eq!(t.run(mode, 70, t.c.raw, PRICES[2], 0).0, yes, "{mode:?}");
            assert_eq!(t.run(mode, 70, t.c.raw ^ 1, PRICES[2], 0).0, no, "{mode:?}");
        }
    }

    #[test]
    fn reprices_the_follow_up_for_each_tariff_without_charging_the_reserve() {
        let mut t = Trial::new();
        for (mode, prices, left, rate, hurdle, quote) in [
            (Full, PRICES[2], 90, 110, 0.52, 0.83),
            (Blind, PRICES[2], 90, 110, 0.52, 0.83),
            (Full, PRICES[2], 89, 59, 0.418, 0.58),
            (Full, PRICES[0], 90, 68, 0.0672, 0.168),
        ] {
            let scale = 3. / (0.7 + f64::from(prices == PRICES[2])).tanh();
            for (offset, path) in [(0., vec![]), (1e-6, vec![0]), (2e-6, vec![0, 2])] {
                let mut root = head(21);
                root["history"][0][1] = json!(1.);
                root["history"][0][16] = json!(1.);
                root["output"]["weight"][0][0] = json!(scale * (hurdle + offset));
                t.model.policy.root =
                    serde_json::from_value(json!([head(21), root, head(21)])).unwrap();
                let mut h = head(12);
                h["history"][0][1] = json!(1.);
                h["history"][0][16] = json!(1.);
                h["output"]["weight"][5][0] = json!(4. * scale * (quote + offset - 1e-6));
                t.model.policy.after =
                    serde_json::from_value(json!([head(12), h, head(12)])).unwrap();
                assert_eq!(
                    t.run(mode, 600, t.c.raw, prices, left),
                    (path, rate),
                    "{mode:?} {left}"
                );
            }
        }
    }

    #[test]
    fn priority_requires_the_current_order_model() {
        let raw = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/orient/priority.json"
        ));
        assert!(Priority::decode(raw, "bad").is_err());
        for (field, value) in [
            ("format", "yunxi-orient/1".into()),
            ("domain", "live".into()),
            ("dataset", "f".repeat(63)),
            ("dataset", "g".repeat(64)),
            ("source", "e".repeat(64)),
        ] {
            let mut model: Value = serde_json::from_slice(raw).unwrap();
            model[field] = json!(value);
            let bytes = serde_json::to_vec(&model).unwrap();
            assert!(
                Priority::decode(&bytes, &checksum(&bytes)).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn priority_threshold_applies_to_the_global_winner_before_the_budget_test() {
        let mut p = Model::load().unwrap().priority;
        p.costly = -1.;
        p.standard = -0.5;
        for (k, (i, j)) in ORDERS.into_iter().enumerate() {
            let mut logits = [-2.; 6];
            logits[k] = -1.;
            let cash = PRICES[2][i] + PRICES[2][j];
            assert_eq!(p.first(logits, PRICES[2], cash, Selective), Some(i));
            assert_eq!(p.first(logits, PRICES[2], cash, Flipped), Some(j));
            assert_eq!(p.first(logits, PRICES[2], cash - 1, Selective), None);
            assert_eq!(p.first(logits, PRICES[0], cash, Selective), None);
        }
        let mut logits = [-1., -2., -2., -1. + 5e-13, -2., -2.];
        assert_eq!(p.first(logits, PRICES[2], 85, Selective), Some(0));
        logits[3] += 1e-10;
        // The 1+2 winner cannot be bought. The affordable 0+1 runner-up
        // must not get the override, even though it reaches the cutoff.
        assert_eq!(p.first(logits, PRICES[2], 85, Selective), None);
    }

    #[test]
    fn priority_only_forces_the_opening_and_keeps_the_original_receipt() {
        let mut t = Trial::new();
        let mut root = head(21);
        root["output"]["bias"][0] = json!(0.65);
        t.model.policy.root = serde_json::from_value(json!(vec![root; 3])).unwrap();

        let mut origin = head(6);
        origin["output"]["bias"] = json!(vec![-4.; 6]);
        let mut h = origin.clone();
        h["history"][0][1] = json!(1.);
        h["history"][0][16] = json!(1.);
        h["output"]["weight"][3][0] = json!(1.5 / 1.7f64.tanh());
        t.model.priority.heads = serde_json::from_value(json!([origin, h, origin])).unwrap();

        for (mode, i) in [(Selective, 1), (Flipped, 2)] {
            let expected = if i == 1 {
                t.c.raw
            } else {
                t.c.original[t.c.test as usize]
            };
            let matching = (expected + 4 - i) % 4;
            for (offset, path) in [(0., vec![i]), (1e-6, vec![i, 0])] {
                let mut h = head(12);
                h["hidden"]["weight"][0][13] = json!(1.);
                h["hidden"]["weight"][0][15] = json!(1.);
                h["hidden"]["weight"][1][0] = json!(1.);
                h["output"]["weight"][2][1] = json!(0.51 / 1f64.tanh());
                // After an informative receipt the third channel offers
                // 0.02 + 12 * 0.03/2 = 0.20, exactly the sticker price.
                h["output"]["bias"][0] = json!(0.02 + offset);
                h["output"]["bias"][6] = json!(32f64.ln());
                h["output"]["weight"][9][0] = json!(0.03 / 1f64.tanh());
                t.model.policy.after = serde_json::from_value(json!(vec![h; 3])).unwrap();
                t.model.priority.costly = -3.500001;
                assert_eq!(t.run(mode, 600, matching, PRICES[2], 90), (path, 110));
                assert_eq!(
                    t.run(mode, 600, matching ^ 1, PRICES[2], 90),
                    (vec![i], 110)
                );
                assert_eq!(t.run(Full, 600, matching, PRICES[2], 90), (vec![0], 110));
                assert_eq!(t.run(mode, 85, matching, PRICES[2], 90), (vec![0], 171));
                t.model.priority.costly = -3.499999;
                assert_eq!(t.run(mode, 600, matching, PRICES[2], 90), (vec![0], 110));
            }
        }
    }
}
