// SPDX-License-Identifier: GPL-3.0-only
//! Estimate whether changing the incumbent class is worth the risk of losing it.
use super::super::super::super::network::{Head, checksum};
use super::{Result, gate};
use serde::{Deserialize, Serialize};

type Triple = [f64; 3];

#[derive(Clone, Copy, Serialize)]
pub(super) struct Forecast {
    pub(super) p: Triple,
    pub(super) advantage: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    source: String,
    net: Box<Head<1>>,
    threshold: f64,
}

// Describe the incumbent, the alternative and the remaining class in that
// order. The mode triple, temperature and rate do not refer to class IDs.
fn aligned(mut x: [f64; 32], incumbent: usize, candidate: Triple) -> [f64; 32] {
    let proposed = gate::argmax(candidate);
    let second = if proposed == incumbent {
        (incumbent + 1) % 3
    } else {
        proposed
    };
    let order = [incumbent, second, 3 - incumbent - second];
    x[3..6].copy_from_slice(&candidate);
    for start in [0, 3, 6, 9, 17, 20, 23, 26, 29] {
        let ranked = order.map(|i| x[start + i]);
        x[start..start + 3].copy_from_slice(&ranked);
    }
    x
}

impl Model {
    pub(super) fn load() -> Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/pivot/review.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/inquiry/pivot/review.sha256"
            )),
        )
    }

    fn decode(raw: &[u8], digest: &str) -> Result<Self> {
        if checksum(raw) != digest.trim() {
            return Err("invalid review checksum".into());
        }
        let model: Self = serde_json::from_slice(raw)?;
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pivot/model.sha256"
        ));
        if model.format != "yunxi-pivot-review/1"
            || model.domain != "synthetic"
            || model.source != source.trim()
            || model.dataset.len() != 64
            || !model.dataset.bytes().all(|b| b.is_ascii_hexdigit())
            || !model.net.finite()
            || !(-4..=4).any(|i| model.threshold == f64::from(i) / 20.)
        {
            return Err("invalid review model".into());
        }
        Ok(model)
    }

    pub(super) fn predict(&self, x: &[f64; 32], incumbent: Triple, candidate: Triple) -> Forecast {
        let current = gate::argmax(incumbent);
        let [advantage] = self.net.eval(&aligned(*x, current, candidate));
        let change = current != gate::argmax(candidate) && advantage >= self.threshold;
        Forecast {
            p: if change { candidate } else { incumbent },
            advantage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture() -> Value {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../training/inquiry/pivot/model.sha256"
        ));
        let mut hidden = [[0.; 32]; 32];
        hidden[3][31] = 1.;
        let mut output = [0.; 32];
        output[3] = 0.25;
        json!({
            "format": "yunxi-pivot-review/1", "domain": "synthetic",
            "dataset": "ab".repeat(32), "source": source.trim(), "threshold": 0.15,
            "net": {
                "hidden": {"weight": hidden, "bias": vec![0.; 32]},
                "output": {"weight": [output], "bias": [0.15]}
            }
        })
    }

    fn decode(value: &Value) -> Result<Model> {
        let raw = serde_json::to_vec(value)?;
        Model::decode(&raw, &checksum(&raw))
    }

    #[test]
    fn checks_parent_and_signed_review_boundary() {
        let m = fixture();
        assert!(Model::decode(&serde_json::to_vec(&m).unwrap(), "wrong").is_err());
        for (key, bad) in [
            ("/format", json!("yunxi-pivot-review/2")),
            ("/domain", json!("live")),
            ("/source", json!("b".repeat(64))),
            ("/dataset", json!("b".repeat(63))),
            ("/dataset", json!("z".repeat(64))),
            ("/threshold", json!(-0.25)),
            ("/threshold", json!(0.02)),
            ("/threshold", json!(0.25)),
            ("/net/output/bias", json!([0., 0.])),
            ("/net/hidden/weight/0", json!([])),
        ] {
            let mut invalid = m.clone();
            *invalid.pointer_mut(key).unwrap() = bad;
            assert!(decode(&invalid).is_err(), "{key}");
        }
        for threshold in [-0.2, 0., 0.2] {
            let mut valid = m.clone();
            valid["threshold"] = json!(threshold);
            decode(&valid).unwrap();
        }
    }

    #[test]
    fn aligns_all_regime_channels_but_leaves_change_mode_and_scalars_in_place() {
        let x = std::array::from_fn(|i| i as f64);
        let proposed = [0.12, 0.7, 0.18];
        let ranked = aligned(x, 2, proposed);
        assert_eq!(
            ranked,
            [
                2., 1., 0., 0.18, 0.7, 0.12, 8., 7., 6., 11., 10., 9., 12., 13., 14., 15., 16.,
                19., 18., 17., 22., 21., 20., 25., 24., 23., 28., 27., 26., 31., 30., 29.,
            ]
        );
        let same = aligned(x, 1, proposed);
        assert_eq!(&same[..6], &[1., 2., 0., 0.7, 0.18, 0.12]);
        assert_eq!(&same[29..], &[30., 31., 29.]);
    }

    #[test]
    fn adopts_only_disagreements_at_or_above_the_threshold() {
        let m = decode(&fixture()).unwrap();
        let incumbent = [0.6, 0.3, 0.1];
        let candidate = [0.2, 0.7, 0.1];
        let mut x = [0.; 32];
        x[..3].copy_from_slice(&incumbent);
        let tie = m.predict(&x, incumbent, candidate);
        assert_eq!(tie.advantage, 0.15);
        assert_eq!(tie.p, candidate);
        x[31] = -0.1;
        assert_eq!(m.predict(&x, incumbent, candidate).p, incumbent);
        x[31] = -1.;
        let negative = m.predict(&x, incumbent, candidate);
        assert!(negative.advantage < 0.);
        assert_eq!(negative.p, incumbent);
        x[31] = 1.;
        let high = m.predict(&x, incumbent, candidate);
        assert!((high.advantage - (0.15 + 0.25 * 1_f64.tanh())).abs() < 1e-12);
        assert_eq!(high.p, candidate);
        let same_class = m.predict(&x, incumbent, [0.45, 0.45, 0.1]);
        assert_eq!(same_class.p, incumbent);
        assert_eq!(same_class.advantage, high.advantage);
        // When class two leads and class one challenges, class zero is unused.
        let third = [0.1, 0.3, 0.6];
        x[..3].copy_from_slice(&third);
        x[29] = -1.;
        let permuted = m.predict(&x, third, candidate);
        assert_eq!(permuted.advantage, negative.advantage);
        assert_eq!(permuted.p, third);
    }
}
