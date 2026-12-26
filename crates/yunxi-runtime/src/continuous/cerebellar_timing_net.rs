// SPDX-License-Identifier: GPL-3.0-only
//! #26 小脑节拍与异方差生物计时网（`NeuralCerebellarTimingNet`，262 参数纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Cerebellar Interval Timing（Ivry & Keele, 1989; Remington et al., 2018）**：
//!   人脑对亚秒级至数十秒级的打字停顿与「大概两秒发一次」粗略节拍估算由小脑负责，
//!   随精力、唤醒度、语速、单句打字量、连发相位和熟络度连续演化，而非写死公式；
//! - **Heteroscedastic Log-Normal Scalar Timing（Gibbon, 1977; Nix & Weigend, 1994）**：
//!   网络（`10 → 20 SiLU → 2`，带目标对数时间残差直连）同时预测对数时间均值 $\mu_{\ln \tau}$ 与
//!   不确定度 $\sigma_{\ln \tau}$，通过 Box-Muller 正态采样输出拟人粗略停顿；
//! - **在线误差校准 & 睡眠巩固**：
//!   支持完整异方差负对数似然（NLL）解析梯度反向传播，在用户中途打断或自然互动反馈中持续微调，
//!   并在夜间睡眠巩固期经验证门禁热更新权重。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};

pub const CEREBELLAR_IN_DIM: usize = 10;
pub const CEREBELLAR_HIDDEN: usize = 20;
pub const CEREBELLAR_OUT_DIM: usize = 2; // [delta_mu_log_secs, sigma_raw]
pub const CEREBELLAR_PARAM_COUNT: usize = (CEREBELLAR_HIDDEN * CEREBELLAR_IN_DIM
    + CEREBELLAR_HIDDEN)
    + (CEREBELLAR_OUT_DIM * CEREBELLAR_HIDDEN + CEREBELLAR_OUT_DIM); // 200 + 20 + 40 + 2 = 262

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

#[inline]
fn softplus(x: f64) -> f64 {
    if x > 20.0 {
        x
    } else if x < -20.0 {
        0.0
    } else {
        (1.0 + x.exp()).ln()
    }
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

/// 组装小脑节拍网 10 维连续生理与节拍特征。
#[allow(clippy::too_many_arguments)]
pub fn build_cerebellar_timing_features(
    target_ms: Option<u64>,
    typing_pace: f64,
    energy: f64,
    arousal: f64,
    bubble_chars: usize,
    beat_index: usize,
    familiarity: f64,
    is_group: bool,
) -> [f64; CEREBELLAR_IN_DIM] {
    let (has_target, target_log_secs) = match target_ms {
        Some(ms) => {
            let secs = (ms.clamp(500, 30_000) as f64) / 1_000.0;
            (1.0, secs.ln())
        }
        None => (0.0, 0.0),
    };
    let chars_norm = ((bubble_chars as f64).ln_1p() / 4.2).clamp(0.0, 1.5);
    let beat_norm = (beat_index.min(15) as f64) / 15.0;
    let beat_sin = ((beat_index as f64) * 0.85).sin();
    [
        has_target,
        target_log_secs,
        typing_pace.clamp(0.0, 1.0),
        energy.clamp(0.0, 1.0),
        arousal.clamp(0.0, 1.0),
        chars_norm,
        beat_norm,
        beat_sin,
        familiarity.clamp(0.0, 1.0),
        if is_group { 1.0 } else { 0.0 },
    ]
}

/// 小脑节拍网单次采样结果（同时记录神经网络预测的分布参数，供可观测性与在线校准）。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CerebellarTimingSampleOutput {
    /// 最终采样得到的拟人停顿毫秒数
    pub delay_ms: u64,
    /// 神经网络预测的期望停顿中位数（毫秒，`exp(mu_log_secs) * 1000`）
    pub predicted_median_ms: u64,
    /// 神经网络预测的对数时间标准差 $\sigma_{\ln \tau}$（越大越随性粗略，越小越稳定利落）
    pub predicted_sigma_log: f64,
    /// 本次标准正态采样值 $z \in [-2.1, 2.1]$
    pub z_sample: f64,
    /// 是否为显式控时模式（如「大概两秒发一次」）
    pub explicit_paced_mode: bool,
}

