//! Frozen T25 scorer. All four hypotheses share weights, including the output head.
use super::policy::{Experience, WINDOW};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::array::from_fn;
use yunxi_lab::study::adaptation::Signal;

#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "[[f64; I]; O]: Deserialize<'de>, [f64; O]: Deserialize<'de>")
)]
pub(super) struct Linear<const I: usize, const O: usize> {
    weight: [[f64; I]; O],
    bias: [f64; O],
}

fn dot<const N: usize>(x: &[f64; N], y: &[f64; N]) -> f64 {
    x.iter().zip(y).map(|(a, b)| a * b).sum()
}

impl<const I: usize, const O: usize> Linear<I, O> {
    pub(super) fn eval(&self, x: &[f64; I]) -> [f64; O] {
        from_fn(|i| dot(&self.weight[i], x) + self.bias[i])
    }
    pub(super) fn finite(&self) -> bool {
        self.weight
            .iter()
            .flatten()
            .chain(&self.bias)
            .all(|v| v.is_finite())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    format: String,
    domain: String,
    dataset: String,
    seed: u32,
    temperature: f64,
    query: Linear<4, 8>,
    key: Linear<9, 8>,
    value: Linear<9, 8>,
    hidden: Linear<12, 12>,
    delta: Linear<12, 1>,
}

fn normalize(values: &mut [f64]) {
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    for v in values.iter_mut() {
        *v = (*v - max).exp();
    }
    let sum = values.iter().sum::<f64>();
    for v in values {
        *v /= sum;
    }
}

impl Model {
    pub(super) fn load() -> super::Result<Self> {
        Self::decode(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/adapt/v1/model.json"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../training/adapt/v1/model.sha256"
            )),
        )
    }

    fn decode(bytes: &[u8], checksum: &str) -> super::Result<Self> {
        if Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            != checksum.trim()
        {
            return Err("invalid adapt checksum".into());
        }
        let m: Self = serde_json::from_slice(bytes)?;
        if m.format != "yunxi-adapt/1"
            || m.domain != "synthetic"
            || m.dataset.len() != 64
            || !m.dataset.bytes().all(|c| c.is_ascii_hexdigit())
            || !(0.65..=1.5).contains(&m.temperature)
            || !m.query.finite()
            || !m.key.finite()
            || !m.value.finite()
            || !m.hidden.finite()
            || !m.delta.finite()
        {
            return Err("invalid adapt weights".into());
        }
        Ok(m)
    }

    pub(super) fn seed(&self) -> u32 {
        self.seed
    }

    pub(super) fn estimate(
        &self,
        prior: [f64; 4],
        now: Signal,
        history: &[Experience],
        lag: usize,
    ) -> [f64; 4] {
        if history.is_empty() {
            return prior;
        }
        assert!(history.len() + lag <= WINDOW);
        let mut logits = from_fn(|lamp| {
            let p = prior[lamp];
            let lamp = lamp as u8;
            let q = [p, f64::from(now.value == lamp), now.quality, p.ln() / 8.];
            let query = self.query.eval(&q);
            let mut scores = [0.; WINDOW];
            let mut values = [[0.; 8]; WINDOW];
            for (i, e) in history.iter().rev().enumerate() {
                let x = [
                    f64::from(e.signal.value == lamp),
                    e.signal.quality,
                    f64::from(e.outcome.relay == lamp),
                    f64::from(e.outcome.passed),
                    f64::from(e.sense.is_some()),
                    f64::from(e.sense == Some(lamp)),
                    (i + 1 + lag) as f64 / WINDOW as f64,
                    f64::from(e.signal.value == e.outcome.relay),
                    f64::from(e.signal.value == now.value),
                ];
                scores[i] = dot(&query, &self.key.eval(&x)) / 8_f64.sqrt();
                values[i] = self.value.eval(&x).map(f64::tanh);
            }
            normalize(&mut scores[..history.len()]);
            let mut merged = [0.; 12];
            merged[..4].copy_from_slice(&q);
            for (s, v) in scores.iter().zip(values).take(history.len()) {
                for (x, y) in merged[4..].iter_mut().zip(v) {
                    *x += s * y;
                }
            }
            let delta = self.delta.eval(&self.hidden.eval(&merged).map(f64::tanh))[0];
            (p.ln() + delta) / self.temperature
        });
        normalize(&mut logits);
        logits
    }
}

#[cfg(test)]
mod tests;
