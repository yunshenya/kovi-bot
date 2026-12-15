//! Fixed synthetic recall model. Evidence IDs and decision gates stay with the caller.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::array::from_fn;
use yunxi_lab::study::recall::{Reading, Snapshot};

#[derive(Serialize)]
pub(super) struct Trace {
    pub(super) state: [f64; 4],
    pub(super) relay: [f64; 4],
    pub(super) action: [f64; 4],
    pub(super) state_weights: Vec<f64>,
    pub(super) episode_weights: Vec<f64>,
    pub(super) link_weights: Vec<f64>,
}

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "[[f64; I]; O]: Deserialize<'de>, [f64; O]: Deserialize<'de>")
)]
struct Linear<const I: usize, const O: usize> {
    weight: [[f64; I]; O],
    bias: [f64; O],
}

fn dot<const N: usize>(x: &[f64; N], y: &[f64; N]) -> f64 {
    x.iter().zip(y).map(|(a, b)| a * b).sum()
}

impl<const I: usize, const O: usize> Linear<I, O> {
    fn apply(&self, x: &[f64; I]) -> [f64; O] {
        from_fn(|i| dot(x, &self.weight[i]) + self.bias[i])
    }

    fn finite(&self) -> bool {
        self.weight
            .iter()
            .flatten()
            .chain(&self.bias)
            .all(|x| x.is_finite())
    }
}

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Linear<Q, 16>: Deserialize<'de>, Linear<K, 24>: Deserialize<'de>")
)]
struct Attention<const Q: usize, const K: usize> {
    query: Linear<Q, 16>,
    hidden: Linear<K, 24>,
    key: Linear<24, 16>,
}

impl<const Q: usize, const K: usize> Attention<Q, K> {
    fn finite(&self) -> bool {
        self.query.finite() && self.hidden.finite() && self.key.finite()
    }

    fn read(
        &self,
        input: [f64; Q],
        rows: &[Reading],
        features: impl Fn(&Reading) -> [f64; K],
    ) -> ([f64; 4], Vec<f64>) {
        if rows.is_empty() {
            return ([0.; 4], Vec::new());
        }
        let q = self.query.apply(&input);
        let mut weights: Vec<_> = rows
            .iter()
            .map(|r| {
                let hidden = self.hidden.apply(&features(r)).map(f64::tanh);
                dot(&q, &self.key.apply(&hidden)) / 4.
            })
            .collect();
        let max = weights.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        for w in &mut weights {
            *w = (*w - max).exp();
        }
        let sum = weights.iter().sum::<f64>();
        let mut values = [0.; 4];
        for (row, w) in rows.iter().zip(&mut weights) {
            // Sum mass before division: unanimous evidence gives exactly 1.0.
            values[usize::from(row.value)] += *w;
            *w /= sum;
        }
        (values.map(|mass| mass / sum), weights)
    }
}

fn one_hot(symbol: u8) -> [f64; 4] {
    from_fn(|i| f64::from(usize::from(symbol) == i))
}

fn signal(r: &Reading) -> [f64; 6] {
    let [a, b, c, d] = one_hot(r.value);
    [a, b, c, d, r.quality, f64::from(r.age) / 7.]
}

fn link(r: &Reading) -> [f64; 6] {
    let [a, b, c, d] = one_hot(r.key);
    [a, b, c, d, r.quality, f64::from(r.age).ln_1p() / 8.]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset_sha256: String,
    #[serde(rename = "seed")]
    _seed: u64,
    state: Attention<6, 6>,
    episode: Attention<8, 10>,
    link: Attention<4, 6>,
}

