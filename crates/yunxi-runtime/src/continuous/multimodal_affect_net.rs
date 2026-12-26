// SPDX-License-Identifier: GPL-3.0-only
//! #23 颞上沟跨模态情绪融合网（`NeuralMultimodalAffectFusionNet`，2,748 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **颞上沟多模态情绪整合（Superior Temporal Sulcus, STS）**：
//!   人类听见对方发语音说“我没事挺好的”但声音发虚、语速拖慢、停顿拉长时，会立刻察觉“嘴硬但其实很累”，
//!   而不是只看 ASR 转写文本字面意思；
//! - **Attention Is All You Need（Vaswani et al., 2017）§3.2 多头跨模态交叉注意力**：
//!   以文本语义表征为 Query，对 `[文本, 声学韵律, 视觉皮层]` 三路模态 Token 做 4 头缩放点积交叉注意力
//!   （缺失模态严格 Mask 为 $-\infty$，权重恒为 0）+ Residual & LayerNorm；
//! - **显式跨模态冲突通道**：
//!   将 `tok_text - tok_audio` 差值向量与跨模态融合表示拼接送入双层 SiLU 读出头，
//!   同时输出 `fused_valence`、`fused_arousal`、`text_voice_mismatch`（口是心非/言不由衷冲突度）与 `comfort_need`。

#![allow(clippy::needless_range_loop)]

use super::semantic_embed::{cosine_slice, encode_semantic_16, global_embedder};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

pub const MM_D_MODEL: usize = 16;
pub const MM_N_HEADS: usize = 4;
pub const MM_D_HEAD: usize = MM_D_MODEL / MM_N_HEADS; // 4
pub const MM_TEXT_IN_DIM: usize = 20; // 16-d semantic + 4-d lexical cues
pub const MM_AUD_IN_DIM: usize = 12; // 12-d WAV DSP prosody vector
pub const MM_VIS_IN_DIM: usize = 12; // 12-d Vision Cortex affect vector
pub const MM_READOUT_IN_DIM: usize = MM_D_MODEL * 2 + 2; // 34 = [fused_16, diff_ta_16, has_aud, has_vis]
pub const MM_READOUT_HIDDEN: usize = 24;
pub const MM_OUT_DIM: usize = 4; // [valence, arousal, mismatch, comfort_need]

pub const MULTIMODAL_AFFECT_PARAM_COUNT: usize = (MM_D_MODEL * MM_TEXT_IN_DIM + MM_D_MODEL) // w_txt, b_txt = 336
    + (MM_D_MODEL * MM_AUD_IN_DIM + MM_D_MODEL) // w_aud, b_aud = 208
    + (MM_D_MODEL * MM_VIS_IN_DIM + MM_D_MODEL) // w_vis, b_vis = 208
    + 4 * (MM_D_MODEL * MM_D_MODEL) // w_q, w_k, w_v, w_o = 1,024
    + 2 * MM_D_MODEL // ln_gamma, ln_beta = 32
    + (MM_READOUT_HIDDEN * MM_READOUT_IN_DIM + MM_READOUT_HIDDEN) // w1, b1 = 840
    + (MM_OUT_DIM * MM_READOUT_HIDDEN + MM_OUT_DIM); // w2, b2 = 100 -> total 2,748

const LN_EPS: f64 = 1e-5;
const MAX_ONLINE_SAMPLES: usize = 128;

#[inline]
fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x.clamp(-24.0, 24.0)).exp())
}

#[inline]
fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

#[inline]
fn silu_deriv(x: f64) -> f64 {
    let s = sigmoid(x);
    s * (1.0 + x * (1.0 - s))
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

fn layer_norm_forward(
    x: &[f64; MM_D_MODEL],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; MM_D_MODEL], [f64; MM_D_MODEL], f64) {
    let mean = x.iter().sum::<f64>() / (MM_D_MODEL as f64);
    let var = x
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / (MM_D_MODEL as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut x_hat = [0.0_f64; MM_D_MODEL];
    let mut y = [0.0_f64; MM_D_MODEL];
    for i in 0..MM_D_MODEL {
        x_hat[i] = (x[i] - mean) * inv_std;
        y[i] = gamma[i] * x_hat[i] + beta[i];
    }
    (y, x_hat, inv_std)
}

fn layer_norm_backward(
    dy: &[f64; MM_D_MODEL],
    x_hat: &[f64; MM_D_MODEL],
    inv_std: f64,
    gamma: &[f64],
    dgamma: &mut [f64],
    dbeta: &mut [f64],
) -> [f64; MM_D_MODEL] {
    let n = MM_D_MODEL as f64;
    let mut dx_hat = [0.0_f64; MM_D_MODEL];
    let mut sum_dx_hat = 0.0;
    let mut sum_dx_hat_xhat = 0.0;
    for i in 0..MM_D_MODEL {
        dgamma[i] += dy[i] * x_hat[i];
        dbeta[i] += dy[i];
        dx_hat[i] = dy[i] * gamma[i];
        sum_dx_hat += dx_hat[i];
        sum_dx_hat_xhat += dx_hat[i] * x_hat[i];
    }
    let mut dx = [0.0_f64; MM_D_MODEL];
    for i in 0..MM_D_MODEL {
        dx[i] = (inv_std / n) * (n * dx_hat[i] - sum_dx_hat - x_hat[i] * sum_dx_hat_xhat);
    }
    dx
}

/// 纯 Rust WAV DSP 提取的 12 维真实声学韵律特征向量。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcousticProsodyFeatures {
    /// 归一化 RMS 响度 `0..1`
    pub rms_energy: f64,
    /// 帧能量起伏标准差 `0..1`（情绪起伏大时偏高，疲惫平淡时偏低）
    pub energy_std: f64,
    /// 过零率 `0..1`（清音/呼吸气声/高频亮度相关）
    pub zcr: f64,
    /// 归一化基频 F0 均值 `0..1`（80–420Hz 映射，高亢/兴奋偏高，低沉疲惫偏低）
    pub pitch_f0_norm: f64,
    /// 基频 F0 起伏标准差 `0..1`（抑扬顿挫 vs 单调平直）
    pub pitch_f0_std: f64,
    /// 浊音占比 `0..1`
    pub voiced_ratio: f64,
    /// 静默/停顿帧占比 `0..1`（犹豫/疲惫/叹气停顿多时偏高）
    pub pause_ratio: f64,
    /// 音节包络速率 `0..1`（急促兴奋偏高，迟缓疲惫偏低）
    pub syllable_rate: f64,
    /// 频谱高频亮度 `0..1`
    pub spectral_brightness: f64,
    /// 峰值波峰因数 `0..1`（爆发笑声/惊讶感叹偏高）
    pub peak_crest: f64,
    /// 语音时长归一化 `0..1`（0–15s）
    pub duration_norm: f64,
    /// 气声低能量疲惫指数 `0..1`（低 RMS + 高停顿 + 低基频起伏）
    pub breathy_low_energy: f64,
}

