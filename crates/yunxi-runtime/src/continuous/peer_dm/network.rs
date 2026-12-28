// SPDX-License-Identifier: GPL-3.0-only
//! 层次化私聊 Transformer。字符序列和消息序列都采用四头因果自注意力。
//! 训练与导出见 training/peer_turn/train.py，运行时只读取随程序编译的冻结权重。
use super::super::attention_core::{ATTN_D_FF, ATTN_D_MODEL as D, TransformerEncoderBlock};
use super::super::scheduler::FRAGMENT_WAIT_MS;
use safetensors::{Dtype, SafeTensors};
use std::sync::OnceLock;

const CHARS: usize = 32;
const META: usize = 11;
const WEIGHTS: &[u8] = include_bytes!("policy.safetensors");

type Hidden = [f64; D];

#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct Turn<'a> {
    pub text: &'a str,
    pub me: bool,
    pub unread: bool,
    #[cfg_attr(test, serde(rename = "gap"))]
    pub gap_ms: i64,
    pub has_media: bool,
}

pub(super) struct Network([Member; 3]);

struct Member {
    vocab: Vec<char>,
    embedding: Vec<f64>,
    letters: TransformerEncoderBlock,
    metadata: Vec<f64>,
    bias: Vec<f64>,
    turns: [TransformerEncoderBlock; 2],
    readout: Vec<f64>,
    intercept: Vec<f64>,
    temperature: f64,
}

impl Network {
    pub(super) fn shared() -> Option<&'static Self> {
        static NET: OnceLock<Option<Network>> = OnceLock::new();
        NET.get_or_init(|| Self::load(WEIGHTS)).as_ref()
    }

    fn load(data: &[u8]) -> Option<Self> {
        let tensors = SafeTensors::deserialize(data).ok()?;
        let members = [
            Member::load(&tensors, 0)?,
            Member::load(&tensors, 1)?,
            Member::load(&tensors, 2)?,
        ];
        members
            .iter()
            .all(|m| m.vocab == members[0].vocab)
            .then_some(Self(members))
    }

    /// 分别做温度校准，再平均分数。输出依次对应留白、继续听、请求理解。
    pub(super) fn logits(&self, turns: &[Turn<'_>], idle_ms: i64) -> [f64; 3] {
        let scores = self.0.each_ref().map(|net| net.logits(turns, idle_ms));
        std::array::from_fn(|j| scores.iter().map(|row| row[j]).sum::<f64>() / scores.len() as f64)
    }
}

impl Member {
    fn load(tensors: &SafeTensors<'_>, index: usize) -> Option<Self> {
        let alphabet = tensors.tensor(&format!("{index}.vocab")).ok()?;
        if alphabet.dtype() != Dtype::I32 || alphabet.shape().len() != 1 {
            return None;
        }
        let vocab = alphabet
            .data()
            .chunks_exact(4)
            .map(|bytes| char::from_u32(u32::from_le_bytes(bytes.try_into().ok()?)))
            .collect::<Option<Vec<_>>>()?;
        if vocab.is_empty() || vocab.windows(2).any(|pair| pair[0] >= pair[1]) {
            return None;
        }
        let floats = |name: &str, shape: &[usize]| -> Option<Vec<f64>> {
            let tensor = tensors.tensor(&format!("{index}.{name}")).ok()?;
            if tensor.dtype() != Dtype::F32 || tensor.shape() != shape {
                return None;
            }
            tensor
                .data()
                .chunks_exact(4)
                .map(|bytes| {
                    let v = f32::from_le_bytes(bytes.try_into().ok()?);
                    v.is_finite().then_some(f64::from(v))
                })
                .collect()
        };
        let block = |prefix: &str| {
            let w = |suffix: &str, dims: &[usize]| floats(&format!("{prefix}.{suffix}"), dims);
            Some(TransformerEncoderBlock {
                w_q: w("q.weight", &[D, D])?,
                w_k: w("k.weight", &[D, D])?,
                w_v: w("v.weight", &[D, D])?,
                w_o: w("o.weight", &[D, D])?,
                ln1_g: w("ln1.weight", &[D])?,
                ln1_b: w("ln1.bias", &[D])?,
                ff_w1: w("ff1.weight", &[ATTN_D_FF, D])?,
                ff_b1: w("ff1.bias", &[ATTN_D_FF])?,
                ff_w2: w("ff2.weight", &[D, ATTN_D_FF])?,
                ff_b2: w("ff2.bias", &[D])?,
                ln2_g: w("ln2.weight", &[D])?,
                ln2_b: w("ln2.bias", &[D])?,
                // 只取末位置。没有可训练的池化查询。
                pool_q: vec![0.; D],
                model_version: 1,
            })
        };
        let temperature = floats("temperature", &[1])?[0];
        if !(0.75..=3.).contains(&temperature) {
            return None;
        }
        Some(Self {
            embedding: floats("embedding.weight", &[vocab.len() + 1, D])?,
            vocab,
            letters: block("letters")?,
            metadata: floats("metadata.weight", &[D, META])?,
            bias: floats("metadata.bias", &[D])?,
            turns: [block("turns.0")?, block("turns.1")?],
            readout: floats("readout.weight", &[3, D])?,
            intercept: floats("readout.bias", &[3])?,
            temperature,
        })
    }