fn sha256(raw: &[u8]) -> String {
    Sha256::digest(raw)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Model {
    pub(super) fn load() -> Result<Self, Box<dyn std::error::Error>> {
        Self::decode(
            include_bytes!("../../../../training/recall/v1/model.json"),
            include_str!("../../../../training/recall/v1/model.sha256"),
        )
    }

    pub(super) fn initial() -> Result<Self, Box<dyn std::error::Error>> {
        Self::decode(
            include_bytes!("../../../../training/recall/v1/initial.json"),
            include_str!("../../../../training/recall/v1/initial.sha256"),
        )
    }

    fn decode(raw: &[u8], expected: &str) -> Result<Self, Box<dyn std::error::Error>> {
        if sha256(raw) != expected.trim() {
            return Err("invalid recall model checksum".into());
        }
        let m: Self = serde_json::from_slice(raw)?;
        if m.format != "yunxi-recall/1"
            || m.domain != "synthetic"
            || m.dataset_sha256.len() != 64
            || !m
                .dataset_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || !m.state.finite()
            || !m.episode.finite()
            || !m.link.finite()
        {
            return Err("invalid synthetic recall model".into());
        }
        Ok(m)
    }

    pub(super) fn infer(&self, s: &Snapshot) -> Trace {
        let (state, state_weights) = self.state.read(signal(&s.signals[7]), &s.signals, signal);
        let mut query = [0.; 8];
        query[..4].copy_from_slice(&state);
        query[4..].copy_from_slice(&one_hot(s.task));
        let (relay, episode_weights) = self.episode.read(query, &s.episodes, |r| {
            let mut x = [0.; 10];
            x[..4].copy_from_slice(&one_hot(r.context));
            x[4..].copy_from_slice(&link(r));
            x
        });
        let (action, link_weights) = self.link.read(relay, &s.links, link);
        Trace {
            state,
            relay,
            action,
            state_weights,
            episode_weights,
            link_weights,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot {
            task: 0,
            signals: [Reading {
                root: 1,
                context: 0,
                key: 1,
                value: 2,
                quality: 0.8,
                age: 0,
            }; 8],
            episodes: Vec::new(),
            links: Vec::new(),
        }
    }

    #[test]
    fn rejects_mixed_artifacts_and_wrong_shapes() {
        let raw = include_bytes!("../../../../training/recall/v1/model.json");
        let other = include_str!("../../../../training/recall/v1/initial.sha256");
        assert!(Model::decode(raw, other).is_err());
        for (path, bad) in [
            ("/domain", serde_json::json!("live")),
            ("/format", serde_json::json!("yunxi-recall/2")),
            ("/episode/hidden/weight/0", serde_json::json!([0.])),
        ] {
            let mut changed: serde_json::Value = serde_json::from_slice(raw).unwrap();
            *changed.pointer_mut(path).unwrap() = bad;
            let bytes = serde_json::to_vec(&changed).unwrap();
            assert!(Model::decode(&bytes, &sha256(&bytes)).is_err(), "{path}");
        }
    }

    #[test]
    fn empty_memories_contribute_neither_votes_nor_padding() {
        let trace = Model::load().unwrap().infer(&snapshot());
        assert_eq!(trace.state, [0., 0., 1., 0.]);
        assert!(trace.episode_weights.is_empty() && trace.link_weights.is_empty());
        assert_eq!(trace.relay, [0.; 4]);
        assert_eq!(trace.action, [0.; 4]);
    }

    #[test]
    fn relay_queries_keys_but_only_values_receive_votes() {
        // One live axis gives a closed-form score for each key.
        fn pick<const I: usize, const O: usize>(index: usize) -> Linear<I, O> {
            let mut weight = [[0.; I]; O];
            weight[0][index] = 1.;
            Linear {
                weight,
                bias: [0.; O],
            }
        }
        let mut model = Model::initial().unwrap();
        model.link.query = pick(2);
        model.link.hidden = pick(1);
        model.link.key = pick(0);
        let mut s = snapshot();
        let r = s.signals[0];
        s.episodes.push(r);
        s.links.push(Reading { value: 3, ..r });
        s.links.push(Reading {
            key: 0,
            value: 1,
            ..r
        });
        let trace = model.infer(&s);
        let p = 1. / (1. + (-1_f64.tanh() / 4.).exp());
        assert!((trace.link_weights[0] - p).abs() < 1e-12);
        assert!((trace.action[3] - p).abs() < 1e-12);
        assert!((trace.action[1] - (1. - p)).abs() < 1e-12);
    }
}