impl Default for AcousticProsodyFeatures {
    fn default() -> Self {
        Self {
            rms_energy: 0.45,
            energy_std: 0.35,
            zcr: 0.25,
            pitch_f0_norm: 0.45,
            pitch_f0_std: 0.30,
            voiced_ratio: 0.65,
            pause_ratio: 0.20,
            syllable_rate: 0.45,
            spectral_brightness: 0.45,
            peak_crest: 0.40,
            duration_norm: 0.30,
            breathy_low_energy: 0.15,
        }
    }
}

impl AcousticProsodyFeatures {
    pub fn to_array(self) -> [f64; MM_AUD_IN_DIM] {
        [
            self.rms_energy.clamp(0.0, 1.0),
            self.energy_std.clamp(0.0, 1.0),
            self.zcr.clamp(0.0, 1.0),
            self.pitch_f0_norm.clamp(0.0, 1.0),
            self.pitch_f0_std.clamp(0.0, 1.0),
            self.voiced_ratio.clamp(0.0, 1.0),
            self.pause_ratio.clamp(0.0, 1.0),
            self.syllable_rate.clamp(0.0, 1.0),
            self.spectral_brightness.clamp(0.0, 1.0),
            self.peak_crest.clamp(0.0, 1.0),
            self.duration_norm.clamp(0.0, 1.0),
            self.breathy_low_energy.clamp(0.0, 1.0),
        ]
    }

    /// 客观中文声学轮廓描述（仅供事实上下文，绝非规则提示词）。
    pub fn factual_tone_label(self) -> &'static str {
        if self.breathy_low_energy >= 0.60 || (self.rms_energy < 0.25 && self.pause_ratio > 0.42) {
            "偏低沉疲惫、停顿较长"
        } else if self.rms_energy > 0.62 && self.pitch_f0_norm > 0.55 && self.energy_std > 0.42 {
            "明亮有活力、语调上扬"
        } else if self.syllable_rate > 0.68 && self.energy_std > 0.45 {
            "语速较急促、起伏较大"
        } else {
            "语调平稳自然"
        }
    }
}

/// 视觉皮层提取的 12 维画面情绪与场景感官特征。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisionAffectFeatures {
    pub mean_luma: f64,
    pub contrast: f64,
    pub saturation: f64,
    pub edge_density: f64,
    pub motion_score: f64,
    pub warm_tone: f64,
    pub cool_tone: f64,
    pub explicit_upload: f64,
    pub aspect_landscape: f64,
    pub night_scene: f64,
    pub vibrant_color: f64,
    pub detail_richness: f64,
}

impl Default for VisionAffectFeatures {
    fn default() -> Self {
        Self {
            mean_luma: 0.5,
            contrast: 0.4,
            saturation: 0.4,
            edge_density: 0.35,
            motion_score: 0.0,
            warm_tone: 0.5,
            cool_tone: 0.5,
            explicit_upload: 1.0,
            aspect_landscape: 0.5,
            night_scene: 0.1,
            vibrant_color: 0.4,
            detail_richness: 0.4,
        }
    }
}

impl VisionAffectFeatures {
    pub fn to_array(self) -> [f64; MM_VIS_IN_DIM] {
        [
            self.mean_luma.clamp(0.0, 1.0),
            self.contrast.clamp(0.0, 1.0),
            self.saturation.clamp(0.0, 1.0),
            self.edge_density.clamp(0.0, 1.0),
            self.motion_score.clamp(0.0, 1.0),
            self.warm_tone.clamp(0.0, 1.0),
            self.cool_tone.clamp(0.0, 1.0),
            self.explicit_upload.clamp(0.0, 1.0),
            self.aspect_landscape.clamp(0.0, 1.0),
            self.night_scene.clamp(0.0, 1.0),
            self.vibrant_color.clamp(0.0, 1.0),
            self.detail_richness.clamp(0.0, 1.0),
        ]
    }
}

/// 跨模态情绪融合输出。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultimodalAffectOutput {
    /// 融合效价 `[-1, 1]`（-1 低落痛苦，+1 愉悦开心）
    pub fused_valence: f64,
    /// 融合唤醒度 `[0, 1]`（0 困倦平静，1 激动紧张）
    pub fused_arousal: f64,
    /// 文本与语音情绪冲突度 `[0, 1]`（例如嘴上说“我没事”，语气却低沉发虚）
    pub text_voice_mismatch: f64,
    /// 对方需要被温柔安抚/接住情绪的程度 `[0, 1]`
    pub comfort_need: f64,
    /// 4 头平均跨模态注意力分布 `[text_w, audio_w, vision_w]`
    pub modal_attention_weights: [f64; 3],
}

/// 跨模态情绪融合训练样本。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MultimodalAffectSample {
    pub text_20: [f64; MM_TEXT_IN_DIM],
    pub audio_12: Option<[f64; MM_AUD_IN_DIM]>,
    pub vision_12: Option<[f64; MM_VIS_IN_DIM]>,
    pub target_valence: f64,
    pub target_arousal: f64,
    pub target_mismatch: f64,
    pub target_comfort: f64,
}

const STOIC_OK_PROTOS: &[&str] = &[
    "我没事啦，挺好的不用担心",
    "还好，习惯了没关系",
    "行吧没关系就这样我抗得住",
    "小问题不用管我真没事",
];
const OVERT_POS_PROTOS: &[&str] = &[
    "哈哈哈终于通过啦今天太棒了",
    "看今天的晚霞好漂亮心情超好",
    "这杯茶好香好开心太满足了",
    "成功搞定了太爽了",
];
const OVERT_NEG_PROTOS: &[&str] = &[
    "今天加班到头疼，真有点撑不住了",
    "心里好委屈好难过压力好大",
    "感冒发烧状态好差浑身没力气",
    "刚下班还在下雨整个人好崩溃好烦",
];

struct MultimodalTextProtoBank {
    stoic: Vec<Arc<[f32]>>,
    pos: Vec<Arc<[f32]>>,
    neg: Vec<Arc<[f32]>>,
}