    fn token(&self, turn: &Turn<'_>, idle_ms: i64) -> Hidden {
        // 对长消息保留开头和结尾。只为有界窗口构造序列，原文不进入模型状态。
        let text = turn.text.trim();
        let mut chars: Vec<_> = text.chars().take(CHARS + 1).collect();
        if chars.len() > CHARS {
            chars.truncate(CHARS / 2);
            chars.extend(text.chars().rev().take(CHARS / 2));
            chars[CHARS / 2..].reverse();
        }
        let mut glyphs: Vec<Hidden> = chars
            .iter()
            .map(|c| {
                let row = self
                    .vocab
                    .binary_search(&c.to_ascii_lowercase())
                    .map_or(0, |i| i + 1);
                std::array::from_fn(|j| self.embedding[row * D + j])
            })
            .collect();
        if glyphs.is_empty() {
            // 与训练端一致，空文字用一个未知字符向量，长度特征仍为零。
            glyphs.push(std::array::from_fn(|j| self.embedding[j]));
        }
        let summary = self.letters.encode_causal_last(&glyphs, true);
        let gap = turn.gap_ms.max(0) as f64;
        let meta = [
            f64::from(turn.me),
            f64::from(turn.unread),
            gap / (gap + 3000.),
            ((gap / 1000.).ln_1p() / 4.).min(2.),
            (chars.len() as f64).ln_1p() / 3.,
            (idle_ms as f64 / FRAGMENT_WAIT_MS as f64).clamp(0., 1.),
            f64::from(idle_ms >= FRAGMENT_WAIT_MS),
            f64::from(text.ends_with(['?', '？'])),
            f64::from(text.ends_with(['，', ',', '：', ':'])),
            f64::from(text.ends_with('…') || text.ends_with("...")),
            f64::from(turn.has_media),
        ];
        std::array::from_fn(|d| {
            0.5 * summary[d] + self.bias[d] + dot(&self.metadata[d * META..][..META], &meta)
        })
    }

    fn logits(&self, turns: &[Turn<'_>], idle_ms: i64) -> [f64; 3] {
        let tokens: Vec<_> = turns
            .iter()
            .enumerate()
            .map(|(i, t)| self.token(t, if i + 1 == turns.len() { idle_ms } else { 0 }))
            .collect();
        let history = self.turns[0]
            .forward_with_cache(&tokens, true, true, true)
            .h2;
        let last = self.turns[1].encode_causal_last(&history, false);
        std::array::from_fn(|i| {
            (dot(&self.readout[i * D..][..D], &last) + self.intercept[i]) / self.temperature
        })
    }
}

fn dot(x: &[f64], y: &[f64]) -> f64 {
    x.iter().zip(y).map(|(a, b)| a * b).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[test]
    fn rust_matches_calibrated_pytorch_scores() {
        #[derive(Deserialize)]
        struct Row<'a> {
            #[serde(borrow)]
            turns: Vec<Turn<'a>>,
            idle: i64,
            logits: [f64; 3],
        }
        let net = Network::shared().expect("valid embedded weights");
        let cases: Vec<Row<'_>> = serde_json::from_str(include_str!("reference.json")).unwrap();
        assert_eq!(cases.len(), 15);
        for (i, row) in cases.iter().enumerate() {
            let actual = net.logits(&row.turns, row.idle);
            for (a, b) in actual.iter().zip(row.logits) {
                assert!(
                    (a - b).abs() < 2e-4,
                    "case {i}: {actual:?} != {:?}",
                    row.logits
                );
            }
        }
    }

    #[test]
    fn malformed_or_non_finite_weights_cannot_activate() {
        assert!(Network::load(&WEIGHTS[..WEIGHTS.len() - 1]).is_none());
        let tensors = SafeTensors::deserialize(WEIGHTS).unwrap();
        let projection = tensors.tensor("1.turns.0.q.weight").unwrap();
        let offset = projection.data().as_ptr() as usize - WEIGHTS.as_ptr() as usize;
        let mut bytes = WEIGHTS.to_vec();
        bytes[offset..offset + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(Network::load(&bytes).is_none());
    }
}