/// 小脑节拍网监督训练样本（供引导预热、在线纠偏与睡眠巩固使用）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CerebellarTimingTrainSample {
    pub x: [f64; CEREBELLAR_IN_DIM],
    pub target_log_secs: f64,
    /// 可选目标离散度（引导期与在线校准时稳定异方差 sigma，防止坍缩或发散）
    pub target_sigma_log: f64,
}

/// #26 小脑节拍与异方差生物计时网（262 参数纯 Rust，`10 → 20 SiLU → 2` + 目标对数时间残差直连）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralCerebellarTimingNet {
    pub model_version: u64,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    #[serde(default)]
    pub online_samples: Vec<CerebellarTimingTrainSample>,
    #[serde(default)]
    pub total_samples_drawn: u64,
    #[serde(default)]
    pub total_online_updates: u64,
}

impl Default for NeuralCerebellarTimingNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1223)
    }
}

impl NeuralCerebellarTimingNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = seed ^ 0x4345_5245_4245_4c4c;
        let s1 = (2.0 / (CEREBELLAR_IN_DIM + CEREBELLAR_HIDDEN) as f64).sqrt();
        let s2 = (2.0 / (CEREBELLAR_HIDDEN + CEREBELLAR_OUT_DIM) as f64).sqrt() * 0.4;
        Self {
            model_version: 1,
            w1: (0..CEREBELLAR_HIDDEN * CEREBELLAR_IN_DIM)
                .map(|_| next_rand_signed(&mut rng) * s1)
                .collect(),
            b1: vec![0.0; CEREBELLAR_HIDDEN],
            w2: (0..CEREBELLAR_OUT_DIM * CEREBELLAR_HIDDEN)
                .map(|_| next_rand_signed(&mut rng) * s2)
                .collect(),
            b2: vec![0.0, -0.8],
            online_samples: Vec::new(),
            total_samples_drawn: 0,
            total_online_updates: 0,
        }
    }

    pub fn param_count(&self) -> usize {
        self.w1.len() + self.b1.len() + self.w2.len() + self.b2.len()
    }

    /// 用生物计时物理先验预热小脑网络：
    /// - 自然闲聊（`has_target = 0`）：精力充沛短句 ~0.65s（紧致波动），深夜犯困长句 ~1.65s（偏慢且更随性）；
    /// - 显式控时（`has_target = 1`，如 1s / 2s / 5s / 10s）：以对数残差精准围绕目标秒数，
    ///   并自动学会犯困略偏慢、长句略加时、标量不确定度 $\sigma \approx 0.14\text{–}0.24$。
    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let data = bootstrap_cerebellar_timing_dataset();
        for ep in 0..260 {
            let lr = if ep < 130 { 0.065 } else { 0.028 };
            net.train_epoch(&data, lr, 2e-4);
        }
        net.model_version = 1;
        net
    }

    fn forward_cache(
        &self,
        x: &[f64; CEREBELLAR_IN_DIM],
    ) -> (
        [f64; CEREBELLAR_HIDDEN],
        [f64; CEREBELLAR_HIDDEN],
        f64, // mu_log_secs
        f64, // sigma_raw
        f64, // sigma_log
    ) {
        let mut pre = [0.0_f64; CEREBELLAR_HIDDEN];
        let mut h = [0.0_f64; CEREBELLAR_HIDDEN];
        for r in 0..CEREBELLAR_HIDDEN {
            let mut sum = self.b1[r];
            let row = r * CEREBELLAR_IN_DIM;
            for c in 0..CEREBELLAR_IN_DIM {
                sum += self.w1[row + c] * x[c];
            }
            pre[r] = sum;
            h[r] = silu(sum);
        }
        let mut delta_mu = self.b2[0];
        let mut sigma_raw = self.b2[1];
        for r in 0..CEREBELLAR_HIDDEN {
            delta_mu += self.w2[r] * h[r];
            sigma_raw += self.w2[CEREBELLAR_HIDDEN + r] * h[r];
        }
        // 标量目标对数残差直连：有显式目标秒数时在其对数上学习生理偏移，保证 0.6s..30s 任意尺度泛化
        let base_log = x[0] * x[1];
        let mu_log_secs = base_log + delta_mu;
        let sigma_log = (softplus(sigma_raw) * 0.45 + 0.06).clamp(0.06, 0.55);
        (pre, h, mu_log_secs, sigma_raw, sigma_log)
    }

    /// 前向预测对数时间均值与不确定度，并按 Box-Muller 正态采样产出拟人粗略停顿毫秒数。
    pub fn sample_delay(
        &mut self,
        x: &[f64; CEREBELLAR_IN_DIM],
        seed: u64,
    ) -> CerebellarTimingSampleOutput {
        self.total_samples_drawn = self.total_samples_drawn.saturating_add(1);
        let (_, _, mu_log, _, sigma_log) = self.forward_cache(x);
        let explicit = x[0] > 0.5;
        let (min_ms, max_ms) = if explicit {
            let tgt_ms = (x[1].exp() * 1_000.0).clamp(500.0, 30_000.0);
            ((tgt_ms * 0.55).max(420.0), (tgt_ms * 1.75).min(36_000.0))
        } else {
            (280.0, 2_800.0)
        };

        // 确定性 Box-Muller 标准正态采样 z ~ N(0, 1)，截断在 [-2.1, 2.1] 杜绝极端异常延迟
        let mut s1 = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(
            self.total_samples_drawn
                .wrapping_mul(1_442_695_040_888_963_407),
        );
        s1 ^= s1 >> 33;
        let mut s2 = s1
            .wrapping_mul(0xff51_afd7_ed55_8ccd)
            .wrapping_add(0x9e37_79b9_7f4a_7c15);
        s2 ^= s2 >> 33;
        let u1 = (((s1 & 0xFFFF_FFFF) as f64 + 1.0) / 4_294_967_297.0).clamp(1e-6, 1.0 - 1e-6);
        let u2 = ((s2 & 0xFFFF_FFFF) as f64) / 4_294_967_296.0;
        let z =
            ((-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()).clamp(-2.1, 2.1);

        let median_ms = (mu_log.clamp(-1.4, 3.6).exp() * 1_000.0)
            .round()
            .clamp(min_ms, max_ms) as u64;
        let sampled_ms = ((mu_log + sigma_log * z).clamp(-1.4, 3.7).exp() * 1_000.0)
            .round()
            .clamp(min_ms, max_ms) as u64;

        CerebellarTimingSampleOutput {
            delay_ms: sampled_ms,
            predicted_median_ms: median_ms,
            predicted_sigma_log: sigma_log,
            z_sample: z,
            explicit_paced_mode: explicit,
        }
    }

    /// 异方差高斯分布 KL 散度损失与全 262 参数精确解析梯度（支持有限差分校验）。
    ///
    /// $\mathrm{KL}(\mathcal{N}(\mu_t, \sigma_t^2) \parallel \mathcal{N}(\hat{\mu}, \hat{\sigma}^2))
    /// = \ln(\hat{\sigma}/\sigma_t) + \frac{\sigma_t^2 + (\hat{\mu}-\mu_t)^2}{2\hat{\sigma}^2} - \frac{1}{2}$
    /// 严格消除单样本异方差 NLL 的方差坍缩，同时在残差大时自动放大不确定度 $\hat{\sigma}$。
    pub fn loss_and_grads(
        &self,
        sample: &CerebellarTimingTrainSample,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let (pre, h, mu, sigma_raw, sigma_clamped) = self.forward_cache(&sample.x);
        // 梯度计算使用未截断的平滑 softplus，确保处处严格可微
        let sigma = softplus(sigma_raw) * 0.45 + 0.06;
        let _ = sigma_clamped;
        let target_sig = sample.target_sigma_log.clamp(0.08, 0.45);
        let diff = mu - sample.target_log_secs;
        let var = sigma * sigma;
        let num = target_sig * target_sig + diff * diff;

        let scale = 0.25;
        let loss = scale * ((sigma / target_sig).ln() + 0.5 * num / var - 0.5);

        let d_mu = scale * (diff / var);
        let d_sigma = scale * (1.0 / sigma - num / (var * sigma));
        let d_sigma_raw = d_sigma * 0.45 * sigmoid(sigma_raw);

        let mut gw2 = vec![0.0; CEREBELLAR_OUT_DIM * CEREBELLAR_HIDDEN];
        let mut gb2 = vec![d_mu, d_sigma_raw];
        let mut dh = [0.0_f64; CEREBELLAR_HIDDEN];
        for r in 0..CEREBELLAR_HIDDEN {
            gw2[r] = d_mu * h[r];
            gw2[CEREBELLAR_HIDDEN + r] = d_sigma_raw * h[r];
            dh[r] = d_mu * self.w2[r] + d_sigma_raw * self.w2[CEREBELLAR_HIDDEN + r];
        }

        let mut gw1 = vec![0.0; CEREBELLAR_HIDDEN * CEREBELLAR_IN_DIM];
        let mut gb1 = vec![0.0; CEREBELLAR_HIDDEN];
        for r in 0..CEREBELLAR_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            gb1[r] = dpre;
            let row = r * CEREBELLAR_IN_DIM;
            for c in 0..CEREBELLAR_IN_DIM {
                gw1[row + c] = dpre * sample.x[c];
            }
        }
        let _ = &mut gb2;
        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn eval_loss(&self, samples: &[CerebellarTimingTrainSample]) -> f64 {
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
        samples: &[CerebellarTimingTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total_loss = 0.0;
        let mut aw1 = vec![0.0; self.w1.len()];
        let mut ab1 = vec![0.0; self.b1.len()];
        let mut aw2 = vec![0.0; self.w2.len()];
        let mut ab2 = vec![0.0; self.b2.len()];

        for s in samples {
            let (l, gw1, gb1, gw2, gb2) = self.loss_and_grads(s);
            total_loss += l;
            for (a, b) in aw1.iter_mut().zip(&gw1) {
                *a += *b;
            }
            for (a, b) in ab1.iter_mut().zip(&gb1) {
                *a += *b;
            }
            for (a, b) in aw2.iter_mut().zip(&gw2) {
                *a += *b;
            }
            for (a, b) in ab2.iter_mut().zip(&gb2) {
                *a += *b;
            }
        }

        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                let grad = (gi * inv_n).clamp(-4.0, 4.0);
                *wi = *wi * (1.0 - lr * wd) - lr * grad;
            }
        };
        apply(&mut self.w1, &aw1, weight_decay);
        apply(&mut self.b1, &ab1, 0.0);
        apply(&mut self.w2, &aw2, weight_decay);
        apply(&mut self.b2, &ab2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total_loss * inv_n
    }

    /// 线上节拍在线校准：当某次连发被用户中途打断或顺利播完时，沉淀真实节拍反馈并微调小脑权重。
    pub fn record_online_timing_feedback(
        &mut self,
        x: [f64; CEREBELLAR_IN_DIM],
        preferred_secs: f64,
        preferred_sigma: f64,
    ) {
        let sample = CerebellarTimingTrainSample {
            x,
            target_log_secs: preferred_secs.clamp(0.35, 30.0).ln(),
            target_sigma_log: preferred_sigma.clamp(0.10, 0.35),
        };
        let _ = self.train_epoch(std::slice::from_ref(&sample), 0.012, 2e-4);
        if self.online_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_samples.remove(0);
        }
        self.online_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }
}

