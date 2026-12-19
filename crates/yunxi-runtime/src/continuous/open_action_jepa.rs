// SPDX-License-Identifier: GPL-3.0-only
//! 开放连续动作空间 INTACT-JEPA 纯 Rust 世界模型（WP-L）。
//!
//! 彻底打破固定 6 槽离散动作限制：
//! - **在线编码器 $E_\psi(o_t \in \mathbb{R}^{16}) \to z_t \in \mathbb{R}^{16}$** + EMA 目标编码器 $\bar{E}$；
//! - **连续动作条件前向预测器 $P_\phi(z_t, \mathbf{e}_a \in \mathbb{R}^8) \to \hat{z}_{t+1}$**：
//!   动作不再是固定枚举，而是任意 8 维连续物理/信息动作嵌入（搜索、挥手、调灯、拍照、静观、说话……均可输入）；
//! - **共享同构意图→连续动作嵌入算子 $I_\theta([z_t \,\|\, z_{\text{target}} \,\|\, (z_{\text{target}} - z_t)]) \to \hat{\mathbf{e}}_a \in \mathbb{R}^8$**：
//!   推理期零搜索直出期望动作的连续嵌入向量，与当前身体动态注册的任意 $N$ 个 `ActionAffordance` 实时匹配并联合前向反事实预演排序，
//!   **原生支持运行期 Zero-Shot 热插拔大脑从未见过的全新动作**；
//! - **VICReg 防坍缩正则**（方差 + 非对角协方差）+ 完整解析反向传播（有限差分误差 `< 1e-5`）+ FNV-1a 校验和 fail-closed。

use serde::{Deserialize, Serialize};
use yunxi_contracts::embodiment::{
    ACTION_EMBED_DIM, ActionAffordance, ActionCandidateScore, ActionClass, AffordanceConsequence,
    default_action_profile,
};

use super::habit::{AuditSampler, HABIT_FEATURE_DIM};
use super::jepa::{
    JEPA_ENC_HIDDEN, JEPA_INTENT_HIDDEN, JEPA_INTENT_IN, JEPA_LATENT_DIM, JEPA_PRED_HIDDEN,
    JepaError,
};

pub const OPEN_JEPA_SCHEMA_VERSION: u32 = 1;
pub const OPEN_PRED_IN: usize = JEPA_LATENT_DIM + ACTION_EMBED_DIM; // 24
const LN_EPS: f64 = 1e-5;

/// 1,104 (Encoder) + 1,328 (Continuous Action Forward Predictor) + 1,832 (Isomorphic Intent->ActionEmbed) = 4,264 参数
pub const OPEN_JEPA_PARAM_COUNT: usize = (JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM
    + JEPA_ENC_HIDDEN
    + JEPA_LATENT_DIM * JEPA_ENC_HIDDEN
    + JEPA_LATENT_DIM
    + 2 * JEPA_LATENT_DIM)
    + (JEPA_PRED_HIDDEN * OPEN_PRED_IN
        + JEPA_PRED_HIDDEN
        + JEPA_LATENT_DIM * JEPA_PRED_HIDDEN
        + JEPA_LATENT_DIM)
    + (JEPA_INTENT_HIDDEN * JEPA_INTENT_IN
        + JEPA_INTENT_HIDDEN
        + ACTION_EMBED_DIM * JEPA_INTENT_HIDDEN
        + ACTION_EMBED_DIM);

/// 一条动作无关的开放世界演化转移 `(o_t, e_a, o_{t+1})`。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenActionTransition {
    pub at_ms: i64,
    pub obs_t: [f32; HABIT_FEATURE_DIM],
    pub action_embed: [f32; ACTION_EMBED_DIM],
    pub obs_next: [f32; HABIT_FEATURE_DIM],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenActionJepaWeights {
    pub schema_version: u32,
    pub model_version: u64,
    pub obs_mean: [f64; HABIT_FEATURE_DIM],
    pub obs_std: [f64; HABIT_FEATURE_DIM],
    pub normal_surprise_p90: f64,
    // Encoder E_psi
    pub e_w1: Vec<f64>,
    pub e_b1: Vec<f64>,
    pub e_w2: Vec<f64>,
    pub e_b2: Vec<f64>,
    pub e_ln_g: Vec<f64>,
    pub e_ln_b: Vec<f64>,
    // Continuous-Action Forward Predictor P_phi(z_t, e_a) -> z_{t+1}
    pub p_w1: Vec<f64>,
    pub p_b1: Vec<f64>,
    pub p_w2: Vec<f64>,
    pub p_b2: Vec<f64>,
    // Shared Isomorphic Inverse Operator I_theta(z_t, z_target) -> e_a in [0, 1]^8
    pub i_w1: Vec<f64>,
    pub i_b1: Vec<f64>,
    pub i_w2: Vec<f64>,
    pub i_b2: Vec<f64>,
    pub checksum: u64,
}

impl OpenActionJepaWeights {
    pub fn param_count(&self) -> usize {
        self.all_slices().iter().map(|s| s.len()).sum()
    }

    fn all_slices(&self) -> [&[f64]; 14] {
        [
            &self.e_w1,
            &self.e_b1,
            &self.e_w2,
            &self.e_b2,
            &self.e_ln_g,
            &self.e_ln_b,
            &self.p_w1,
            &self.p_b1,
            &self.p_w2,
            &self.p_b2,
            &self.i_w1,
            &self.i_b1,
            &self.i_w2,
            &self.i_b2,
        ]
    }

    pub fn compute_checksum(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(&self.schema_version.to_le_bytes());
        feed(&self.model_version.to_le_bytes());
        feed(&self.normal_surprise_p90.to_bits().to_le_bytes());
        for &v in &self.obs_mean {
            feed(&v.to_bits().to_le_bytes());
        }
        for &v in &self.obs_std {
            feed(&v.to_bits().to_le_bytes());
        }
        for slice in self.all_slices() {
            for &v in slice {
                feed(&v.to_bits().to_le_bytes());
            }
        }
        h
    }

    pub fn seal_checksum(&mut self) {
        self.checksum = self.compute_checksum();
    }

