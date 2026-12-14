//! Fixed, CPU-only evaluator for the three synthetic study heads. The caller
//! supplies a trusted digest and clock. No paths or executable graph operators.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use yunxi_lab::study::{EDGES, Task, VERSION};

type Result<T> = std::result::Result<T, &'static str>;

pub(crate) struct Models([Model; 3]);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    format: String,
    schema: String,
    dataset_sha256: String,
    expires: u64,
    domain: String,
    fallback: String,
    edges_ms: [u32; 8],
    models: [Model; 3],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Model {
    task: Task,
    version: String,
    features: Vec<String>,
    mean: Vec<f64>,
    scale: Vec<f64>,
    min: Vec<f64>,
    max: Vec<f64>,
    log1p: Vec<usize>,
    layers: [Layer; 3],
    temperature: f64,
    offset: f64,
    golden: Vec<Golden>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Layer {
    weight: Vec<Vec<f64>>,
    bias: Vec<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Golden {
    x: Vec<f64>,
    y: Vec<f64>,
}

fn sha256(raw: &[u8]) -> String {
    Sha256::digest(raw)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Models {
    pub(crate) fn load(raw: &[u8], expected_sha256: &str, today: u64) -> Result<Self> {
        if raw.len() > 4 << 20 || sha256(raw) != expected_sha256 {
            return Err("invalid model size or digest");
        }
        let bundle: Bundle = serde_json::from_slice(raw).map_err(|_| "invalid model JSON")?;
        if bundle.format != "yunxi-dense/1"
            || bundle.schema != VERSION
            || bundle.edges_ms != EDGES
            || bundle.domain != "synthetic"
            || bundle.fallback != "rule"
            || today >= bundle.expires
            || bundle.dataset_sha256.len() != 64
            || !bundle
                .dataset_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("unsupported or expired study bundle");
        }
        for (task, model) in Task::ALL.into_iter().zip(&bundle.models) {
            model.validate(task)?;
        }
        Ok(Self(bundle.models))
    }

    pub(crate) fn version(&self, task: Task) -> &str {
        &self.0[task as usize].version
    }

    pub(crate) fn in_domain(&self, task: Task, x: &[f64]) -> bool {
        let m = &self.0[task as usize];
        m.valid_input(x)
            && x.iter()
                .enumerate()
                .all(|(i, &v)| v >= m.min[i] - 1e-6 && v <= m.max[i] + 1e-6)
    }

    /// Also evaluate shifted worlds for parity checks. Only the host can
    /// decide whether to use a prediction after an independent domain check.
    pub(crate) fn predict(&self, task: Task, x: &[f64]) -> Result<Vec<f64>> {
        self.0[task as usize].predict(x)
    }
}

fn finite(values: &[f64]) -> bool {
    values.iter().all(|x| x.is_finite())
}

fn binary(value: f64) -> bool {
    value == 0.0 || value == 1.0
}

impl Model {
    fn validate(&self, task: Task) -> Result<()> {
        let seed = self.version.strip_prefix(&format!("{task:?}-v1-"));
        if self.task != task
            || self.features != task.features()
            || !seed
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok())
            || !self.temperature.is_finite()
            || self.temperature <= 0.
            || !self.offset.is_finite()
            || (task == Task::T27 && self.temperature != 1.)
            || (task != Task::T27 && self.offset != 0.)
        {
            return Err("unsupported task, version, features or calibration");
        }
        let (width, out) = match task {
            Task::T02 => (64, 24),
            Task::T21 => (48, 4),
            Task::T27 => (16, 1),
        };
        let numeric = if task == Task::T27 { width } else { width / 2 };
        if self.features.len() != width
            || [&self.mean, &self.scale, &self.min, &self.max]
                .iter()
                .any(|v| v.len() != width || !finite(v))
            || (0..width).any(|i| self.scale[i] <= 0. || self.max[i] < self.min[i])
            || (numeric..width).any(|i| {
                self.mean[i] != 0.
                    || self.scale[i] != 1.
                    || !binary(self.min[i])
                    || !binary(self.max[i])
            })
            || self
                .log1p
                .iter()
                .enumerate()
                .any(|(j, &i)| i >= numeric || self.min[i] <= -1. || self.log1p[..j].contains(&i))
        {
            return Err("invalid feature transform");
        }
        for (layer, (input, output)) in self.layers.iter().zip([(width, 32), (32, 16), (16, out)]) {
            if layer.bias.len() != output
                || !finite(&layer.bias)
                || layer.weight.len() != output
                || layer
                    .weight
                    .iter()
                    .any(|row| row.len() != input || !finite(row))
            {
                return Err("invalid dense layer");
            }
        }
        if self.golden.is_empty() {
            return Err("no parity examples");
        }
        for g in &self.golden {
            let predicted = self.predict(&g.x)?;
            if g.y.len() != out
                || !finite(&g.y)
                || predicted
                    .iter()
                    .zip(&g.y)
                    .any(|(a, b)| (a - b).abs() > 1e-7)
            {
                return Err("model parity mismatch");
            }
        }
        Ok(())
    }

    fn valid_input(&self, x: &[f64]) -> bool {
        let n = x.len() / 2;
        x.len() == self.features.len()
            && finite(x)
            && (self.task == Task::T27
                || x[..n]
                    .iter()
                    .zip(&x[n..])
                    .all(|(&v, &m)| binary(m) && (m == 1. || v == 0.)))
    }

    fn predict(&self, x: &[f64]) -> Result<Vec<f64>> {
        if !self.valid_input(x) {
            return Err("invalid inputs or mask");
        }
        let mut y = x.to_vec();
        for &i in &self.log1p {
            y[i] = y[i].min(self.max[i]).ln_1p();
        }
        let half = x.len() / 2;
        for (i, value) in y.iter_mut().enumerate() {
            *value = if self.task != Task::T27 && i < half && x[i + half] == 0. {
                0.
            } else {
                (*value - self.mean[i]) / self.scale[i]
            };
        }
        if !finite(&y) {
            return Err("invalid scaled inputs");
        }
        for (k, layer) in self.layers.iter().enumerate() {
            y = layer
                .weight
                .iter()
                .zip(&layer.bias)
                .map(|(w, b)| b + w.iter().zip(&y).map(|(a, b)| a * b).sum::<f64>())
                .collect();
            if !finite(&y) {
                return Err("non-finite activation");
            }
            if k < 2 {
                for v in &mut y {
                    *v = v.max(0.);
                }
            }
        }
        let logits = if self.task == Task::T02 { y.len() } else { 1 };
        for value in &mut y[..logits] {
            *value /= self.temperature;
            if !value.is_finite() {
                return Err("non-finite scaled logit");
            }
        }
        match self.task {
            Task::T02 => {
                for logits in y.chunks_exact_mut(3) {
                    let max = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    for v in logits.iter_mut() {
                        *v = (*v - max).exp();
                    }
                    let total = logits.iter().sum::<f64>();
                    for v in logits {
                        *v /= total;
                    }
                }
            }
            Task::T21 => {
                // Match torch.nn.functional.softplus with its default threshold.
                let softplus = |z: f64| if z > 20. { z } else { z.exp().ln_1p() };
                let p = y[0];
                let e = (-p.abs()).exp();
                y[0] = if p >= 0. { 1. / (1. + e) } else { e / (1. + e) };
                let p50 = softplus(y[1]);
                y[1] = 10. * p50;
                y[2] = 10. * (p50 + softplus(y[2]));
                y[3] = 5. * softplus(y[3]);
            }
            Task::T27 => y[0] += self.offset,
        }
        if !finite(&y) {
            return Err("non-finite model output");
        }
        Ok(y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const RAW: &[u8] = include_bytes!("../../../training/study/v1/models.json");

    #[test]
    fn all_heads_reproduce_exported_calibration_rows() {
        let models = Models::load(RAW, &sha256(RAW), 0).unwrap();
        for (task, m) in Task::ALL.into_iter().zip(&models.0) {
            assert_eq!(models.version(task), m.version);
            for g in &m.golden {
                let y = models.predict(task, &g.x).unwrap();
                assert_eq!(y.len(), g.y.len());
                assert!(y.iter().zip(&g.y).all(|(a, b)| (a - b).abs() <= 1e-7));
            }
        }
    }

    #[test]
    fn rejects_expired_mismatched_or_corrupt_bundles() {
        let bundle: Value = serde_json::from_slice(RAW).unwrap();
        let expires = bundle["expires"].as_u64().unwrap();
        assert!(Models::load(RAW, &"0".repeat(64), 0).is_err());
        assert!(Models::load(RAW, &sha256(RAW), expires).is_err());
        for (path, wrong) in [
            ("/domain", json!("live")),
            ("/schema", json!("yunxi-study/2")),
            ("/dataset_sha256", json!("A".repeat(64))),
            ("/models/0/version", json!("T02-v2-17")),
            ("/models/1/features/0", json!("outcome")),
            ("/models/1/layers/0/weight/0", json!([0.])),
            ("/models/0/mean/32", json!(1.)),
            ("/models/0/log1p", json!([32])),
            ("/models/2/scale/0", json!(0.)),
            ("/models/2/golden/0/y/0", json!(999.)),
        ] {
            let mut changed = bundle.clone();
            *changed.pointer_mut(path).unwrap() = wrong;
            let bytes = serde_json::to_vec(&changed).unwrap();
            assert!(Models::load(&bytes, &sha256(&bytes), 0).is_err(), "{path}");
        }
    }

    #[test]
    fn invalid_masks_and_nonfinite_inputs_fail_closed() {
        let bundle: Bundle = serde_json::from_slice(RAW).unwrap();
        let models = Models(bundle.models);
        for task in [Task::T02, Task::T21] {
            let mut x = vec![0.; task.features().len()];
            let half = x.len() / 2;
            for (raw, mask) in [(0., 0.5), (1., 0.), (f64::NAN, 1.), (f64::INFINITY, 1.)] {
                x[0] = raw;
                x[half] = mask;
                assert!(!models.in_domain(task, &x));
                assert_eq!(models.predict(task, &x), Err("invalid inputs or mask"));
            }
            assert!(models.predict(task, &[]).is_err());
        }
    }

    #[test]
    fn clipping_for_parity_does_not_hide_raw_domain_shift() {
        let bundle: Bundle = serde_json::from_slice(RAW).unwrap();
        let models = Models(bundle.models);
        let mut x = models.0[0].max.clone();
        let expected = models.predict(Task::T02, &x).unwrap();
        x[5] += 0.5e-6; // text_chars
        assert!(models.in_domain(Task::T02, &x));
        x[5] += 100.;
        assert!(!models.in_domain(Task::T02, &x));
        assert_eq!(models.predict(Task::T02, &x).unwrap(), expected);
    }
}