/// 小脑生物计时先验引导数据集（覆盖自然打字模式 + 0.8s/2s/5s/10s 显式粗略控时模式）。
pub fn bootstrap_cerebellar_timing_dataset() -> Vec<CerebellarTimingTrainSample> {
    let mk = |tgt: Option<u64>,
              pace: f64,
              energy: f64,
              arousal: f64,
              chars: usize,
              beat: usize,
              fam: f64,
              grp: bool,
              y_secs: f64,
              y_sig: f64|
     -> CerebellarTimingTrainSample {
        CerebellarTimingTrainSample {
            x: build_cerebellar_timing_features(tgt, pace, energy, arousal, chars, beat, fam, grp),
            target_log_secs: y_secs.ln(),
            target_sigma_log: y_sig,
        }
    };

    vec![
        // --- 模式 A：潜意识自然打字停顿（has_target = 0）---
        // 活力满满短句 → 轻快利落 ~0.62s
        mk(None, 0.85, 0.85, 0.65, 10, 0, 0.85, false, 0.62, 0.14),
        // 活力满满中长句 → ~0.95s
        mk(None, 0.80, 0.82, 0.60, 28, 1, 0.85, false, 0.95, 0.15),
        // 活力满满长句第 3 拍 → ~1.25s
        mk(None, 0.72, 0.78, 0.55, 48, 3, 0.80, false, 1.25, 0.16),
        // 正常温和聊天 → ~1.05s
        mk(None, 0.55, 0.65, 0.45, 18, 1, 0.65, false, 1.05, 0.16),
        // 深夜犯困短句 → 偏慢 ~1.30s，标量起伏略松弛
        mk(None, 0.28, 0.20, 0.30, 12, 0, 0.78, false, 1.30, 0.19),
        // 深夜犯困长句 → 更慢 ~1.85s
        mk(None, 0.22, 0.15, 0.28, 34, 2, 0.75, false, 1.85, 0.21),
        // 群聊快速插话 → 利落 ~0.78s
        mk(None, 0.72, 0.80, 0.55, 16, 0, 0.55, true, 0.78, 0.14),
        // 群聊深夜克制 → ~1.40s
        mk(None, 0.28, 0.25, 0.30, 18, 1, 0.50, true, 1.40, 0.18),
        // --- 模式 B：显式粗略控时节拍（has_target = 1，例如「大概两秒发一次」）---
        // 1s 目标 · 精神轻快短句 → ~0.95s, sigma 0.18
        mk(
            Some(1_000),
            0.82,
            0.85,
            0.60,
            10,
            0,
            0.85,
            false,
            0.95,
            0.18,
        ),
        // 1s 目标 · 犯困中句 → ~1.18s, sigma 0.22
        mk(
            Some(1_000),
            0.28,
            0.20,
            0.30,
            20,
            2,
            0.75,
            false,
            1.18,
            0.22,
        ),
        // 2s 目标 · 精神轻快短句 → ~1.88s, sigma 0.18
        mk(
            Some(2_000),
            0.84,
            0.85,
            0.62,
            10,
            1,
            0.85,
            false,
            1.88,
            0.18,
        ),
        // 2s 目标 · 正常中句 → ~2.05s, sigma 0.20
        mk(
            Some(2_000),
            0.55,
            0.60,
            0.45,
            18,
            3,
            0.75,
            false,
            2.05,
            0.20,
        ),
        // 2s 目标 · 深夜犯困短句 → ~2.12s, sigma 0.22
        mk(
            Some(2_000),
            0.28,
            0.18,
            0.35,
            12,
            0,
            0.80,
            false,
            2.12,
            0.22,
        ),
        // 2s 目标 · 深夜犯困长句后半段（第 7 拍）→ ~2.38s, sigma 0.24
        mk(
            Some(2_000),
            0.24,
            0.15,
            0.30,
            32,
            7,
            0.78,
            false,
            2.38,
            0.24,
        ),
        // 5s 目标 · 活跃中句 → ~4.85s, sigma 0.20
        mk(
            Some(5_000),
            0.78,
            0.80,
            0.55,
            16,
            2,
            0.82,
            false,
            4.85,
            0.20,
        ),
        // 5s 目标 · 深夜犯困 → ~5.35s, sigma 0.23
        mk(
            Some(5_000),
            0.25,
            0.20,
            0.30,
            20,
            5,
            0.75,
            false,
            5.35,
            0.23,
        ),
        // 10s 目标 · 正常 → ~10.1s, sigma 0.21
        mk(
            Some(10_000),
            0.60,
            0.65,
            0.45,
            16,
            2,
            0.80,
            false,
            10.10,
            0.21,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cerebellar_timing_analytical_gradients_match_finite_differences() {
        let net = NeuralCerebellarTimingNet::init_seeded(42);
        assert_eq!(net.param_count(), CEREBELLAR_PARAM_COUNT);
        let sample = &bootstrap_cerebellar_timing_dataset()[10];
        let (_, gw1, gb1, gw2, gb2) = net.loss_and_grads(sample);
        let eps = 1e-5;

        for idx in [0usize, 17, 99, gw1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!(
                (gw1[idx] - num).abs() < 1e-5,
                "w1[{idx}]: {} vs {num}",
                gw1[idx]
            );
        }
        for idx in [0usize, 9, CEREBELLAR_HIDDEN - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b1[idx] += eps;
            m.b1[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb1[idx] - num).abs() < 1e-5, "b1[{idx}]");
        }
        for idx in [0usize, 13, 25, gw2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!(
                (gw2[idx] - num).abs() < 1e-5,
                "w2[{idx}]: {} vs {num}",
                gw2[idx]
            );
        }
        for idx in [0usize, 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.b2[idx] += eps;
            m.b2[idx] -= eps;
            let num = (p.loss_and_grads(sample).0 - m.loss_and_grads(sample).0) / (2.0 * eps);
            assert!((gb2[idx] - num).abs() < 1e-5, "b2[{idx}]");
        }
    }

    #[test]
    fn cerebellar_timing_produces_organic_scalar_pacing_and_adapts_to_energy() {
        let mut net = NeuralCerebellarTimingNet::bootstrapped(2026_1223);

        // 1. 显式约 2 秒控时：活跃态 vs 犯困态均自然围绕 2 秒起伏，且犯困中位数更慢、绝非死板 2000ms
        let mut lively_delays = Vec::new();
        let mut sleepy_delays = Vec::new();
        let mut lively_med = 0u64;
        let mut sleepy_med = 0u64;
        for beat in 0..10 {
            let xl = build_cerebellar_timing_features(
                Some(2_000),
                0.84,
                0.85,
                0.62,
                12,
                beat,
                0.85,
                false,
            );
            let xs = build_cerebellar_timing_features(
                Some(2_000),
                0.24,
                0.16,
                0.30,
                26,
                beat,
                0.78,
                false,
            );
            let ol = net.sample_delay(&xl, 777 + beat as u64 * 31);
            let os = net.sample_delay(&xs, 777 + beat as u64 * 31);
            lively_delays.push(ol.delay_ms);
            sleepy_delays.push(os.delay_ms);
            lively_med = ol.predicted_median_ms;
            sleepy_med = os.predicted_median_ms;
            assert!(ol.predicted_sigma_log >= 0.12 && ol.predicted_sigma_log <= 0.35);
        }
        let spread = lively_delays.iter().max().unwrap() - lively_delays.iter().min().unwrap();
        assert!(
            spread >= 250,
            "小脑节拍应呈现真实生物起伏: {lively_delays:?}"
        );
        assert!(
            sleepy_med > lively_med + 120,
            "犯困长句中位数应慢于精神轻快短句: sleepy={sleepy_med}ms lively={lively_med}ms"
        );

        // 2. 自然闲聊（无显式秒数）：活跃短句 < 1.0s，深夜犯困长句 > 1.35s
        let x_fast = build_cerebellar_timing_features(None, 0.85, 0.85, 0.65, 10, 0, 0.85, false);
        let x_slow = build_cerebellar_timing_features(None, 0.22, 0.15, 0.28, 34, 2, 0.75, false);
        let o_fast = net.sample_delay(&x_fast, 99);
        let o_slow = net.sample_delay(&x_slow, 99);
        assert!(o_fast.predicted_median_ms < 950, "fast={o_fast:?}");
        assert!(o_slow.predicted_median_ms > 1350, "slow={o_slow:?}");
    }
}