static MM_TEXT_PROTOS: OnceLock<MultimodalTextProtoBank> = OnceLock::new();

fn mm_text_protos() -> Option<&'static MultimodalTextProtoBank> {
    let emb = global_embedder()?;
    Some(MM_TEXT_PROTOS.get_or_init(|| MultimodalTextProtoBank {
        stoic: STOIC_OK_PROTOS.iter().map(|s| emb.encode(s)).collect(),
        pos: OVERT_POS_PROTOS.iter().map(|s| emb.encode(s)).collect(),
        neg: OVERT_NEG_PROTOS.iter().map(|s| emb.encode(s)).collect(),
    }))
}

fn max_dense_cos(q: &[f32], bank: &[Arc<[f32]>]) -> f64 {
    bank.iter()
        .map(|p| {
            q.iter()
                .zip(p.iter())
                .map(|(&a, &b)| (a as f64) * (b as f64))
                .sum::<f64>()
        })
        .fold(0.0_f64, f64::max)
}

fn max_offline_sem16_cos(q: &[f32; 16], protos: &[&str]) -> f64 {
    protos
        .iter()
        .map(|s| cosine_slice(q, &encode_semantic_16(s)).max(0.0))
        .fold(0.0_f64, f64::max)
}

/// 将任意中文文本编码为 20 维纯神经文本情绪特征（16 维语义向量 + 3 维 50 万词表神经情绪原型余弦响应 + 短句密度），零硬编码词表。
pub fn encode_multimodal_text_20(text: &str) -> [f64; MM_TEXT_IN_DIM] {
    let trimmed = text.trim();
    let sem = encode_semantic_16(trimmed);
    let mut out = [0.0_f64; MM_TEXT_IN_DIM];
    for i in 0..16 {
        out[i] = sem[i] as f64;
    }
    let (stoic_ok, overt_pos, overt_neg) =
        if let (Some(emb), Some(bank)) = (global_embedder(), mm_text_protos()) {
            let v = emb.encode(trimmed);
            (
                ((max_dense_cos(&v, &bank.stoic) - 0.25) / 0.55).clamp(0.0, 1.0),
                ((max_dense_cos(&v, &bank.pos) - 0.25) / 0.55).clamp(0.0, 1.0),
                ((max_dense_cos(&v, &bank.neg) - 0.25) / 0.55).clamp(0.0, 1.0),
            )
        } else {
            (
                ((max_offline_sem16_cos(&sem, STOIC_OK_PROTOS) - 0.15) / 0.65).clamp(0.0, 1.0),
                ((max_offline_sem16_cos(&sem, OVERT_POS_PROTOS) - 0.15) / 0.65).clamp(0.0, 1.0),
                ((max_offline_sem16_cos(&sem, OVERT_NEG_PROTOS) - 0.15) / 0.65).clamp(0.0, 1.0),
            )
        };
    let short_utter =
        (1.0 - (trimmed.chars().count() as f64 / 24.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);
    out[16] = stoic_ok;
    out[17] = overt_pos;
    out[18] = overt_neg;
    out[19] = short_utter;
    out
}

/// #23 颞上沟跨模态情绪融合网（2,748 参数纯 Rust，4 头跨模态注意力）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralMultimodalAffectFusionNet {
    pub model_version: u64,
    pub w_txt: Vec<f64>, // 16 x 20
    pub b_txt: Vec<f64>, // 16
    pub w_aud: Vec<f64>, // 16 x 12
    pub b_aud: Vec<f64>, // 16
    pub w_vis: Vec<f64>, // 16 x 12
    pub b_vis: Vec<f64>, // 16
    pub w_q: Vec<f64>,   // 16 x 16
    pub w_k: Vec<f64>,   // 16 x 16
    pub w_v: Vec<f64>,   // 16 x 16
    pub w_o: Vec<f64>,   // 16 x 16
    pub ln_gamma: Vec<f64>,
    pub ln_beta: Vec<f64>,
    pub w1: Vec<f64>, // 24 x 34
    pub b1: Vec<f64>, // 24
    pub w2: Vec<f64>, // 4 x 24
    pub b2: Vec<f64>, // 4
    #[serde(default)]
    pub online_samples: Vec<MultimodalAffectSample>,
    #[serde(default)]
    pub total_fusions: u64,
    #[serde(default)]
    pub total_mismatches_detected: u64,
    #[serde(default)]
    pub last_output: Option<MultimodalAffectOutput>,
    #[serde(default)]
    pub bootstrapped_with_static_embed: bool,
}

impl Default for NeuralMultimodalAffectFusionNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1223)
    }
}

struct FusionCache {
    text_20: [f64; MM_TEXT_IN_DIM],
    aud_12: [f64; MM_AUD_IN_DIM],
    vis_12: [f64; MM_VIS_IN_DIM],
    has_aud: bool,
    has_vis: bool,
    toks: [[f64; MM_D_MODEL]; 3],
    q_vec: [f64; MM_D_MODEL],
    k_vecs: [[f64; MM_D_MODEL]; 3],
    v_vecs: [[f64; MM_D_MODEL]; 3],
    alphas: [[f64; 3]; MM_N_HEADS],
    ctx: [f64; MM_D_MODEL],
    ln_xhat: [f64; MM_D_MODEL],
    ln_inv_std: f64,
    z_in: [f64; MM_READOUT_IN_DIM],
    pre1: [f64; MM_READOUT_HIDDEN],
    h1: [f64; MM_READOUT_HIDDEN],
    output: MultimodalAffectOutput,
}

struct FusionGrads {
    w_txt: Vec<f64>,
    b_txt: Vec<f64>,
    w_aud: Vec<f64>,
    b_aud: Vec<f64>,
    w_vis: Vec<f64>,
    b_vis: Vec<f64>,
    w_q: Vec<f64>,
    w_k: Vec<f64>,
    w_v: Vec<f64>,
    w_o: Vec<f64>,
    ln_gamma: Vec<f64>,
    ln_beta: Vec<f64>,
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
}

