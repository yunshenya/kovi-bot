//! Offline parity check only. One FIFO stream per synthetic world, no decisions.
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use std::array::from_fn;
use yunxi_lab::study::{EDGES, Task, VERSION};

const MODEL: &[u8] = include_bytes!("../../../training/study/attention/model.json");
const DIGEST: &str = include_str!("../../../training/study/attention/model.sha256");

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Cache = Vec<([f64; 16], [f64; 16])>;

// Serde implements arrays only through length 32. Check even the 64-wide
// projection and 48 QKV rows when decoding, before the first dot product.
fn array<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(
    d: D,
) -> std::result::Result<[T; N], D::Error> {
    Vec::<T>::deserialize(d)?
        .try_into()
        .map_err(|_| serde::de::Error::custom("wrong array length"))
}

#[derive(Deserialize)]
struct Row<const N: usize>(#[serde(deserialize_with = "array")] [f64; N]);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Linear<const I: usize, const O: usize> {
    #[serde(deserialize_with = "array")]
    weight: [Row<I>; O],
    bias: Row<O>,
}

fn dot(x: &[f64], w: &[f64]) -> f64 {
    x.iter().zip(w).map(|(x, w)| x * w).sum()
}

impl<const I: usize, const O: usize> Linear<I, O> {
    fn apply(&self, x: &[f64; I]) -> [f64; O] {
        from_fn(|i| dot(x, &self.weight[i].0) + self.bias.0[i])
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Norm {
    weight: [f64; 16],
    bias: [f64; 16],
}

impl Norm {
    fn residual(&self, x: [f64; 16], mut update: [f64; 16]) -> [f64; 16] {
        for (v, skip) in update.iter_mut().zip(x) {
            *v += skip;
        }
        let mean = update.iter().sum::<f64>() / 16.;
        let variance = update.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / 16.;
        let scale = (variance + 1e-5).sqrt();
        from_fn(|i| (update[i] - mean) / scale * self.weight[i] + self.bias[i])
    }
}

fn softmax(z: &mut [f64]) {
    let max = z.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    for v in z.iter_mut() {
        *v = (*v - max).exp();
    }
    let sum = z.iter().sum::<f64>();
    for v in z {
        *v /= sum;
    }
}

fn attention(cache: &mut Cache, qkv: [f64; 48]) -> Result<[f64; 16]> {
    cache.push((qkv[16..32].try_into()?, qkv[32..].try_into()?));
    let mut context = [0.; 16];
    for start in [0, 8] {
        let head = start..start + 8;
        let mut scores: Vec<_> = cache
            .iter()
            .map(|(k, _)| dot(&qkv[head.clone()], &k[head.clone()]) / 8_f64.sqrt())
            .collect();
        softmax(&mut scores);
        for (score, (_, v)) in scores.iter().zip(cache.iter()) {
            for i in head.clone() {
                context[i] += score * v[i];
            }
        }
    }
    Ok(context)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Layers {
    project: Linear<64, 16>,
    qkv: Linear<16, 48>,
    mix: Linear<16, 16>,
    norm1: Norm,
    up: Linear<16, 32>,
    down: Linear<32, 16>,
    norm2: Norm,
    out: Linear<16, 24>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Golden {
    x: [Row<64>; 4],
    y: [[f64; 24]; 4],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Model {
    format: String,
    domain: String,
    schema: String,
    task: Task,
    seed: u64,
    dataset_sha256: String,
    temperature: f64,
    edges_ms: [u32; 8],
    features: Vec<String>,
    mean: Row<64>,
    scale: Row<64>,
    max: Row<64>,
    log1p: Vec<usize>,
    layers: Layers,
    golden: Golden,
}

impl Model {
    fn load() -> Result<Self> {
        let digest: String = Sha256::digest(MODEL)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if digest != DIGEST.trim() {
            return Err("invalid attention checksum".into());
        }
        // serde_json rejects NaN, infinity and overflowing f64 literals.
        let m: Self = serde_json::from_slice(MODEL)?;
        if m.format != "yunxi-attention/1"
            || m.schema != VERSION
            || m.domain != "synthetic"
            || m.task != Task::T02
            || m.edges_ms != EDGES
            || m.features != Task::T02.features()
            || m.dataset_sha256.len() != 64
            || !m
                .dataset_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || m.temperature <= 0.
            || m.scale.0.iter().any(|s| *s <= 0.)
            || m.mean.0[32..] != [0.; 32]
            || m.scale.0[32..] != [1.; 32]
            || m.log1p
                .iter()
                .enumerate()
                .any(|(j, &i)| i >= 32 || m.max.0[i] < 0. || m.log1p[..j].contains(&i))
        {
            return Err("invalid synthetic attention metadata".into());
        }
        let mut cache = Cache::new();
        for (x, y) in m.golden.x.iter().zip(m.golden.y) {
            if m.step(&mut cache, &x.0)?
                .iter()
                .zip(y)
                .any(|(p, t)| (p - t).abs() > 1e-7)
            {
                return Err(format!("attention parity mismatch at seed {}", m.seed).into());
            }
        }
        Ok(m)
    }

    fn step(&self, cache: &mut Cache, raw: &[f64]) -> Result<[f64; 24]> {
        let mut x: [f64; 64] = raw.try_into()?;
        if !x.iter().all(|v| v.is_finite())
            || (0..32).any(|i| x[i + 32] != 1. && (x[i + 32] != 0. || x[i] != 0.))
        {
            return Err("invalid inputs or masks".into());
        }
        for &i in &self.log1p {
            x[i] = x[i].min(self.max.0[i]).ln_1p();
        }
        for i in 0..32 {
            x[i] = (x[i] - self.mean.0[i]) / self.scale.0[i] * x[i + 32];
        }
        let l = &self.layers;
        let mut token = l.project.apply(&x);
        for (i, pair) in token.chunks_exact_mut(2).enumerate() {
            let angle = cache.len() as f64 / 10000_f64.powf(i as f64 / 8.);
            pair[0] += angle.sin();
            pair[1] += angle.cos();
        }
        let context = attention(cache, l.qkv.apply(&token))?;
        let h = l.norm1.residual(token, l.mix.apply(&context));
        let ff = l.up.apply(&h).map(|v| v.max(0.));
        let mut y = l.out.apply(&l.norm2.residual(h, l.down.apply(&ff)));
        for bin in y.chunks_exact_mut(3) {
            for v in bin.iter_mut() {
                *v /= self.temperature;
            }
            softmax(bin);
        }
        if !y.iter().all(|p| p.is_finite()) {
            return Err("non-finite attention output".into());
        }
        Ok(y)
    }
}

fn main() -> Result<()> {
    let seed = std::env::args()
        .nth(1)
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(42);
    let model = Model::load()?;
    for group in Task::T02.groups(seed, 120, true) {
        let mut cache = Cache::new();
        let mut y = [[0.; 24]; 24];
        if group.samples.len() != y.len() {
            return Err("wrong world length".into());
        }
        for (sample, row) in group.samples.iter().zip(&mut y) {
            *row = model.step(&mut cache, &sample.x)?;
        }
        println!(
            "{}",
            serde_json::json!({"group":group.group, "split":group.split, "y":y})
        );
    }
    Ok(())
}

#[test]
fn frozen_prefix_reproduces_four_attention_steps() {
    Model::load().unwrap();
}