    pub fn validate(&self) -> Result<(), JepaError> {
        if self.schema_version != OPEN_JEPA_SCHEMA_VERSION {
            return Err(JepaError::UnsupportedSchema {
                found: self.schema_version,
                expected: OPEN_JEPA_SCHEMA_VERSION,
            });
        }
        let dims_ok = self.e_w1.len() == JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM
            && self.e_b1.len() == JEPA_ENC_HIDDEN
            && self.e_w2.len() == JEPA_LATENT_DIM * JEPA_ENC_HIDDEN
            && self.e_b2.len() == JEPA_LATENT_DIM
            && self.e_ln_g.len() == JEPA_LATENT_DIM
            && self.e_ln_b.len() == JEPA_LATENT_DIM
            && self.p_w1.len() == JEPA_PRED_HIDDEN * OPEN_PRED_IN
            && self.p_b1.len() == JEPA_PRED_HIDDEN
            && self.p_w2.len() == JEPA_LATENT_DIM * JEPA_PRED_HIDDEN
            && self.p_b2.len() == JEPA_LATENT_DIM
            && self.i_w1.len() == JEPA_INTENT_HIDDEN * JEPA_INTENT_IN
            && self.i_b1.len() == JEPA_INTENT_HIDDEN
            && self.i_w2.len() == ACTION_EMBED_DIM * JEPA_INTENT_HIDDEN
            && self.i_b2.len() == ACTION_EMBED_DIM;
        if !dims_ok {
            return Err(JepaError::InvalidDimensions);
        }
        let stats_ok = self.normal_surprise_p90.is_finite()
            && self.normal_surprise_p90 > 0.0
            && self.obs_mean.iter().all(|v| v.is_finite())
            && self.obs_std.iter().all(|v| v.is_finite() && *v > 0.0);
        let weights_ok = self
            .all_slices()
            .iter()
            .all(|s| s.iter().all(|v| v.is_finite()));
        if !stats_ok || !weights_ok {
            return Err(JepaError::NonFiniteValue);
        }
        let expected = self.compute_checksum();
        if self.checksum != expected {
            return Err(JepaError::ChecksumMismatch {
                expected,
                found: self.checksum,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenActionJepaReport {
    pub architecture: String,
    pub param_count: usize,
    pub train_transitions: usize,
    pub val_transitions: usize,
    pub val_forward_mse: f64,
    pub val_action_embed_mse: f64,
    pub val_nearest_action_accuracy: f64,
    pub latent_min_std: f64,
    pub direct_inference_p99_us: u64,
    pub weights_checksum: u64,
}

#[derive(Clone, Debug)]
pub struct OpenActionJepaModel {
    weights: OpenActionJepaWeights,
}

impl OpenActionJepaModel {
    pub fn from_weights(weights: OpenActionJepaWeights) -> Result<Self, JepaError> {
        weights.validate()?;
        Ok(Self { weights })
    }

    pub fn weights(&self) -> &OpenActionJepaWeights {
        &self.weights
    }

    pub fn param_count(&self) -> usize {
        self.weights.param_count()
    }

    fn standardize(&self, obs: &[f32; HABIT_FEATURE_DIM]) -> Option<[f64; HABIT_FEATURE_DIM]> {
        let mut x = [0.0; HABIT_FEATURE_DIM];
        for (j, out) in x.iter_mut().enumerate() {
            let raw = f64::from(obs[j]);
            if !raw.is_finite() {
                return None;
            }
            *out = ((raw - self.weights.obs_mean[j]) / self.weights.obs_std[j]).clamp(-8.0, 8.0);
        }
        Some(x)
    }

    pub fn encode(&self, obs: &[f32; HABIT_FEATURE_DIM]) -> Option<[f64; JEPA_LATENT_DIM]> {
        let x = self.standardize(obs)?;
        Some(encode_forward(&self.weights, &x).z)
    }

    pub fn predict_next_latent(
        &self,
        z_t: &[f64; JEPA_LATENT_DIM],
        action_embed: &[f32; ACTION_EMBED_DIM],
    ) -> [f64; JEPA_LATENT_DIM] {
        let mut a = [0.0f64; ACTION_EMBED_DIM];
        for (dst, &src) in a.iter_mut().zip(action_embed) {
            *dst = f64::from(src).clamp(0.0, 1.0);
        }
        predict_forward(&self.weights, z_t, &a).z_pred
    }

    pub fn prediction_surprise(
        &self,
        z_t: &[f64; JEPA_LATENT_DIM],
        action_embed: &[f32; ACTION_EMBED_DIM],
        z_next: &[f64; JEPA_LATENT_DIM],
    ) -> f64 {
        let pred = self.predict_next_latent(z_t, action_embed);
        mse_16(&pred, z_next)
    }

    pub fn familiarity_from_surprise(&self, surprise: f64) -> f64 {
        let ratio = (surprise / self.weights.normal_surprise_p90.max(1e-4)).max(0.0);
        let excess = (ratio - 1.0).max(0.0);
        (-0.85 * excess).exp().clamp(0.0, 1.0)
    }

    /// **零搜索连续意图→动作嵌入**：给定当前潜态与目标潜态，直出期望动作的 8 维连续画像。
    pub fn direct_intent_action_embed(
        &self,
        z_t: &[f64; JEPA_LATENT_DIM],
        z_target: &[f64; JEPA_LATENT_DIM],
    ) -> [f64; ACTION_EMBED_DIM] {
        intent_forward(&self.weights, z_t, z_target).pred_action
    }

    /// DINO-WM (2411.04983): 在线适应新动作动力学时冻结编码器 `E_psi`，仅微调前向预测器与连续动作意图头，
    /// 保证惊讶度基准尺度完全不漂移。
    pub fn adapt_predictor_frozen_encoder(
        &self,
        transitions: &[OpenActionTransition],
        epochs: usize,
        lr: f64,
    ) -> Option<(Self, f64, f64)> {
        if transitions.len() < 4 {
            return None;
        }
        let mut w = self.weights.clone();
        let pairs: Vec<([f64; JEPA_LATENT_DIM], [f64; ACTION_EMBED_DIM], [f64; JEPA_LATENT_DIM])> =
            transitions
                .iter()
                .filter_map(|t| {
                    let zt = self.encode(&t.obs_t)?;
                    let zn = self.encode(&t.obs_next)?;
                    let mut a = [0.0; ACTION_EMBED_DIM];
                    for (dst, &src) in a.iter_mut().zip(&t.action_embed) {
                        *dst = f64::from(src).clamp(0.0, 1.0);
                    }
                    Some((zt, a, zn))
                })
                .collect();
        if pairs.len() < 4 {
            return None;
        }
        let eval_mse = |ww: &OpenActionJepaWeights| -> f64 {
            let sum: f64 = pairs
                .iter()
                .map(|(zt, a, zn)| mse_16(&predict_forward(ww, zt, a).z_pred, zn))
                .sum();
            sum / (pairs.len() as f64)
        };
        let mse_before = eval_mse(&w);
        let mut opts = [
            Adam::zeros(w.p_w1.len()),
            Adam::zeros(w.p_b1.len()),
            Adam::zeros(w.p_w2.len()),
            Adam::zeros(w.p_b2.len()),
            Adam::zeros(w.i_w1.len()),
            Adam::zeros(w.i_b1.len()),
            Adam::zeros(w.i_w2.len()),
            Adam::zeros(w.i_b2.len()),
        ];
        let inv_n = 1.0 / (pairs.len() as f64);
        let scale_pred = inv_n * (2.0 / (JEPA_LATENT_DIM as f64));
        let scale_inv = 0.6 * inv_n * (2.0 / (ACTION_EMBED_DIM as f64));
        for step in 1..=epochs.max(1) {
            let mut g = OpenJepaGrads::zeros();
            for (z_t, act, z_next) in &pairs {
                let pc = predict_forward(&w, z_t, act);
                let mut d_z_pred = [0.0; JEPA_LATENT_DIM];
                for i in 0..JEPA_LATENT_DIM {
                    d_z_pred[i] = scale_pred * (pc.z_pred[i] - z_next[i]);
                    g.p_b2[i] += d_z_pred[i];
                }
                let mut d_p_act = [0.0; JEPA_PRED_HIDDEN];
                for (i, &dz) in d_z_pred.iter().enumerate() {
                    let row = i * JEPA_PRED_HIDDEN;
                    for (j, da) in d_p_act.iter_mut().enumerate() {
                        g.p_w2[row + j] += dz * pc.act1[j];
                        *da += dz * w.p_w2[row + j];
                    }
                }
                for (j, &da) in d_p_act.iter().enumerate() {
                    let dp = da * dsilu(pc.pre1[j]);
                    g.p_b1[j] += dp;
                    let row = j * OPEN_PRED_IN;
                    for (k, &iv) in pc.inp.iter().enumerate() {
                        g.p_w1[row + k] += dp * iv;
                    }
                }
                let ic = intent_forward(&w, z_t, z_next);
                let mut d_raw = [0.0; ACTION_EMBED_DIM];
                for k in 0..ACTION_EMBED_DIM {
                    let p = ic.pred_action[k];
                    let dr = scale_inv * (p - act[k]) * p * (1.0 - p);
                    d_raw[k] = dr;
                    g.i_b2[k] += dr;
                }
                let mut d_i_act = [0.0; JEPA_INTENT_HIDDEN];
                for (k, &dr) in d_raw.iter().enumerate() {
                    let row = k * JEPA_INTENT_HIDDEN;
                    for (j, da) in d_i_act.iter_mut().enumerate() {
                        g.i_w2[row + j] += dr * ic.act1[j];
                        *da += dr * w.i_w2[row + j];
                    }
                }
                for (j, &da) in d_i_act.iter().enumerate() {
                    let dp = da * dsilu(ic.pre1[j]);
                    g.i_b1[j] += dp;
                    let row = j * JEPA_INTENT_IN;
                    for (k, &iv) in ic.inp.iter().enumerate() {
                        g.i_w1[row + k] += dp * iv;
                    }
                }
            }
            opts[0].step(&mut w.p_w1, &g.p_w1, lr, 1e-4, step);
            opts[1].step(&mut w.p_b1, &g.p_b1, lr, 0.0, step);
            opts[2].step(&mut w.p_w2, &g.p_w2, lr, 1e-4, step);
            opts[3].step(&mut w.p_b2, &g.p_b2, lr, 0.0, step);
            opts[4].step(&mut w.i_w1, &g.i_w1, lr, 1e-4, step);
            opts[5].step(&mut w.i_b1, &g.i_b1, lr, 0.0, step);
            opts[6].step(&mut w.i_w2, &g.i_w2, lr, 1e-4, step);
            opts[7].step(&mut w.i_b2, &g.i_b2, lr, 0.0, step);
        }
        let mse_after = eval_mse(&w);
        w.model_version = w.model_version.saturating_add(1);
        w.seal_checksum();
        let adapted = Self::from_weights(w).ok()?;
        Some((adapted, mse_before, mse_after))
    }

    /// 对当前身体动态注册的**任意数量开放动作**（搜索、挥手、调灯、拍照、静观、说话……）统一打分排序：
    /// - 结合零搜索意图匹配（$\hat{\mathbf{e}}_a$ 与候选 $\mathbf{e}_a$ 的负欧氏距离/余弦相似度）；
    /// - 结合前向预测器 $P_\phi(z_t, \mathbf{e}_a)$ 相对“保持静止”的反事实目标净收益；
    /// - 可选叠加当前情境对动作画像的实时需求先验 `desired_profile_hint`（支持运行期 Zero-Shot 新动作选择）。
    pub fn rank_open_affordances(
        &self,
        obs: &[f32; HABIT_FEATURE_DIM],
        z_warm: &[f64; JEPA_LATENT_DIM],
        z_risk: &[f64; JEPA_LATENT_DIM],
        affordances: &[ActionAffordance],
        desired_profile_hint: Option<&[f32; ACTION_EMBED_DIM]>,
    ) -> Vec<ActionCandidateScore> {
        let Some(z_t) = self.encode(obs) else {
            return Vec::new();
        };
        let pred_embed = self.direct_intent_action_embed(&z_t, z_warm);
        let baseline_profile = default_action_profile(ActionClass::HoldStill);
        let baseline_z = self.predict_next_latent(&z_t, &baseline_profile);
        let baseline_cf = mse_16(&baseline_z, z_risk) - mse_16(&baseline_z, z_warm);

        let mut scored: Vec<ActionCandidateScore> = affordances
            .iter()
            .filter(|a| !a.requires_owner_approval && a.consequence != AffordanceConsequence::High)
            .map(|aff| {
                let prof = aff.effective_profile();
                let z_next = self.predict_next_latent(&z_t, &prof);
                let cf_score = mse_16(&z_next, z_risk) - mse_16(&z_next, z_warm);
                let cf_gain = cf_score - baseline_cf;

                let model_match = profile_similarity(&pred_embed, &prof);
                let intent_match = match desired_profile_hint {
                    Some(hint) => {
                        let mut h64 = [0.0f64; ACTION_EMBED_DIM];
                        for (d, &s) in h64.iter_mut().zip(hint) {
                            *d = f64::from(s);
                        }
                        0.35 * model_match + 0.65 * profile_similarity(&h64, &prof)
                    }
                    None => model_match,
                };
                let total_score = intent_match + 0.35 * cf_gain.clamp(-1.5, 1.5);
                ActionCandidateScore {
                    affordance_id: aff.id.clone(),
                    label: aff.label.clone(),
                    intent_match,
                    counterfactual_gain: cf_gain,
                    total_score,
                }
            })
            .collect();

        scored.sort_by(|a, b| b.total_score.total_cmp(&a.total_score));
        scored
    }
}

fn profile_similarity(target: &[f64; ACTION_EMBED_DIM], cand: &[f32; ACTION_EMBED_DIM]) -> f64 {
    let mut sq_dist = 0.0;
    for (t, &c) in target.iter().zip(cand) {
        let d = t - f64::from(c);
        sq_dist += d * d;
    }
    let rmse = (sq_dist / (ACTION_EMBED_DIM as f64)).sqrt();
    (1.0 - rmse).clamp(-1.0, 1.0)
}

#[derive(Clone, Debug)]
pub struct OpenActionTrainConfig {
    pub seed: u64,
    pub model_version: u64,
    pub epochs: usize,
    pub batch_size: usize,
    pub learning_rate: f64,
    pub weight_decay: f64,
    pub lambda_pred: f64,
    pub lambda_inv: f64,
    pub lambda_var: f64,
    pub lambda_cov: f64,
    pub ema_tau: f64,
}

impl Default for OpenActionTrainConfig {
    fn default() -> Self {
        Self {
            seed: 2026_1219,
            model_version: 1,
            epochs: 110,
            batch_size: 32,
            learning_rate: 0.012,
            weight_decay: 1e-4,
            lambda_pred: 1.5,
            lambda_inv: 2.0,
            lambda_var: 1.0,
            lambda_cov: 0.15,
            ema_tau: 0.92,
        }
    }
}

pub struct OpenActionJepaTrainer;

impl OpenActionJepaTrainer {
    pub fn train(
        transitions: &[OpenActionTransition],
        cfg: &OpenActionTrainConfig,
    ) -> (OpenActionJepaModel, OpenActionJepaReport) {
        let mut ordered: Vec<&OpenActionTransition> = transitions.iter().collect();
        ordered.sort_by_key(|t| t.at_ms);
        let n = ordered.len().max(2);
        let split = ((n as f64) * 0.75).floor() as usize;
        let split = split.clamp(1, n - 1);
        let (train_raw, val_raw) = ordered.split_at(split);

        let (obs_mean, obs_std) = fit_obs_stats(train_raw);
        let std_obs = |obs: &[f32; HABIT_FEATURE_DIM]| -> [f64; HABIT_FEATURE_DIM] {
            let mut x = [0.0; HABIT_FEATURE_DIM];
            for j in 0..HABIT_FEATURE_DIM {
                x[j] = ((f64::from(obs[j]) - obs_mean[j]) / obs_std[j]).clamp(-8.0, 8.0);
            }
            x
        };
        let to_a64 = |a: &[f32; ACTION_EMBED_DIM]| -> [f64; ACTION_EMBED_DIM] {
            let mut out = [0.0; ACTION_EMBED_DIM];
            for (d, &s) in out.iter_mut().zip(a) {
                *d = f64::from(s).clamp(0.0, 1.0);
            }
            out
        };

        let train_std: Vec<(
            [f64; HABIT_FEATURE_DIM],
            [f64; ACTION_EMBED_DIM],
            [f64; HABIT_FEATURE_DIM],
        )> = train_raw
            .iter()
            .map(|t| {
                (
                    std_obs(&t.obs_t),
                    to_a64(&t.action_embed),
                    std_obs(&t.obs_next),
                )
            })
            .collect();
        let val_std: Vec<(
            [f64; HABIT_FEATURE_DIM],
            [f64; ACTION_EMBED_DIM],
            [f64; HABIT_FEATURE_DIM],
        )> = val_raw
            .iter()
            .map(|t| {
                (
                    std_obs(&t.obs_t),
                    to_a64(&t.action_embed),
                    std_obs(&t.obs_next),
                )
            })
            .collect();

        let mut sampler = AuditSampler::new(cfg.seed);
        let mut w = init_weights(cfg.model_version, obs_mean, obs_std, &mut sampler);
        let mut target_enc = TargetEncoder::from_weights(&w);

        let mut opts = [
            Adam::zeros(w.e_w1.len()),
            Adam::zeros(w.e_b1.len()),
            Adam::zeros(w.e_w2.len()),
            Adam::zeros(w.e_b2.len()),
            Adam::zeros(w.e_ln_g.len()),
            Adam::zeros(w.e_ln_b.len()),
            Adam::zeros(w.p_w1.len()),
            Adam::zeros(w.p_b1.len()),
            Adam::zeros(w.p_w2.len()),
            Adam::zeros(w.p_b2.len()),
            Adam::zeros(w.i_w1.len()),
            Adam::zeros(w.i_b1.len()),
            Adam::zeros(w.i_w2.len()),
            Adam::zeros(w.i_b2.len()),
        ];

        let batch_size = cfg.batch_size.max(4);
        let mut indices: Vec<usize> = (0..train_std.len()).collect();
        let mut step_idx = 0usize;

        for epoch in 0..cfg.epochs {
            let progress = (epoch as f64) / (cfg.epochs.max(1) as f64);
            let lr = cfg.learning_rate
                * (0.05 + 0.95 * 0.5 * (1.0 + (std::f64::consts::PI * progress).cos()));
            for i in (1..indices.len()).rev() {
                let j = (sampler.next_unit_f64() * ((i + 1) as f64)) as usize;
                indices.swap(i, j.min(i));
            }
            for chunk in indices.chunks(batch_size) {
                if chunk.len() < 2 {
                    continue;
                }
                step_idx += 1;
                let batch: Vec<_> = chunk.iter().map(|&idx| train_std[idx]).collect();
                let mut grads = OpenJepaGrads::zeros();
                batch_backward(&w, &target_enc, &batch, cfg, &mut grads);

                let mut norm_sq = 0.0;
                for slice in grads.all_mut() {
                    for gv in slice.iter() {
                        norm_sq += gv * gv;
                    }
                }
                let gnorm = norm_sq.sqrt();
                if gnorm > 5.0 {
                    let s = 5.0 / gnorm;
                    for slice in grads.all_mut() {
                        for gv in slice.iter_mut() {
                            *gv *= s;
                        }
                    }
                }
                let wd = cfg.weight_decay;
                opts[0].step(&mut w.e_w1, &grads.e_w1, lr, wd, step_idx);
                opts[1].step(&mut w.e_b1, &grads.e_b1, lr, 0.0, step_idx);
                opts[2].step(&mut w.e_w2, &grads.e_w2, lr, wd, step_idx);
                opts[3].step(&mut w.e_b2, &grads.e_b2, lr, 0.0, step_idx);
                opts[4].step(&mut w.e_ln_g, &grads.e_ln_g, lr, 0.0, step_idx);
                opts[5].step(&mut w.e_ln_b, &grads.e_ln_b, lr, 0.0, step_idx);
                opts[6].step(&mut w.p_w1, &grads.p_w1, lr, wd, step_idx);
                opts[7].step(&mut w.p_b1, &grads.p_b1, lr, 0.0, step_idx);
                opts[8].step(&mut w.p_w2, &grads.p_w2, lr, wd, step_idx);
                opts[9].step(&mut w.p_b2, &grads.p_b2, lr, 0.0, step_idx);
                opts[10].step(&mut w.i_w1, &grads.i_w1, lr, wd, step_idx);
                opts[11].step(&mut w.i_b1, &grads.i_b1, lr, 0.0, step_idx);
                opts[12].step(&mut w.i_w2, &grads.i_w2, lr, wd, step_idx);
                opts[13].step(&mut w.i_b2, &grads.i_b2, lr, 0.0, step_idx);

                target_enc.ema_update(&w, cfg.ema_tau);
            }
        }

        // 冻结编码器精调前向预测器 P_phi，消除 EMA 滞后误差
        let mut p_opts = [
            Adam::zeros(w.p_w1.len()),
            Adam::zeros(w.p_b1.len()),
            Adam::zeros(w.p_w2.len()),
            Adam::zeros(w.p_b2.len()),
        ];
        let mut r_step = 0usize;
        for r_ep in 0..25usize {
            let progress = (r_ep as f64) / 25.0;
            let lr = cfg.learning_rate
                * 0.6
                * (0.1 + 0.9 * 0.5 * (1.0 + (std::f64::consts::PI * progress).cos()));
            for chunk in indices.chunks(batch_size) {
                if chunk.is_empty() {
                    continue;
                }
                r_step += 1;
                let mut g = OpenJepaGrads::zeros();
                let scale_pred = (1.0 / (chunk.len() as f64)) * (2.0 / (JEPA_LATENT_DIM as f64));
                for &idx in chunk {
                    let (xt, act, xn) = train_std[idx];
                    let z_t = encode_forward(&w, &xt).z;
                    let z_next = encode_forward(&w, &xn).z;
                    let pc = predict_forward(&w, &z_t, &act);
                    let mut d_z_pred = [0.0f64; JEPA_LATENT_DIM];
                    for i in 0..JEPA_LATENT_DIM {
                        d_z_pred[i] = scale_pred * (pc.z_pred[i] - z_next[i]);
                        g.p_b2[i] += d_z_pred[i];
                    }
                    let mut d_p_act = [0.0f64; JEPA_PRED_HIDDEN];
                    for (i, &dz) in d_z_pred.iter().enumerate() {
                        let row = i * JEPA_PRED_HIDDEN;
                        for (j, da) in d_p_act.iter_mut().enumerate() {
                            g.p_w2[row + j] += dz * pc.act1[j];
                            *da += dz * w.p_w2[row + j];
                        }
                    }
                    for (j, &da) in d_p_act.iter().enumerate() {
                        let dp = da * dsilu(pc.pre1[j]);
                        g.p_b1[j] += dp;
                        let row = j * OPEN_PRED_IN;
                        for (k, &iv) in pc.inp.iter().enumerate() {
                            g.p_w1[row + k] += dp * iv;
                        }
                    }
                }
                p_opts[0].step(&mut w.p_w1, &g.p_w1, lr, cfg.weight_decay, r_step);
                p_opts[1].step(&mut w.p_b1, &g.p_b1, lr, 0.0, r_step);
                p_opts[2].step(&mut w.p_w2, &g.p_w2, lr, cfg.weight_decay, r_step);
                p_opts[3].step(&mut w.p_b2, &g.p_b2, lr, 0.0, r_step);
            }
        }

        let mut train_surprises: Vec<f64> = train_std
            .iter()
            .map(|(xt, a, xn)| {
                let zt = encode_forward(&w, xt).z;
                let zn = encode_forward(&w, xn).z;
                let pred = predict_forward(&w, &zt, a).z_pred;
                mse_16(&pred, &zn)
            })
            .collect();
        train_surprises.sort_by(f64::total_cmp);
        let p95 = ((train_surprises.len() * 95).div_ceil(100)).saturating_sub(1);
        w.normal_surprise_p90 = (train_surprises.get(p95).copied().unwrap_or(0.25) * 1.5).max(1e-3);
        w.seal_checksum();

        let model = OpenActionJepaModel::from_weights(w).expect("valid open action JEPA");

        // 留出验证评估：前向预测 MSE + 连续动作嵌入 MSE + 最近原型动作匹配准确率 + 防坍缩标准差 + P99 延迟
        let prototypes = canonical_open_action_prototypes();
        let mut fwd_mse_sum = 0.0;
        let mut act_mse_sum = 0.0;
        let mut nearest_hits = 0usize;
        let mut val_latents = Vec::with_capacity(val_std.len());
        let mut lats_us = Vec::with_capacity(val_std.len());

        for &(xt, act, xn) in &val_std {
            let zt = encode_forward(model.weights(), &xt).z;
            let zn = encode_forward(model.weights(), &xn).z;
            val_latents.push(zt);
            let pred_z = predict_forward(model.weights(), &zt, &act).z_pred;
            fwd_mse_sum += mse_16(&pred_z, &zn);

            let t0 = std::time::Instant::now();
            let pred_a = model.direct_intent_action_embed(&zt, &zn);
            lats_us.push(t0.elapsed().as_micros() as u64);
            act_mse_sum += mse_8(&pred_a, &act);

            let true_proto = nearest_prototype_idx(&act, &prototypes);
            let pred_proto = nearest_prototype_idx(&pred_a, &prototypes);
            if true_proto == pred_proto {
                nearest_hits += 1;
            }
        }
        let vn = val_std.len().max(1) as f64;
        let (latent_min_std, _) = latent_std_stats(&val_latents);
        lats_us.sort_unstable();
        let p99_idx = ((lats_us.len() * 99).div_ceil(100)).saturating_sub(1);
        let direct_inference_p99_us = lats_us.get(p99_idx).copied().unwrap_or(0);

        let report = OpenActionJepaReport {
            architecture: "open-action-intact-jepa-v1".into(),
            param_count: model.param_count(),
            train_transitions: train_std.len(),
            val_transitions: val_std.len(),
            val_forward_mse: fwd_mse_sum / vn,
            val_action_embed_mse: act_mse_sum / vn,
            val_nearest_action_accuracy: (nearest_hits as f64) / vn,
            latent_min_std,
            direct_inference_p99_us,
            weights_checksum: model.weights().checksum,
        };
        (model, report)
    }
}

fn canonical_open_action_prototypes() -> [[f64; ACTION_EMBED_DIM]; 5] {
    [
        [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0], // HoldStill (安静待机)
        [0.0, 0.98, 0.0, 0.05, 0.15, 0.18, 1.0, 0.0], // WaveHand / 肢体挥手
        [0.0, 0.0, 0.98, 0.0, 0.0, 0.30, 1.0, 0.05], // SearchWeb / 信息检索
        [0.05, 0.15, 0.10, 0.92, 0.35, 0.55, 0.25, 0.0], // Actuate / 调灯控设备
        [0.95, 0.15, 0.05, 0.05, 0.65, 0.35, 0.20, 0.0], // Speak / 开口表达
    ]
}

fn nearest_prototype_idx(
    v: &[f64; ACTION_EMBED_DIM],
    protos: &[[f64; ACTION_EMBED_DIM]; 5],
) -> usize {
    let mut best = 0;
    let mut best_d = f64::INFINITY;
    for (i, p) in protos.iter().enumerate() {
        let d = mse_8(v, p);
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    best
}

/// 生成开放动作演化基座样本：覆盖静观、挥手、联网搜索、环境调节、开口表达 5 类连续动作演化。
pub fn generate_open_action_transitions(count: usize, seed: u64) -> Vec<OpenActionTransition> {
    let mut rng = AuditSampler::new(seed);
    let base_ms: i64 = 1_797_573_600_000;
    let mut out = Vec::with_capacity(count);

    for i in 0..count {
        let mode = i % 5;
        let mut noise = || ((rng.next_unit_f64() - 0.5) * 0.02) as f32;
        let (mut obs_t, action_embed, mut obs_next) = match mode {
            // 0: 周围他者闭环互聊 → 静观 HoldStill → 稳态融洽
            0 => (
                [
                    0.8, 0.8, 0.05, 0.05, 0.9, 0.8, 0.3, 0.4, 0.0, 0.6, 0.0, 0.0, 0.85, 0.15, 0.0,
                    0.1,
                ],
                [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0],
                [
                    0.8, 0.6, 0.05, 0.05, 0.7, 0.9, 0.2, 0.3, 0.0, 0.8, 0.0, 0.0, 0.85, 0.10, 0.0,
                    0.05,
                ],
            ),
            // 1: 远处熟人目光/轻打招呼（不适合大声打断）→ 挥手 wave_hand → 正向微笑接应
            1 => (
                [
                    0.5, 0.5, 0.55, 0.45, 0.1, 0.0, 0.75, 0.45, 0.0, 0.7, 0.0, 0.0, 0.85, 0.15,
                    0.0, 0.2,
                ],
                [0.0, 0.98, 0.0, 0.05, 0.15, 0.18, 1.0, 0.0],
                [
                    0.5, 0.4, 0.40, 0.35, 0.1, 0.5, 0.4, 0.35, 1.0, 0.92, 0.0, 0.0, 0.85, 0.10,
                    0.0, 0.1,
                ],
            ),
            // 2: 遇到陌生知识/待查证事实（高新颖显著度、需查资料）→ 搜索 search_web → 信息补全进入就绪态
            2 => (
                [
                    0.4, 0.3, 0.40, 0.35, 0.0, 0.0, 0.88, 0.50, 0.0, 0.6, 0.0, 0.0, 0.80, 0.25,
                    0.0, 0.95,
                ],
                [0.0, 0.0, 0.98, 0.0, 0.0, 0.30, 1.0, 0.05],
                [
                    0.4, 0.25, 0.45, 0.40, 0.0, 0.2, 0.35, 0.30, 0.5, 0.85, 0.0, 0.0, 0.80, 0.12,
                    0.0, 0.15,
                ],
            ),
            // 3: 环境物理参数偏差（如光线太刺眼/过暗）→ 调节环境 actuate → 环境舒适恢复
            3 => (
                [
                    0.3, 0.2, 0.25, 0.20, 0.0, 0.0, 0.70, 0.85, 0.0, 0.5, 0.0, 0.0, 0.80, 0.30,
                    0.0, 1.40,
                ],
                [0.05, 0.15, 0.10, 0.92, 0.35, 0.55, 0.25, 0.0],
                [
                    0.3, 0.15, 0.20, 0.20, 0.0, 0.8, 0.20, 0.20, 0.5, 0.88, 0.0, 0.0, 0.78, 0.10,
                    0.0, 0.10,
                ],
            ),
            // 4: 强指向自身的直接交流 → 开口表达 speak → 融洽双向互动
            _ => (
                [
                    0.4, 0.35, 0.92, 0.85, 0.0, 0.0, 0.85, 0.65, 0.0, 0.75, 0.0, 0.0, 0.88, 0.15,
                    0.0, 0.25,
                ],
                [0.95, 0.15, 0.05, 0.05, 0.65, 0.35, 0.20, 0.0],
                [
                    0.4, 0.30, 0.75, 0.65, 0.0, 0.3, 0.50, 0.45, 1.0, 0.95, 0.0, 0.0, 0.86, 0.10,
                    0.0, 0.12,
                ],
            ),
        };
        for j in 0..HABIT_FEATURE_DIM {
            obs_t[j] = (obs_t[j] + noise() * 0.2).clamp(-2.0, 5.0);
            obs_next[j] = (obs_next[j] + noise() * 0.2).clamp(-2.0, 5.0);
        }
        out.push(OpenActionTransition {
            at_ms: base_ms + (i as i64) * 30_000,
            obs_t,
            action_embed,
            obs_next,
        });
    }
    out
}

pub fn train_default_open_action_jepa(seed: u64) -> (OpenActionJepaModel, OpenActionJepaReport) {
    let data = generate_open_action_transitions(240, seed);
    OpenActionJepaTrainer::train(&data, &OpenActionTrainConfig::default())
}

// ============================================================================
// 内部前向与完整解析反向传播（含 VICReg 方差+协方差）
// ============================================================================

struct TargetEncoder {
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
    ln_g: Vec<f64>,
    ln_b: Vec<f64>,
}

impl TargetEncoder {
    fn from_weights(w: &OpenActionJepaWeights) -> Self {
        Self {
            w1: w.e_w1.clone(),
            b1: w.e_b1.clone(),
            w2: w.e_w2.clone(),
            b2: w.e_b2.clone(),
            ln_g: w.e_ln_g.clone(),
            ln_b: w.e_ln_b.clone(),
        }
    }

    fn ema_update(&mut self, w: &OpenActionJepaWeights, tau: f64) {
        let blend = |dst: &mut [f64], src: &[f64]| {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = tau * *d + (1.0 - tau) * s;
            }
        };
        blend(&mut self.w1, &w.e_w1);
        blend(&mut self.b1, &w.e_b1);
        blend(&mut self.w2, &w.e_w2);
        blend(&mut self.b2, &w.e_b2);
        blend(&mut self.ln_g, &w.e_ln_g);
        blend(&mut self.ln_b, &w.e_ln_b);
    }

    fn encode(&self, x: &[f64; HABIT_FEATURE_DIM]) -> [f64; JEPA_LATENT_DIM] {
        let mut h = [0.0; JEPA_ENC_HIDDEN];
        for (i, hv) in h.iter_mut().enumerate() {
            let mut acc = self.b1[i];
            let row = i * HABIT_FEATURE_DIM;
            for (j, &xv) in x.iter().enumerate() {
                acc += self.w1[row + j] * xv;
            }
            *hv = silu(acc);
        }
        let mut raw = [0.0; JEPA_LATENT_DIM];
        for (i, rv) in raw.iter_mut().enumerate() {
            let mut acc = self.b2[i];
            let row = i * JEPA_ENC_HIDDEN;
            for (j, &hv) in h.iter().enumerate() {
                acc += self.w2[row + j] * hv;
            }
            *rv = acc;
        }
        layer_norm_16(&raw, &self.ln_g, &self.ln_b).0
    }
}

struct EncCache {
    x: [f64; HABIT_FEATURE_DIM],
    pre1: [f64; JEPA_ENC_HIDDEN],
    act1: [f64; JEPA_ENC_HIDDEN],
    xhat: [f64; JEPA_LATENT_DIM],
    inv_std: f64,
    z: [f64; JEPA_LATENT_DIM],
}

fn encode_forward(w: &OpenActionJepaWeights, x: &[f64; HABIT_FEATURE_DIM]) -> EncCache {
    let mut pre1 = [0.0; JEPA_ENC_HIDDEN];
    let mut act1 = [0.0; JEPA_ENC_HIDDEN];
    for i in 0..JEPA_ENC_HIDDEN {
        let mut acc = w.e_b1[i];
        let row = i * HABIT_FEATURE_DIM;
        for (j, &xv) in x.iter().enumerate() {
            acc += w.e_w1[row + j] * xv;
        }
        pre1[i] = acc;
        act1[i] = silu(acc);
    }
    let mut raw = [0.0; JEPA_LATENT_DIM];
    for (i, rv) in raw.iter_mut().enumerate() {
        let mut acc = w.e_b2[i];
        let row = i * JEPA_ENC_HIDDEN;
        for (j, &av) in act1.iter().enumerate() {
            acc += w.e_w2[row + j] * av;
        }
        *rv = acc;
    }
    let (z, xhat, inv_std) = layer_norm_16(&raw, &w.e_ln_g, &w.e_ln_b);
    EncCache {
        x: *x,
        pre1,
        act1,
        xhat,
        inv_std,
        z,
    }
}

struct PredCache {
    inp: [f64; OPEN_PRED_IN],
    pre1: [f64; JEPA_PRED_HIDDEN],
    act1: [f64; JEPA_PRED_HIDDEN],
    z_pred: [f64; JEPA_LATENT_DIM],
}

fn predict_forward(
    w: &OpenActionJepaWeights,
    z_t: &[f64; JEPA_LATENT_DIM],
    action_embed: &[f64; ACTION_EMBED_DIM],
) -> PredCache {
    let mut inp = [0.0; OPEN_PRED_IN];
    inp[..JEPA_LATENT_DIM].copy_from_slice(z_t);
    inp[JEPA_LATENT_DIM..].copy_from_slice(action_embed);

    let mut pre1 = [0.0; JEPA_PRED_HIDDEN];
    let mut act1 = [0.0; JEPA_PRED_HIDDEN];
    for i in 0..JEPA_PRED_HIDDEN {
        let mut acc = w.p_b1[i];
        let row = i * OPEN_PRED_IN;
        for (j, &iv) in inp.iter().enumerate() {
            acc += w.p_w1[row + j] * iv;
        }
        pre1[i] = acc;
        act1[i] = silu(acc);
    }
    let mut z_pred = [0.0; JEPA_LATENT_DIM];
    for (i, out_v) in z_pred.iter_mut().enumerate() {
        let mut acc = w.p_b2[i];
        let row = i * JEPA_PRED_HIDDEN;
        for (j, &av) in act1.iter().enumerate() {
            acc += w.p_w2[row + j] * av;
        }
        *out_v = z_t[i] + acc;
    }
    PredCache {
        inp,
        pre1,
        act1,
        z_pred,
    }
}

struct IntentCache {
    inp: [f64; JEPA_INTENT_IN],
    pre1: [f64; JEPA_INTENT_HIDDEN],
    act1: [f64; JEPA_INTENT_HIDDEN],
    raw_out: [f64; ACTION_EMBED_DIM],
    pred_action: [f64; ACTION_EMBED_DIM],
}

fn intent_forward(
    w: &OpenActionJepaWeights,
    z_t: &[f64; JEPA_LATENT_DIM],
    z_target: &[f64; JEPA_LATENT_DIM],
) -> IntentCache {
    let mut inp = [0.0; JEPA_INTENT_IN];
    for i in 0..JEPA_LATENT_DIM {
        inp[i] = z_t[i];
        inp[JEPA_LATENT_DIM + i] = z_target[i];
        inp[2 * JEPA_LATENT_DIM + i] = z_target[i] - z_t[i];
    }
    let mut pre1 = [0.0; JEPA_INTENT_HIDDEN];
    let mut act1 = [0.0; JEPA_INTENT_HIDDEN];
    for i in 0..JEPA_INTENT_HIDDEN {
        let mut acc = w.i_b1[i];
        let row = i * JEPA_INTENT_IN;
        for (j, &iv) in inp.iter().enumerate() {
            acc += w.i_w1[row + j] * iv;
        }
        pre1[i] = acc;
        act1[i] = silu(acc);
    }
    let mut raw_out = [0.0; ACTION_EMBED_DIM];
    let mut pred_action = [0.0; ACTION_EMBED_DIM];
    for k in 0..ACTION_EMBED_DIM {
        let mut acc = w.i_b2[k];
        let row = k * JEPA_INTENT_HIDDEN;
        for (j, &av) in act1.iter().enumerate() {
            acc += w.i_w2[row + j] * av;
        }
        raw_out[k] = acc;
        pred_action[k] = sigmoid(acc);
    }
    IntentCache {
        inp,
        pre1,
        act1,
        raw_out,
        pred_action,
    }
}

struct OpenJepaGrads {
    e_w1: Vec<f64>,
    e_b1: Vec<f64>,
    e_w2: Vec<f64>,
    e_b2: Vec<f64>,
    e_ln_g: Vec<f64>,
    e_ln_b: Vec<f64>,
    p_w1: Vec<f64>,
    p_b1: Vec<f64>,
    p_w2: Vec<f64>,
    p_b2: Vec<f64>,
    i_w1: Vec<f64>,
    i_b1: Vec<f64>,
    i_w2: Vec<f64>,
    i_b2: Vec<f64>,
}

impl OpenJepaGrads {
    fn zeros() -> Self {
        Self {
            e_w1: vec![0.0; JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM],
            e_b1: vec![0.0; JEPA_ENC_HIDDEN],
            e_w2: vec![0.0; JEPA_LATENT_DIM * JEPA_ENC_HIDDEN],
            e_b2: vec![0.0; JEPA_LATENT_DIM],
            e_ln_g: vec![0.0; JEPA_LATENT_DIM],
            e_ln_b: vec![0.0; JEPA_LATENT_DIM],
            p_w1: vec![0.0; JEPA_PRED_HIDDEN * OPEN_PRED_IN],
            p_b1: vec![0.0; JEPA_PRED_HIDDEN],
            p_w2: vec![0.0; JEPA_LATENT_DIM * JEPA_PRED_HIDDEN],
            p_b2: vec![0.0; JEPA_LATENT_DIM],
            i_w1: vec![0.0; JEPA_INTENT_HIDDEN * JEPA_INTENT_IN],
            i_b1: vec![0.0; JEPA_INTENT_HIDDEN],
            i_w2: vec![0.0; ACTION_EMBED_DIM * JEPA_INTENT_HIDDEN],
            i_b2: vec![0.0; ACTION_EMBED_DIM],
        }
    }

    fn all_mut(&mut self) -> [&mut [f64]; 14] {
        [
            &mut self.e_w1,
            &mut self.e_b1,
            &mut self.e_w2,
            &mut self.e_b2,
            &mut self.e_ln_g,
            &mut self.e_ln_b,
            &mut self.p_w1,
            &mut self.p_b1,
            &mut self.p_w2,
            &mut self.p_b2,
            &mut self.i_w1,
            &mut self.i_b1,
            &mut self.i_w2,
            &mut self.i_b2,
        ]
    }
}

#[cfg(test)]
fn batch_loss_only(
    w: &OpenActionJepaWeights,
    target_enc: &TargetEncoder,
    batch: &[(
        [f64; HABIT_FEATURE_DIM],
        [f64; ACTION_EMBED_DIM],
        [f64; HABIT_FEATURE_DIM],
    )],
    cfg: &OpenActionTrainConfig,
) -> f64 {
    let b = batch.len() as f64;
    let mut pred_loss = 0.0;
    let mut inv_loss = 0.0;
    let mut zs = Vec::with_capacity(batch.len());

    for (xt, act, xn) in batch {
        let ec = encode_forward(w, xt);
        let z_next = target_enc.encode(xn);
        let pc = predict_forward(w, &ec.z, act);
        pred_loss += mse_16(&pc.z_pred, &z_next);

        let ic = intent_forward(w, &ec.z, &z_next);
        inv_loss += mse_8(&ic.pred_action, act);
        zs.push(ec.z);
    }
    let sigreg = super::jepa::sigreg_isotropic_loss(&zs, cfg.lambda_var);
    cfg.lambda_pred * (pred_loss / b) + cfg.lambda_inv * (inv_loss / b) + sigreg
}

fn batch_backward(
    w: &OpenActionJepaWeights,
    target_enc: &TargetEncoder,
    batch: &[(
        [f64; HABIT_FEATURE_DIM],
        [f64; ACTION_EMBED_DIM],
        [f64; HABIT_FEATURE_DIM],
    )],
    cfg: &OpenActionTrainConfig,
    g: &mut OpenJepaGrads,
) {
    let b_len = batch.len();
    let inv_b = 1.0 / (b_len as f64);

    let mut enc_caches = Vec::with_capacity(b_len);
    let mut z_targets = Vec::with_capacity(b_len);
    for (xt, _, xn) in batch {
        enc_caches.push(encode_forward(w, xt));
        z_targets.push(target_enc.encode(xn));
    }

    let mut d_z_batch = vec![[0.0f64; JEPA_LATENT_DIM]; b_len];

    for idx in 0..b_len {
        let (_, act, _) = batch[idx];
        let z_t = &enc_caches[idx].z;
        let z_next = &z_targets[idx];

        // 1a. 连续动作前向预测器梯度
        let pc = predict_forward(w, z_t, &act);
        let scale_pred = cfg.lambda_pred * inv_b * (2.0 / (JEPA_LATENT_DIM as f64));
        let mut d_z_pred = [0.0f64; JEPA_LATENT_DIM];
        for i in 0..JEPA_LATENT_DIM {
            d_z_pred[i] = scale_pred * (pc.z_pred[i] - z_next[i]);
            d_z_batch[idx][i] += d_z_pred[i];
            g.p_b2[i] += d_z_pred[i];
        }
        let mut d_p_act = [0.0f64; JEPA_PRED_HIDDEN];
        for (i, &dz) in d_z_pred.iter().enumerate() {
            let row = i * JEPA_PRED_HIDDEN;
            for (j, da) in d_p_act.iter_mut().enumerate() {
                g.p_w2[row + j] += dz * pc.act1[j];
                *da += dz * w.p_w2[row + j];
            }
        }
        for (j, &da) in d_p_act.iter().enumerate() {
            let dp = da * dsilu(pc.pre1[j]);
            g.p_b1[j] += dp;
            let row = j * OPEN_PRED_IN;
            for (k, &iv) in pc.inp.iter().enumerate() {
                g.p_w1[row + k] += dp * iv;
                if k < JEPA_LATENT_DIM {
                    d_z_batch[idx][k] += dp * w.p_w1[row + k];
                }
            }
        }

        // 1b. 同构意图→连续动作嵌入算子梯度（MSE + sigmoid）
        let ic = intent_forward(w, z_t, z_next);
        let scale_inv = cfg.lambda_inv * inv_b * (2.0 / (ACTION_EMBED_DIM as f64));
        let mut d_raw = [0.0f64; ACTION_EMBED_DIM];
        for k in 0..ACTION_EMBED_DIM {
            let p = ic.pred_action[k];
            let d_sig = p * (1.0 - p);
            let dr = scale_inv * (p - act[k]) * d_sig;
            d_raw[k] = dr;
            g.i_b2[k] += dr;
        }
        let _ = ic.raw_out;
        let mut d_i_act = [0.0f64; JEPA_INTENT_HIDDEN];
        for (k, &dr) in d_raw.iter().enumerate() {
            let row = k * JEPA_INTENT_HIDDEN;
            for (j, da) in d_i_act.iter_mut().enumerate() {
                g.i_w2[row + j] += dr * ic.act1[j];
                *da += dr * w.i_w2[row + j];
            }
        }
        for (j, &da) in d_i_act.iter().enumerate() {
            let dp = da * dsilu(ic.pre1[j]);
            g.i_b1[j] += dp;
            let row = j * JEPA_INTENT_IN;
            for (k, &iv) in ic.inp.iter().enumerate() {
                g.i_w1[row + k] += dp * iv;
            }
            for (dim, dz_slot) in d_z_batch[idx].iter_mut().enumerate() {
                *dz_slot += dp * (w.i_w1[row + dim] - w.i_w1[row + 2 * JEPA_LATENT_DIM + dim]);
            }
        }
    }

    let zs: Vec<[f64; JEPA_LATENT_DIM]> = enc_caches.iter().map(|c| c.z).collect();
    super::jepa::add_sigreg_grads(&zs, cfg.lambda_var, &mut d_z_batch);

    for (ec, dz) in enc_caches.iter().zip(&d_z_batch) {
        let d_raw = layer_norm_16_backward(
            dz,
            &ec.xhat,
            ec.inv_std,
            &w.e_ln_g,
            &mut g.e_ln_g,
            &mut g.e_ln_b,
        );
        let mut d_e_act = [0.0f64; JEPA_ENC_HIDDEN];
        for (i, &dr) in d_raw.iter().enumerate() {
            g.e_b2[i] += dr;
            let row = i * JEPA_ENC_HIDDEN;
            for (j, da) in d_e_act.iter_mut().enumerate() {
                g.e_w2[row + j] += dr * ec.act1[j];
                *da += dr * w.e_w2[row + j];
            }
        }
        for (j, &da) in d_e_act.iter().enumerate() {
            let dp = da * dsilu(ec.pre1[j]);
            g.e_b1[j] += dp;
            let row = j * HABIT_FEATURE_DIM;
            for (k, &xv) in ec.x.iter().enumerate() {
                g.e_w1[row + k] += dp * xv;
            }
        }
    }
}

fn fit_obs_stats(
    raw: &[&OpenActionTransition],
) -> ([f64; HABIT_FEATURE_DIM], [f64; HABIT_FEATURE_DIM]) {
    let n = (raw.len() * 2).max(1) as f64;
    let mut mean = [0.0f64; HABIT_FEATURE_DIM];
    for t in raw {
        for (j, m) in mean.iter_mut().enumerate() {
            *m += f64::from(t.obs_t[j]) + f64::from(t.obs_next[j]);
        }
    }
    for m in &mut mean {
        *m /= n;
    }
    let mut var = [0.0f64; HABIT_FEATURE_DIM];
    for t in raw {
        for (j, v) in var.iter_mut().enumerate() {
            let d1 = f64::from(t.obs_t[j]) - mean[j];
            let d2 = f64::from(t.obs_next[j]) - mean[j];
            *v += d1 * d1 + d2 * d2;
        }
    }
    let mut std = [1.0f64; HABIT_FEATURE_DIM];
    for (j, s_out) in std.iter_mut().enumerate() {
        *s_out = (var[j] / n).sqrt().max(0.05);
    }
    (mean, std)
}

fn init_weights(
    model_version: u64,
    obs_mean: [f64; HABIT_FEATURE_DIM],
    obs_std: [f64; HABIT_FEATURE_DIM],
    sampler: &mut AuditSampler,
) -> OpenActionJepaWeights {
    let mut xavier = |len: usize, fan_in: usize, fan_out: usize| -> Vec<f64> {
        let lim = (6.0 / ((fan_in + fan_out) as f64)).sqrt() * 0.8;
        (0..len)
            .map(|_| (sampler.next_unit_f64() * 2.0 - 1.0) * lim)
            .collect()
    };
    let mut w = OpenActionJepaWeights {
        schema_version: OPEN_JEPA_SCHEMA_VERSION,
        model_version,
        obs_mean,
        obs_std,
        normal_surprise_p90: 0.25,
        e_w1: xavier(
            JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM,
            HABIT_FEATURE_DIM,
            JEPA_ENC_HIDDEN,
        ),
        e_b1: vec![0.0; JEPA_ENC_HIDDEN],
        e_w2: xavier(
            JEPA_LATENT_DIM * JEPA_ENC_HIDDEN,
            JEPA_ENC_HIDDEN,
            JEPA_LATENT_DIM,
        ),
        e_b2: vec![0.0; JEPA_LATENT_DIM],
        e_ln_g: vec![1.2; JEPA_LATENT_DIM],
        e_ln_b: vec![0.0; JEPA_LATENT_DIM],
        p_w1: xavier(
            JEPA_PRED_HIDDEN * OPEN_PRED_IN,
            OPEN_PRED_IN,
            JEPA_PRED_HIDDEN,
        ),
        p_b1: vec![0.0; JEPA_PRED_HIDDEN],
        p_w2: xavier(
            JEPA_LATENT_DIM * JEPA_PRED_HIDDEN,
            JEPA_PRED_HIDDEN,
            JEPA_LATENT_DIM,
        ),
        p_b2: vec![0.0; JEPA_LATENT_DIM],
        i_w1: xavier(
            JEPA_INTENT_HIDDEN * JEPA_INTENT_IN,
            JEPA_INTENT_IN,
            JEPA_INTENT_HIDDEN,
        ),
        i_b1: vec![0.0; JEPA_INTENT_HIDDEN],
        i_w2: xavier(
            ACTION_EMBED_DIM * JEPA_INTENT_HIDDEN,
            JEPA_INTENT_HIDDEN,
            ACTION_EMBED_DIM,
        ),
        i_b2: vec![0.0; ACTION_EMBED_DIM],
        checksum: 0,
    };
    w.seal_checksum();
    w
}

struct Adam {
    m: Vec<f64>,
    v: Vec<f64>,
}

impl Adam {
    fn zeros(len: usize) -> Self {
        Self {
            m: vec![0.0; len],
            v: vec![0.0; len],
        }
    }

    fn step(
        &mut self,
        params: &mut [f64],
        grads: &[f64],
        lr: f64,
        weight_decay: f64,
        step_idx: usize,
    ) {
        let b1 = 0.9_f64;
        let b2 = 0.99_f64;
        let bc1 = 1.0 - b1.powi(step_idx as i32);
        let bc2 = 1.0 - b2.powi(step_idx as i32);
        for i in 0..params.len() {
            let g = grads[i];
            self.m[i] = b1 * self.m[i] + (1.0 - b1) * g;
            self.v[i] = b2 * self.v[i] + (1.0 - b2) * g * g;
            let m_hat = self.m[i] / bc1;
            let v_hat = self.v[i] / bc2;
            params[i] -= lr * (m_hat / (v_hat.sqrt() + 1e-8) + weight_decay * params[i]);
        }
    }
}

fn layer_norm_16(
    x: &[f64; JEPA_LATENT_DIM],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; JEPA_LATENT_DIM], [f64; JEPA_LATENT_DIM], f64) {
    let mean = x.iter().sum::<f64>() / (JEPA_LATENT_DIM as f64);
    let var = x.iter().map(|&v| (v - mean).powi(2)).sum::<f64>() / (JEPA_LATENT_DIM as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut xhat = [0.0; JEPA_LATENT_DIM];
    let mut out = [0.0; JEPA_LATENT_DIM];
    for i in 0..JEPA_LATENT_DIM {
        xhat[i] = (x[i] - mean) * inv_std;
        out[i] = xhat[i] * gamma[i] + beta[i];
    }
    (out, xhat, inv_std)
}

fn layer_norm_16_backward(
    d_out: &[f64; JEPA_LATENT_DIM],
    xhat: &[f64; JEPA_LATENT_DIM],
    inv_std: f64,
    gamma: &[f64],
    g_gamma: &mut [f64],
    g_beta: &mut [f64],
) -> [f64; JEPA_LATENT_DIM] {
    let mut d_xhat = [0.0; JEPA_LATENT_DIM];
    let mut sum_dxhat = 0.0;
    let mut sum_dxhat_xhat = 0.0;
    for i in 0..JEPA_LATENT_DIM {
        g_gamma[i] += d_out[i] * xhat[i];
        g_beta[i] += d_out[i];
        d_xhat[i] = d_out[i] * gamma[i];
        sum_dxhat += d_xhat[i];
        sum_dxhat_xhat += d_xhat[i] * xhat[i];
    }
    let inv_d = 1.0 / (JEPA_LATENT_DIM as f64);
    let mut d_x = [0.0; JEPA_LATENT_DIM];
    for i in 0..JEPA_LATENT_DIM {
        d_x[i] = inv_std * (d_xhat[i] - inv_d * sum_dxhat - inv_d * xhat[i] * sum_dxhat_xhat);
    }
    d_x
}

fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

fn dsilu(x: f64) -> f64 {
    let s = sigmoid(x);
    s * (1.0 + x * (1.0 - s))
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn mse_16(a: &[f64; JEPA_LATENT_DIM], b: &[f64; JEPA_LATENT_DIM]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f64>() / (JEPA_LATENT_DIM as f64)
}

fn mse_8(a: &[f64; ACTION_EMBED_DIM], b: &[f64; ACTION_EMBED_DIM]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f64>() / (ACTION_EMBED_DIM as f64)
}

fn latent_std_stats(zs: &[[f64; JEPA_LATENT_DIM]]) -> (f64, f64) {
    let n = zs.len().max(1) as f64;
    let mut min_s = f64::INFINITY;
    let mut sum_s = 0.0;
    for j in 0..JEPA_LATENT_DIM {
        let mean = zs.iter().map(|z| z[j]).sum::<f64>() / n;
        let var = zs.iter().map(|z| (z[j] - mean).powi(2)).sum::<f64>() / n;
        let std = var.sqrt();
        if std < min_s {
            min_s = std;
        }
        sum_s += std;
    }
    (min_s, sum_s / (JEPA_LATENT_DIM as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_action_jepa_analytical_gradients_match_finite_differences() {
        let mut sampler = AuditSampler::new(2027);
        let mut w = init_weights(
            1,
            [0.0; HABIT_FEATURE_DIM],
            [1.0; HABIT_FEATURE_DIM],
            &mut sampler,
        );
        let target_enc = TargetEncoder::from_weights(&w);
        let cfg = OpenActionTrainConfig::default();

        let batch = vec![
            (
                [
                    0.2, -0.4, 0.5, 0.1, 0.9, 0.3, -0.2, 0.0, 0.1, 0.0, 0.4, 0.8, 0.6, -0.1, 0.2,
                    0.3,
                ],
                [0.0, 0.98, 0.0, 0.05, 0.15, 0.18, 1.0, 0.0],
                [
                    0.1, -0.2, 0.4, 0.0, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 1.0, 0.9, 0.7, 0.0, 0.0, 0.1,
                ],
            ),
            (
                [
                    -0.3, 0.6, -0.1, 0.8, 0.0, -0.5, 1.0, 0.2, 0.0, 0.4, -0.2, 0.1, 0.4, 0.3, -0.5,
                    0.9,
                ],
                [0.0, 0.0, 0.98, 0.0, 0.0, 0.30, 1.0, 0.05],
                [
                    0.0, 0.1, 0.0, 0.1, 0.0, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 0.5, 0.8, 0.0, 0.0, 0.1,
                ],
            ),
            (
                [
                    0.5, 0.2, -0.7, -0.3, 0.0, 0.0, 0.0, 1.0, -0.2, 0.0, 0.1, -0.6, 0.9, 0.1, 0.0,
                    -0.4,
                ],
                [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0],
                [
                    0.4, 0.1, -0.6, -0.2, 0.0, 0.0, 0.0, 0.8, -0.1, 0.0, 0.0, -0.5, 0.85, 0.0, 0.0,
                    -0.3,
                ],
            ),
        ];

        let mut grads = OpenJepaGrads::zeros();
        batch_backward(&w, &target_enc, &batch, &cfg, &mut grads);

        let eps = 1e-6;
        let check = |name: &str,
                     analytic: f64,
                     get_mut: &mut dyn FnMut(&mut OpenActionJepaWeights) -> &mut f64,
                     w: &mut OpenActionJepaWeights| {
            let orig = *get_mut(w);
            *get_mut(w) = orig + eps;
            let lp = batch_loss_only(w, &target_enc, &batch, &cfg);
            *get_mut(w) = orig - eps;
            let lm = batch_loss_only(w, &target_enc, &batch, &cfg);
            *get_mut(w) = orig;
            let numeric = (lp - lm) / (2.0 * eps);
            let denom = analytic.abs().max(numeric.abs()).max(1e-7);
            let rel_err = (analytic - numeric).abs() / denom;
            assert!(
                rel_err < 1e-5,
                "{name}: analytic={analytic:.8}, numeric={numeric:.8}, rel_err={rel_err:.2e}"
            );
        };

        check("e_w1[19]", grads.e_w1[19], &mut |w| &mut w.e_w1[19], &mut w);
        check("e_w2[43]", grads.e_w2[43], &mut |w| &mut w.e_w2[43], &mut w);
        check(
            "e_ln_g[5]",
            grads.e_ln_g[5],
            &mut |w| &mut w.e_ln_g[5],
            &mut w,
        );
        check("p_w1[25]", grads.p_w1[25], &mut |w| &mut w.p_w1[25], &mut w);
        check("p_w2[61]", grads.p_w2[61], &mut |w| &mut w.p_w2[61], &mut w);
        check("i_w1[77]", grads.i_w1[77], &mut |w| &mut w.i_w1[77], &mut w);
        check("i_w2[33]", grads.i_w2[33], &mut |w| &mut w.i_w2[33], &mut w);
    }
}