impl FusionGrads {
    fn zeros() -> Self {
        Self {
            w_txt: vec![0.0; MM_D_MODEL * MM_TEXT_IN_DIM],
            b_txt: vec![0.0; MM_D_MODEL],
            w_aud: vec![0.0; MM_D_MODEL * MM_AUD_IN_DIM],
            b_aud: vec![0.0; MM_D_MODEL],
            w_vis: vec![0.0; MM_D_MODEL * MM_VIS_IN_DIM],
            b_vis: vec![0.0; MM_D_MODEL],
            w_q: vec![0.0; MM_D_MODEL * MM_D_MODEL],
            w_k: vec![0.0; MM_D_MODEL * MM_D_MODEL],
            w_v: vec![0.0; MM_D_MODEL * MM_D_MODEL],
            w_o: vec![0.0; MM_D_MODEL * MM_D_MODEL],
            ln_gamma: vec![0.0; MM_D_MODEL],
            ln_beta: vec![0.0; MM_D_MODEL],
            w1: vec![0.0; MM_READOUT_HIDDEN * MM_READOUT_IN_DIM],
            b1: vec![0.0; MM_READOUT_HIDDEN],
            w2: vec![0.0; MM_OUT_DIM * MM_READOUT_HIDDEN],
            b2: vec![0.0; MM_OUT_DIM],
        }
    }

    fn add_assign(&mut self, o: &Self) {
        for (a, b) in self.w_txt.iter_mut().zip(&o.w_txt) {
            *a += *b;
        }
        for (a, b) in self.b_txt.iter_mut().zip(&o.b_txt) {
            *a += *b;
        }
        for (a, b) in self.w_aud.iter_mut().zip(&o.w_aud) {
            *a += *b;
        }
        for (a, b) in self.b_aud.iter_mut().zip(&o.b_aud) {
            *a += *b;
        }
        for (a, b) in self.w_vis.iter_mut().zip(&o.w_vis) {
            *a += *b;
        }
        for (a, b) in self.b_vis.iter_mut().zip(&o.b_vis) {
            *a += *b;
        }
        for (a, b) in self.w_q.iter_mut().zip(&o.w_q) {
            *a += *b;
        }
        for (a, b) in self.w_k.iter_mut().zip(&o.w_k) {
            *a += *b;
        }
        for (a, b) in self.w_v.iter_mut().zip(&o.w_v) {
            *a += *b;
        }
        for (a, b) in self.w_o.iter_mut().zip(&o.w_o) {
            *a += *b;
        }
        for (a, b) in self.ln_gamma.iter_mut().zip(&o.ln_gamma) {
            *a += *b;
        }
        for (a, b) in self.ln_beta.iter_mut().zip(&o.ln_beta) {
            *a += *b;
        }
        for (a, b) in self.w1.iter_mut().zip(&o.w1) {
            *a += *b;
        }
        for (a, b) in self.b1.iter_mut().zip(&o.b1) {
            *a += *b;
        }
        for (a, b) in self.w2.iter_mut().zip(&o.w2) {
            *a += *b;
        }
        for (a, b) in self.b2.iter_mut().zip(&o.b2) {
            *a += *b;
        }
    }
}

impl NeuralMultimodalAffectFusionNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(13);
        let mut init_mat = |rows: usize, cols: usize, scale: f64| -> Vec<f64> {
            (0..(rows * cols))
                .map(|_| next_rand_signed(&mut rng) * scale)
                .collect()
        };
        let d_scale = (2.0 / (MM_D_MODEL as f64)).sqrt() * 0.35;
        Self {
            model_version: 1,
            w_txt: init_mat(MM_D_MODEL, MM_TEXT_IN_DIM, 0.25),
            b_txt: vec![0.0; MM_D_MODEL],
            w_aud: init_mat(MM_D_MODEL, MM_AUD_IN_DIM, 0.30),
            b_aud: vec![0.0; MM_D_MODEL],
            w_vis: init_mat(MM_D_MODEL, MM_VIS_IN_DIM, 0.30),
            b_vis: vec![0.0; MM_D_MODEL],
            w_q: init_mat(MM_D_MODEL, MM_D_MODEL, d_scale),
            w_k: init_mat(MM_D_MODEL, MM_D_MODEL, d_scale),
            w_v: init_mat(MM_D_MODEL, MM_D_MODEL, d_scale),
            w_o: init_mat(MM_D_MODEL, MM_D_MODEL, d_scale),
            ln_gamma: vec![1.0; MM_D_MODEL],
            ln_beta: vec![0.0; MM_D_MODEL],
            w1: init_mat(MM_READOUT_HIDDEN, MM_READOUT_IN_DIM, 0.22),
            b1: vec![0.0; MM_READOUT_HIDDEN],
            w2: init_mat(MM_OUT_DIM, MM_READOUT_HIDDEN, 0.22),
            b2: vec![0.0; MM_OUT_DIM],
            online_samples: Vec::new(),
            total_fusions: 0,
            total_mismatches_detected: 0,
            last_output: None,
            bootstrapped_with_static_embed: global_embedder().is_some(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_multimodal_affect_dataset();
        for ep in 0..240 {
            let lr = if ep < 110 { 0.045 } else { 0.02 };
            net.train_epoch(&data, lr, 1.5e-4);
        }
        net.model_version = 1;
        net.bootstrapped_with_static_embed = global_embedder().is_some();
        net
    }

    pub fn rebootstrap_with_current_embedder(&mut self) {
        let existing_online = std::mem::take(&mut self.online_samples);
        let fusions = self.total_fusions;
        let mismatches = self.total_mismatches_detected;
        let last = self.last_output;
        let mut fresh = Self::bootstrapped(2026_1223);
        if !existing_online.is_empty() {
            for _ in 0..10 {
                fresh.train_epoch(&existing_online, 0.02, 1.5e-4);
            }
        }
        fresh.online_samples = existing_online;
        fresh.total_fusions = fusions;
        fresh.total_mismatches_detected = mismatches;
        fresh.last_output = last;
        fresh.bootstrapped_with_static_embed = global_embedder().is_some();
        *self = fresh;
    }

    pub fn param_count(&self) -> usize {
        self.w_txt.len()
            + self.b_txt.len()
            + self.w_aud.len()
            + self.b_aud.len()
            + self.w_vis.len()
            + self.b_vis.len()
            + self.w_q.len()
            + self.w_k.len()
            + self.w_v.len()
            + self.w_o.len()
            + self.ln_gamma.len()
            + self.ln_beta.len()
            + self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
    }

    fn forward_cached(
        &self,
        text_20: &[f64; MM_TEXT_IN_DIM],
        audio_12: Option<&[f64; MM_AUD_IN_DIM]>,
        vision_12: Option<&[f64; MM_VIS_IN_DIM]>,
    ) -> FusionCache {
        let has_aud = audio_12.is_some();
        let has_vis = vision_12.is_some();
        let aud_12 = audio_12.copied().unwrap_or([0.0; MM_AUD_IN_DIM]);
        let vis_12 = vision_12.copied().unwrap_or([0.0; MM_VIS_IN_DIM]);

        let mut toks = [[0.0_f64; MM_D_MODEL]; 3];
        for r in 0..MM_D_MODEL {
            let mut s = self.b_txt[r];
            for c in 0..MM_TEXT_IN_DIM {
                s += self.w_txt[r * MM_TEXT_IN_DIM + c] * text_20[c];
            }
            toks[0][r] = s.tanh();
        }
        if has_aud {
            for r in 0..MM_D_MODEL {
                let mut s = self.b_aud[r];
                for c in 0..MM_AUD_IN_DIM {
                    s += self.w_aud[r * MM_AUD_IN_DIM + c] * aud_12[c];
                }
                toks[1][r] = s.tanh();
            }
        }
        if has_vis {
            for r in 0..MM_D_MODEL {
                let mut s = self.b_vis[r];
                for c in 0..MM_VIS_IN_DIM {
                    s += self.w_vis[r * MM_VIS_IN_DIM + c] * vis_12[c];
                }
                toks[2][r] = s.tanh();
            }
        }

        let mut q_vec = [0.0_f64; MM_D_MODEL];
        let mut k_vecs = [[0.0_f64; MM_D_MODEL]; 3];
        let mut v_vecs = [[0.0_f64; MM_D_MODEL]; 3];
        for r in 0..MM_D_MODEL {
            let mut sq = 0.0;
            for c in 0..MM_D_MODEL {
                sq += self.w_q[r * MM_D_MODEL + c] * toks[0][c];
            }
            q_vec[r] = sq;
        }
        let active = [true, has_aud, has_vis];
        for m in 0..3 {
            if !active[m] {
                continue;
            }
            for r in 0..MM_D_MODEL {
                let mut sk = 0.0;
                let mut sv = 0.0;
                for c in 0..MM_D_MODEL {
                    sk += self.w_k[r * MM_D_MODEL + c] * toks[m][c];
                    sv += self.w_v[r * MM_D_MODEL + c] * toks[m][c];
                }
                k_vecs[m][r] = sk;
                v_vecs[m][r] = sv;
            }
        }

        let scale = 1.0 / (MM_D_HEAD as f64).sqrt();
        let mut alphas = [[0.0_f64; 3]; MM_N_HEADS];
        let mut ctx = [0.0_f64; MM_D_MODEL];
        let mut mean_w = [0.0_f64; 3];

        for h in 0..MM_N_HEADS {
            let off = h * MM_D_HEAD;
            let mut scores = [-1e9_f64; 3];
            let mut max_s = f64::NEG_INFINITY;
            for m in 0..3 {
                if !active[m] {
                    continue;
                }
                let mut dot = 0.0;
                for d in 0..MM_D_HEAD {
                    dot += q_vec[off + d] * k_vecs[m][off + d];
                }
                scores[m] = dot * scale;
                if scores[m] > max_s {
                    max_s = scores[m];
                }
            }
            let mut denom = 0.0;
            for m in 0..3 {
                if active[m] {
                    alphas[h][m] = (scores[m] - max_s).exp();
                    denom += alphas[h][m];
                }
            }
            for m in 0..3 {
                if active[m] {
                    alphas[h][m] /= denom.max(1e-12);
                    mean_w[m] += alphas[h][m] / (MM_N_HEADS as f64);
                    for d in 0..MM_D_HEAD {
                        ctx[off + d] += alphas[h][m] * v_vecs[m][off + d];
                    }
                }
            }
        }

        let mut attn_res = [0.0_f64; MM_D_MODEL];
        for r in 0..MM_D_MODEL {
            let mut s = 0.0;
            for c in 0..MM_D_MODEL {
                s += self.w_o[r * MM_D_MODEL + c] * ctx[c];
            }
            attn_res[r] = toks[0][r] + s;
        }
        let (fused, ln_xhat, ln_inv_std) =
            layer_norm_forward(&attn_res, &self.ln_gamma, &self.ln_beta);

        let mut z_in = [0.0_f64; MM_READOUT_IN_DIM];
        z_in[..MM_D_MODEL].copy_from_slice(&fused);
        if has_aud {
            for i in 0..MM_D_MODEL {
                z_in[MM_D_MODEL + i] = toks[0][i] - toks[1][i];
            }
        }
        z_in[MM_D_MODEL * 2] = if has_aud { 1.0 } else { 0.0 };
        z_in[MM_D_MODEL * 2 + 1] = if has_vis { 1.0 } else { 0.0 };

        let mut pre1 = [0.0_f64; MM_READOUT_HIDDEN];
        let mut h1 = [0.0_f64; MM_READOUT_HIDDEN];
        for r in 0..MM_READOUT_HIDDEN {
            let mut s = self.b1[r];
            for c in 0..MM_READOUT_IN_DIM {
                s += self.w1[r * MM_READOUT_IN_DIM + c] * z_in[c];
            }
            pre1[r] = s;
            h1[r] = silu(s);
        }
        let mut out_raw = [0.0_f64; MM_OUT_DIM];
        for k in 0..MM_OUT_DIM {
            let mut s = self.b2[k];
            for r in 0..MM_READOUT_HIDDEN {
                s += self.w2[k * MM_READOUT_HIDDEN + r] * h1[r];
            }
            out_raw[k] = s;
        }

        let output = MultimodalAffectOutput {
            fused_valence: out_raw[0].tanh(),
            fused_arousal: sigmoid(out_raw[1]),
            text_voice_mismatch: sigmoid(out_raw[2]),
            comfort_need: sigmoid(out_raw[3]),
            modal_attention_weights: mean_w,
        };

        FusionCache {
            text_20: *text_20,
            aud_12,
            vis_12,
            has_aud,
            has_vis,
            toks,
            q_vec,
            k_vecs,
            v_vecs,
            alphas,
            ctx,
            ln_xhat,
            ln_inv_std,
            z_in,
            pre1,
            h1,
            output,
        }
    }

    /// 无副作用纯推理。
    pub fn predict(
        &self,
        text: &str,
        audio: Option<AcousticProsodyFeatures>,
        vision: Option<VisionAffectFeatures>,
    ) -> MultimodalAffectOutput {
        let t20 = encode_multimodal_text_20(text);
        let a12 = audio.map(|a| a.to_array());
        let v12 = vision.map(|v| v.to_array());
        self.forward_cached(&t20, a12.as_ref(), v12.as_ref()).output
    }

    /// 线上推理并更新统计计数。
    pub fn fuse(
        &mut self,
        text: &str,
        audio: Option<AcousticProsodyFeatures>,
        vision: Option<VisionAffectFeatures>,
    ) -> MultimodalAffectOutput {
        let out = self.predict(text, audio, vision);
        self.total_fusions = self.total_fusions.saturating_add(1);
        if audio.is_some() && out.text_voice_mismatch >= 0.58 {
            self.total_mismatches_detected = self.total_mismatches_detected.saturating_add(1);
        }
        self.last_output = Some(out);
        out
    }

    /// 记录在线情绪纠偏样本供睡眠巩固使用。
    pub fn record_online_sample(&mut self, sample: MultimodalAffectSample) {
        self.online_samples.push(sample);
        if self.online_samples.len() > MAX_ONLINE_SAMPLES {
            let excess = self.online_samples.len() - MAX_ONLINE_SAMPLES;
            self.online_samples.drain(0..excess);
        }
    }

    fn loss_and_grads(&self, sample: &MultimodalAffectSample) -> (f64, FusionGrads) {
        let c = self.forward_cached(
            &sample.text_20,
            sample.audio_12.as_ref(),
            sample.vision_12.as_ref(),
        );
        let mut g = FusionGrads::zeros();

        let p_val = c.output.fused_valence;
        let p_aro = c.output.fused_arousal;
        let p_mis = c.output.text_voice_mismatch;
        let p_com = c.output.comfort_need;

        let dv = p_val - sample.target_valence.clamp(-1.0, 1.0);
        let da = p_aro - sample.target_arousal.clamp(0.0, 1.0);
        let dm = p_mis - sample.target_mismatch.clamp(0.0, 1.0);
        let dc = p_com - sample.target_comfort.clamp(0.0, 1.0);

        let loss = 0.5 * (dv * dv + da * da) + 0.75 * dm * dm + 0.60 * dc * dc;

        let mut dout = [0.0_f64; MM_OUT_DIM];
        dout[0] = dv * (1.0 - p_val * p_val);
        dout[1] = da * p_aro * (1.0 - p_aro);
        dout[2] = 1.5 * dm * p_mis * (1.0 - p_mis);
        dout[3] = 1.2 * dc * p_com * (1.0 - p_com);

        let mut dh1 = [0.0_f64; MM_READOUT_HIDDEN];
        for k in 0..MM_OUT_DIM {
            g.b2[k] = dout[k];
            for r in 0..MM_READOUT_HIDDEN {
                g.w2[k * MM_READOUT_HIDDEN + r] = dout[k] * c.h1[r];
                dh1[r] += dout[k] * self.w2[k * MM_READOUT_HIDDEN + r];
            }
        }

        let mut dz_in = [0.0_f64; MM_READOUT_IN_DIM];
        for r in 0..MM_READOUT_HIDDEN {
            let dpre = dh1[r] * silu_deriv(c.pre1[r]);
            g.b1[r] = dpre;
            for col in 0..MM_READOUT_IN_DIM {
                g.w1[r * MM_READOUT_IN_DIM + col] = dpre * c.z_in[col];
                dz_in[col] += dpre * self.w1[r * MM_READOUT_IN_DIM + col];
            }
        }

        let mut dfused = [0.0_f64; MM_D_MODEL];
        dfused.copy_from_slice(&dz_in[..MM_D_MODEL]);

        let mut dtoks = [[0.0_f64; MM_D_MODEL]; 3];
        if c.has_aud {
            for i in 0..MM_D_MODEL {
                let ddiff = dz_in[MM_D_MODEL + i];
                dtoks[0][i] += ddiff;
                dtoks[1][i] -= ddiff;
            }
        }

        let dattn_res = layer_norm_backward(
            &dfused,
            &c.ln_xhat,
            c.ln_inv_std,
            &self.ln_gamma,
            &mut g.ln_gamma,
            &mut g.ln_beta,
        );

        let mut dctx = [0.0_f64; MM_D_MODEL];
        for r in 0..MM_D_MODEL {
            dtoks[0][r] += dattn_res[r];
            for col in 0..MM_D_MODEL {
                g.w_o[r * MM_D_MODEL + col] += dattn_res[r] * c.ctx[col];
                dctx[col] += dattn_res[r] * self.w_o[r * MM_D_MODEL + col];
            }
        }

        let active = [true, c.has_aud, c.has_vis];
        let scale = 1.0 / (MM_D_HEAD as f64).sqrt();
        let mut dq_vec = [0.0_f64; MM_D_MODEL];
        let mut dk_vecs = [[0.0_f64; MM_D_MODEL]; 3];
        let mut dv_vecs = [[0.0_f64; MM_D_MODEL]; 3];

        for h in 0..MM_N_HEADS {
            let off = h * MM_D_HEAD;
            let mut dalpha = [0.0_f64; 3];
            for m in 0..3 {
                if !active[m] {
                    continue;
                }
                let mut dot = 0.0;
                for d in 0..MM_D_HEAD {
                    dot += dctx[off + d] * c.v_vecs[m][off + d];
                    dv_vecs[m][off + d] += c.alphas[h][m] * dctx[off + d];
                }
                dalpha[m] = dot;
            }
            let mut sum_ad = 0.0;
            for m in 0..3 {
                if active[m] {
                    sum_ad += c.alphas[h][m] * dalpha[m];
                }
            }
            for m in 0..3 {
                if !active[m] {
                    continue;
                }
                let dscore = c.alphas[h][m] * (dalpha[m] - sum_ad) * scale;
                for d in 0..MM_D_HEAD {
                    dq_vec[off + d] += dscore * c.k_vecs[m][off + d];
                    dk_vecs[m][off + d] += dscore * c.q_vec[off + d];
                }
            }
        }

        for r in 0..MM_D_MODEL {
            for col in 0..MM_D_MODEL {
                g.w_q[r * MM_D_MODEL + col] += dq_vec[r] * c.toks[0][col];
                dtoks[0][col] += dq_vec[r] * self.w_q[r * MM_D_MODEL + col];
            }
        }
        for m in 0..3 {
            if !active[m] {
                continue;
            }
            for r in 0..MM_D_MODEL {
                for col in 0..MM_D_MODEL {
                    g.w_k[r * MM_D_MODEL + col] += dk_vecs[m][r] * c.toks[m][col];
                    dtoks[m][col] += dk_vecs[m][r] * self.w_k[r * MM_D_MODEL + col];
                    g.w_v[r * MM_D_MODEL + col] += dv_vecs[m][r] * c.toks[m][col];
                    dtoks[m][col] += dv_vecs[m][r] * self.w_v[r * MM_D_MODEL + col];
                }
            }
        }

        for r in 0..MM_D_MODEL {
            let dt = dtoks[0][r] * (1.0 - c.toks[0][r] * c.toks[0][r]);
            g.b_txt[r] = dt;
            for col in 0..MM_TEXT_IN_DIM {
                g.w_txt[r * MM_TEXT_IN_DIM + col] = dt * c.text_20[col];
            }
        }
        if c.has_aud {
            for r in 0..MM_D_MODEL {
                let da = dtoks[1][r] * (1.0 - c.toks[1][r] * c.toks[1][r]);
                g.b_aud[r] = da;
                for col in 0..MM_AUD_IN_DIM {
                    g.w_aud[r * MM_AUD_IN_DIM + col] = da * c.aud_12[col];
                }
            }
        }
        if c.has_vis {
            for r in 0..MM_D_MODEL {
                let dv_t = dtoks[2][r] * (1.0 - c.toks[2][r] * c.toks[2][r]);
                g.b_vis[r] = dv_t;
                for col in 0..MM_VIS_IN_DIM {
                    g.w_vis[r * MM_VIS_IN_DIM + col] = dv_t * c.vis_12[col];
                }
            }
        }

        (loss, g)
    }

    pub fn eval_loss(&self, samples: &[MultimodalAffectSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples
            .iter()
            .map(|s| self.loss_and_grads(s).0)
            .sum::<f64>()
            / (samples.len() as f64)
    }

    pub fn train_epoch(
        &mut self,
        samples: &[MultimodalAffectSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut acc = FusionGrads::zeros();
        for s in samples {
            let (l, g) = self.loss_and_grads(s);
            total_loss += l;
            acc.add_assign(&g);
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                let grad = (gi * inv_n).clamp(-4.0, 4.0);
                *wi = *wi * (1.0 - lr * wd) - lr * grad;
            }
        };
        apply(&mut self.w_txt, &acc.w_txt, weight_decay);
        apply(&mut self.b_txt, &acc.b_txt, 0.0);
        apply(&mut self.w_aud, &acc.w_aud, weight_decay);
        apply(&mut self.b_aud, &acc.b_aud, 0.0);
        apply(&mut self.w_vis, &acc.w_vis, weight_decay);
        apply(&mut self.b_vis, &acc.b_vis, 0.0);
        apply(&mut self.w_q, &acc.w_q, weight_decay);
        apply(&mut self.w_k, &acc.w_k, weight_decay);
        apply(&mut self.w_v, &acc.w_v, weight_decay);
        apply(&mut self.w_o, &acc.w_o, weight_decay);
        apply(&mut self.ln_gamma, &acc.ln_gamma, 0.0);
        apply(&mut self.ln_beta, &acc.ln_beta, 0.0);
        apply(&mut self.w1, &acc.w1, weight_decay);
        apply(&mut self.b1, &acc.b1, 0.0);
        apply(&mut self.w2, &acc.w2, weight_decay);
        apply(&mut self.b2, &acc.b2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total_loss * inv_n
    }
}

pub fn bootstrap_multimodal_affect_dataset() -> Vec<MultimodalAffectSample> {
    let exhausted_voice = AcousticProsodyFeatures {
        rms_energy: 0.16,
        energy_std: 0.12,
        zcr: 0.18,
        pitch_f0_norm: 0.22,
        pitch_f0_std: 0.10,
        voiced_ratio: 0.42,
        pause_ratio: 0.62,
        syllable_rate: 0.22,
        spectral_brightness: 0.20,
        peak_crest: 0.22,
        duration_norm: 0.45,
        breathy_low_energy: 0.88,
    }
    .to_array();
    let bright_voice = AcousticProsodyFeatures {
        rms_energy: 0.78,
        energy_std: 0.64,
        zcr: 0.40,
        pitch_f0_norm: 0.72,
        pitch_f0_std: 0.60,
        voiced_ratio: 0.80,
        pause_ratio: 0.12,
        syllable_rate: 0.66,
        spectral_brightness: 0.76,
        peak_crest: 0.68,
        duration_norm: 0.35,
        breathy_low_energy: 0.06,
    }
    .to_array();
    let tense_voice = AcousticProsodyFeatures {
        rms_energy: 0.65,
        energy_std: 0.72,
        zcr: 0.52,
        pitch_f0_norm: 0.64,
        pitch_f0_std: 0.55,
        voiced_ratio: 0.68,
        pause_ratio: 0.24,
        syllable_rate: 0.84,
        spectral_brightness: 0.65,
        peak_crest: 0.72,
        duration_norm: 0.40,
        breathy_low_energy: 0.22,
    }
    .to_array();
    let calm_voice = AcousticProsodyFeatures::default().to_array();

    let warm_sunset_photo = VisionAffectFeatures {
        mean_luma: 0.62,
        contrast: 0.58,
        saturation: 0.82,
        edge_density: 0.42,
        motion_score: 0.0,
        warm_tone: 0.90,
        cool_tone: 0.18,
        explicit_upload: 1.0,
        aspect_landscape: 0.85,
        night_scene: 0.12,
        vibrant_color: 0.86,
        detail_richness: 0.65,
    }
    .to_array();
    let gloomy_rain_photo = VisionAffectFeatures {
        mean_luma: 0.22,
        contrast: 0.25,
        saturation: 0.18,
        edge_density: 0.30,
        motion_score: 0.0,
        warm_tone: 0.15,
        cool_tone: 0.82,
        explicit_upload: 1.0,
        aspect_landscape: 0.60,
        night_scene: 0.85,
        vibrant_color: 0.14,
        detail_richness: 0.32,
    }
    .to_array();

    vec![
        // 1. 强撑口是心非：嘴上说“我没事挺好的”，但语音极低沉发虚 → 高 mismatch + 高 comfort_need
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("我没事啦，挺好的不用担心"),
            audio_12: Some(exhausted_voice),
            vision_12: None,
            target_valence: -0.58,
            target_arousal: 0.24,
            target_mismatch: 0.92,
            target_comfort: 0.90,
        },
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("还好，习惯了没关系"),
            audio_12: Some(exhausted_voice),
            vision_12: None,
            target_valence: -0.62,
            target_arousal: 0.20,
            target_mismatch: 0.88,
            target_comfort: 0.92,
        },
        // 2. 言行一致的开心语音：开心文本 + 明亮有活力语音 → 低 mismatch + 高 valence/arousal
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("哈哈哈终于通过啦今天太棒了"),
            audio_12: Some(bright_voice),
            vision_12: None,
            target_valence: 0.88,
            target_arousal: 0.84,
            target_mismatch: 0.08,
            target_comfort: 0.10,
        },
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("我没事挺好的，刚睡醒精神着呢"),
            audio_12: Some(bright_voice),
            vision_12: None,
            target_valence: 0.68,
            target_arousal: 0.72,
            target_mismatch: 0.14,
            target_comfort: 0.12,
        },
        // 3. 言行一致的倾诉难过：疲惫难过文本 + 低沉语音 → 低 mismatch + 极高 comfort_need
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("今天加班到头疼，真有点撑不住了"),
            audio_12: Some(exhausted_voice),
            vision_12: None,
            target_valence: -0.78,
            target_arousal: 0.26,
            target_mismatch: 0.14,
            target_comfort: 0.94,
        },
        // 4. 急促焦躁语音 + 强撑短句 → 中高 mismatch + 偏高唤醒
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("行吧没关系就这样"),
            audio_12: Some(tense_voice),
            vision_12: None,
            target_valence: -0.45,
            target_arousal: 0.78,
            target_mismatch: 0.76,
            target_comfort: 0.74,
        },
        // 5. 纯温暖风景照分享（图+文）→ 正向愉悦、低安慰需求
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("看今天的晚霞好漂亮啊"),
            audio_12: None,
            vision_12: Some(warm_sunset_photo),
            target_valence: 0.82,
            target_arousal: 0.65,
            target_mismatch: 0.05,
            target_comfort: 0.08,
        },
        // 6. 深夜昏暗雨夜照 + 简短配文 → 轻微低落、需要温和陪伴
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("刚下班还在下雨"),
            audio_12: None,
            vision_12: Some(gloomy_rain_photo),
            target_valence: -0.35,
            target_arousal: 0.28,
            target_mismatch: 0.08,
            target_comfort: 0.72,
        },
        // 7. 平静日常语音 → 中性、无冲突
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("晚上准备吃点清淡的面条"),
            audio_12: Some(calm_voice),
            vision_12: None,
            target_valence: 0.22,
            target_arousal: 0.38,
            target_mismatch: 0.08,
            target_comfort: 0.18,
        },
        // 8. 纯文本日常（无音视频）→ 无跨模态冲突
        MultimodalAffectSample {
            text_20: encode_multimodal_text_20("今天下午云层挺厚的"),
            audio_12: None,
            vision_12: None,
            target_valence: 0.12,
            target_arousal: 0.30,
            target_mismatch: 0.05,
            target_comfort: 0.15,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multimodal_affect_analytical_gradients_match_finite_differences() {
        let net = NeuralMultimodalAffectFusionNet::init_seeded(99);
        assert_eq!(net.param_count(), MULTIMODAL_AFFECT_PARAM_COUNT);
        let mut sample = bootstrap_multimodal_affect_dataset().remove(0);
        sample.vision_12 = Some(VisionAffectFeatures::default().to_array());
        let (_, g) = net.loss_and_grads(&sample);
        let eps = 1e-5;

        for idx in [0usize, 19, g.w_txt.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w_txt[idx] += eps;
            m.w_txt[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.w_txt[idx] - num).abs() < 1e-5,
                "w_txt[{idx}] analytic={} num={num}",
                g.w_txt[idx]
            );
        }
        for idx in [0usize, 15, g.w_aud.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w_aud[idx] += eps;
            m.w_aud[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.w_aud[idx] - num).abs() < 1e-5,
                "w_aud[{idx}] analytic={} num={num}",
                g.w_aud[idx]
            );
        }
        for idx in [0usize, 17, g.w_k.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w_k[idx] += eps;
            m.w_k[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.w_k[idx] - num).abs() < 1e-5,
                "w_k[{idx}] analytic={} num={num}",
                g.w_k[idx]
            );
        }
        for idx in [0usize, 23, g.w1.len() - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(&sample).0 - m.loss_and_grads(&sample).0) / (2.0 * eps);
            assert!(
                (g.w1[idx] - num).abs() < 1e-5,
                "w1[{idx}] analytic={} num={num}",
                g.w1[idx]
            );
        }
    }

    #[test]
    fn multimodal_affect_detects_stoic_text_with_exhausted_voice_mismatch() {
        let net = NeuralMultimodalAffectFusionNet::bootstrapped(2026_1223);
        let tired_voice = AcousticProsodyFeatures {
            rms_energy: 0.15,
            energy_std: 0.11,
            zcr: 0.18,
            pitch_f0_norm: 0.21,
            pitch_f0_std: 0.09,
            voiced_ratio: 0.40,
            pause_ratio: 0.65,
            syllable_rate: 0.20,
            spectral_brightness: 0.20,
            peak_crest: 0.20,
            duration_norm: 0.45,
            breathy_low_energy: 0.90,
        };
        let bright_voice = AcousticProsodyFeatures {
            rms_energy: 0.80,
            energy_std: 0.66,
            zcr: 0.42,
            pitch_f0_norm: 0.74,
            pitch_f0_std: 0.62,
            voiced_ratio: 0.82,
            pause_ratio: 0.10,
            syllable_rate: 0.68,
            spectral_brightness: 0.78,
            peak_crest: 0.70,
            duration_norm: 0.35,
            breathy_low_energy: 0.05,
        };

        let mismatch_out = net.predict("我没事啦，挺好的不用担心", Some(tired_voice), None);
        let happy_out = net.predict("哈哈哈终于通过啦今天太棒了", Some(bright_voice), None);

        assert!(
            mismatch_out.text_voice_mismatch > 0.68 && mismatch_out.comfort_need > 0.68,
            "expected strong mismatch & comfort need: {mismatch_out:?}"
        );
        assert!(
            mismatch_out.fused_valence < -0.25,
            "expected negative fused valence despite stoic text: {mismatch_out:?}"
        );
        assert!(
            happy_out.text_voice_mismatch < 0.25 && happy_out.fused_valence > 0.55,
            "expected congruent happy affect: {happy_out:?}"
        );
        assert!(
            (mismatch_out.modal_attention_weights[2]).abs() < 1e-9,
            "absent vision modality must receive exact 0 attention weight"
        );
    }
}
