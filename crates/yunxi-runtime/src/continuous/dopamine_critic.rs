// SPDX-License-Identifier: GPL-3.0-only
//! 多巴胺 TD-Critic 价值网 + 内在好奇心与神经内稳态网（WP-N ②，2,858 参数纯 Rust）。
//!
//! 脑科学对齐：
//! - **VTA 多巴胺奖赏预测误差（TD-Error / RPE）**：
//!   $\delta_t = r_t + \gamma V_\phi(s_{t+1}) - V_\phi(s_t)$，让芸汐不再只看单步即时反馈，而是学会预测
//!   “某个情境/动作在接下来几步里是会把事办成、把气氛带热，还是会冷场/搞砸”；
//! - **JEPA 意外度驱动的内在好奇心（Intrinsic Curiosity）**：
//!   高意外度且处于安全边界内 → 激发探索驱动 $c_\phi(s_t)$，自主驱使她去查日志/搜资料弄明白；
//!   若处于危险或喧闹冷场环境 → 自动抑制探索，防止多嘴惹嫌；
//! - **前脑岛神经内稳态情绪演化**：
//!   用门控残差网络把多巴胺 RPE 与环境刺激平滑映射到连续 4 维内稳态 `[效价 valence, 唤醒度 arousal, 精力 energy, 探索欲 curiosity_reserve]`。

use super::online_opt::{NeuronPlasticityTracker, RedoStats};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const EXPECTILE_TAUS: [f64; 5] = [0.10, 0.30, 0.50, 0.70, 0.90];
const HOMEOSTATIC_SETPOINT: [f64; AFFECT_DIM] = [0.35, 0.50, 0.85, 0.55];

pub const CRITIC_IN_DIM: usize = 20; // 16-dim latent/obs + 4-dim affective state
pub const CRITIC_H1: usize = 48;
pub const CRITIC_H2: usize = 32;
pub const AFFECT_DIM: usize = 4;
pub const CRITIC_PARAM_COUNT: usize = (CRITIC_H1 * CRITIC_IN_DIM + CRITIC_H1)
    + (CRITIC_H2 * CRITIC_H1 + CRITIC_H2)
    + (CRITIC_H2 + 1)
    + (CRITIC_H2 + 1)
    + (AFFECT_DIM * CRITIC_H2 + AFFECT_DIM)
    + (AFFECT_DIM * CRITIC_IN_DIM + AFFECT_DIM); // 1008 + 1568 + 33 + 33 + 132 + 84 = 2,858

const MAX_TD_BUFFER: usize = 256;

/// 连续 4 维神经内稳态情感向量。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AffectiveVector {
    /// 效价 `[-1.0, 1.0]`（负=低落/受挫，正=愉悦/有成就感）
    pub valence: f64,
    /// 唤醒度 `[0.0, 1.0]`（低=慵懒安静，高=兴奋专注）
    pub arousal: f64,
    /// 心理精力 `[0.0, 1.0]`
    pub energy: f64,
    /// 内在探索欲储备 `[0.0, 1.0]`
    pub curiosity_reserve: f64,
}

impl Default for AffectiveVector {
    fn default() -> Self {
        Self {
            valence: 0.20,
            arousal: 0.45,
            energy: 0.85,
            curiosity_reserve: 0.55,
        }
    }
}

impl AffectiveVector {
    pub fn as_array(&self) -> [f64; AFFECT_DIM] {
        [
            self.valence,
            self.arousal,
            self.energy,
            self.curiosity_reserve,
        ]
    }
}

/// 2,858 参数可序列化多巴胺 Critic 与好奇心网权重。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DopamineCriticWeights {
    pub model_version: u64,
    pub gamma: f64,
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub w_val: Vec<f64>,
    pub b_val: f64,
    pub w_cur: Vec<f64>,
    pub b_cur: f64,
    pub w_aff: Vec<f64>,
    pub b_aff: Vec<f64>,
    pub w_gate: Vec<f64>,
    pub b_gate: Vec<f64>,
}

impl DopamineCriticWeights {
    pub fn init_seeded(seed: u64) -> Self {
        let mut rng = Lcg::new(seed ^ 0x444f_5041_4d49_4e45);
        let init_mat = |rows: usize, cols: usize, rng: &mut Lcg| -> Vec<f64> {
            // He/Kaiming scale for SiLU hidden layers
            let scale = (2.0 / cols as f64).sqrt();
            (0..rows * cols)
                .map(|_| (rng.next_f64() * 2.0 - 1.0) * scale)
                .collect()
        };
        Self {
            model_version: 1,
            gamma: 0.90,
            w1: init_mat(CRITIC_H1, CRITIC_IN_DIM, &mut rng),
            b1: vec![0.0; CRITIC_H1],
            w2: init_mat(CRITIC_H2, CRITIC_H1, &mut rng),
            b2: vec![0.0; CRITIC_H2],
            w_val: init_mat(1, CRITIC_H2, &mut rng),
            b_val: 0.0,
            w_cur: init_mat(1, CRITIC_H2, &mut rng),
            b_cur: -0.35,
            w_aff: init_mat(AFFECT_DIM, CRITIC_H2, &mut rng),
            b_aff: vec![0.0; AFFECT_DIM],
            w_gate: init_mat(AFFECT_DIM, CRITIC_IN_DIM, &mut rng),
            b_gate: vec![-1.2; AFFECT_DIM],
        }
    }

    pub fn param_count(&self) -> usize {
        self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
            + self.w_val.len()
            + 1
            + self.w_cur.len()
            + 1
            + self.w_aff.len()
            + self.b_aff.len()
            + self.w_gate.len()
            + self.b_gate.len()
    }
}

/// 单条 TD 价值与好奇心经验样本（用于即时在线学习 + 后台睡眠巩固）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DopamineExperience {
    pub state_20: [f32; CRITIC_IN_DIM],
    pub next_state_20: [f32; CRITIC_IN_DIM],
    /// 真实外在回报 `[-1.0, 1.0]`（例如工具成功/积极互动 `+0.7`，被嫌吵/失败 `-0.8`，平稳 `0.0`）
    pub reward: f64,
    /// 当前情境是否属于“安全且值得探索”（0.0 或 1.0）
    pub curiosity_target: f64,
    pub at_ms: i64,
}

/// 单次多巴胺价值与好奇心评估输出（含 5-expectile 分布式价值带宽与学习进步指标）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DopamineEvaluation {
    pub value_estimate: f64,
    pub last_td_error: f64,
    pub curiosity_drive: f64,
    /// 学习进步（Oudeyer 2007: slow_ema - fast_ema，免疫噪声电视）
    #[serde(default)]
    pub learning_progress: f64,
    /// 5-expectile 分布式价值带宽（乐观分位 - 悲观分位）
    #[serde(default)]
    pub value_spread: f64,
    /// 希望 / 担忧偏度（正=偏乐观希望，负=偏悲观担忧）
    #[serde(default)]
    pub optimism_bias: f64,
    pub should_proactively_explore: bool,
    pub affect: AffectiveVector,
    pub rationale: String,
}

fn default_plasticity() -> NeuronPlasticityTracker {
    NeuronPlasticityTracker::new(CRITIC_H2, 2026_1225)
}

fn default_expectiles() -> [f64; 5] {
    [-0.15, -0.05, 0.0, 0.05, 0.15]
}

fn default_elig() -> Vec<f64> {
    vec![0.0; CRITIC_H2]
}

/// 多巴胺 TD-Critic 引擎（内稳态奖励 + 学习进步好奇心 + TD(λ) 资格迹 + 5-Expectile + ReDo 可塑性）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DopamineCriticNet {
    pub weights: DopamineCriticWeights,
    pub affect: AffectiveVector,
    pub last_td_error: f64,
    pub last_value: f64,
    pub last_curiosity: f64,
    pub replay_buffer: VecDeque<DopamineExperience>,
    pub total_td_updates: u64,
    /// 学习进步慢/快 EMA（Oudeyer 2007，免疫噪声电视）
    #[serde(default)]
    pub surprise_ema_slow: f64,
    #[serde(default)]
    pub surprise_ema_fast: f64,
    /// 5-expectile 分布式多巴胺价值分位头（Dabney 2020）
    #[serde(default = "default_expectiles")]
    pub expectile_values: [f64; 5],
    /// True Online TD(λ) 资格迹（针对最后一层价值权重的在线延迟归因）
    #[serde(default = "default_elig")]
    pub eligibility_val: Vec<f64>,
    #[serde(default)]
    pub last_h2_for_trace: Vec<f64>,
    /// ReDo / Continual Backprop 隐藏层可塑性追踪器
    #[serde(default = "default_plasticity")]
    pub plasticity: NeuronPlasticityTracker,
}

impl Default for DopamineCriticNet {
    fn default() -> Self {
        Self::new(2026_1218)
    }
}

impl DopamineCriticNet {
    pub fn new(seed: u64) -> Self {
        Self {
            weights: DopamineCriticWeights::init_seeded(seed),
            affect: AffectiveVector::default(),
            last_td_error: 0.0,
            last_value: 0.0,
            last_curiosity: 0.25,
            replay_buffer: VecDeque::new(),
            total_td_updates: 0,
            surprise_ema_slow: 0.25,
            surprise_ema_fast: 0.25,
            expectile_values: default_expectiles(),
            eligibility_val: default_elig(),
            last_h2_for_trace: Vec::new(),
            plasticity: NeuronPlasticityTracker::new(CRITIC_H2, seed.wrapping_add(503)),
        }
    }

    pub fn plasticity_stats(&self) -> RedoStats {
        self.plasticity.stats()
    }

    /// ReDo 零扰动回收休眠神经元（维护 7×24 在线 TD 学习可塑性）。
    pub fn recycle_dormant_neurons(&mut self, max_recycle: usize) -> usize {
        self.plasticity.recycle_dormant_layer(
            CRITIC_H1,
            1,
            &mut self.weights.w2,
            &mut self.weights.b2,
            &mut self.weights.w_val,
            None,
            None,
            max_recycle,
        )
    }

    /// 供 Greedy Model Soup 与另一个候选 Critic 等权融合。
    pub fn average_weights_with(&mut self, other: &Self) {
        let avg = |a: &mut [f64], b: &[f64]| {
            for (x, &y) in a.iter_mut().zip(b.iter()) {
                *x = 0.5 * (*x + y);
            }
        };
        avg(&mut self.weights.w1, &other.weights.w1);
        avg(&mut self.weights.b1, &other.weights.b1);
        avg(&mut self.weights.w2, &other.weights.w2);
        avg(&mut self.weights.b2, &other.weights.b2);
        avg(&mut self.weights.w_val, &other.weights.w_val);
        self.weights.b_val = 0.5 * (self.weights.b_val + other.weights.b_val);
        avg(&mut self.weights.w_cur, &other.weights.w_cur);
        self.weights.b_cur = 0.5 * (self.weights.b_cur + other.weights.b_cur);
    }

    /// 逐样本 TD 平方误差（供 Learn-then-Test 配对统计晋升检验使用）。
    pub fn eval_sample_losses(&self, batch: &[DopamineExperience]) -> Vec<f64> {
        batch
            .iter()
            .map(|e| {
                let v = self.forward_cache(&e.state_20).value;
                let next_v = self.forward_cache(&e.next_state_20).value;
                let target = (e.reward + self.weights.gamma * next_v).clamp(-1.0, 1.0);
                (v - target).powi(2)
            })
            .collect()
    }

    pub fn build_state_20(&self, latent_16: &[f32; 16]) -> [f32; CRITIC_IN_DIM] {
        let mut s = [0.0_f32; CRITIC_IN_DIM];
        s[..16].copy_from_slice(latent_16);
        let aff = self.affect.as_array();
        for i in 0..AFFECT_DIM {
            s[16 + i] = aff[i] as f32;
        }
        s
    }

    #[allow(clippy::needless_range_loop)]
    fn forward_cache(&self, s: &[f32; CRITIC_IN_DIM]) -> CriticCache {
        let mut pre1 = [0.0_f64; CRITIC_H1];
        let mut h1 = [0.0_f64; CRITIC_H1];
        for i in 0..CRITIC_H1 {
            let mut sum = self.weights.b1[i];
            let row = i * CRITIC_IN_DIM;
            for (j, &sj) in s.iter().enumerate() {
                sum += self.weights.w1[row + j] * (sj as f64);
            }
            pre1[i] = sum;
            h1[i] = silu(sum);
        }

        let mut pre2 = [0.0_f64; CRITIC_H2];
        let mut h2 = [0.0_f64; CRITIC_H2];
        for i in 0..CRITIC_H2 {
            let mut sum = self.weights.b2[i];
            let row = i * CRITIC_H1;
            for (j, &h1j) in h1.iter().enumerate() {
                sum += self.weights.w2[row + j] * h1j;
            }
            pre2[i] = sum;
            h2[i] = silu(sum);
        }

        let mut raw_val = self.weights.b_val;
        let mut raw_cur = self.weights.b_cur;
        for j in 0..CRITIC_H2 {
            raw_val += self.weights.w_val[j] * h2[j];
            raw_cur += self.weights.w_cur[j] * h2[j];
        }
        let value = raw_val.tanh();
        let curiosity = sigmoid(raw_cur);
        CriticCache {
            pre1,
            h1,
            pre2,
            h2,
            value,
            curiosity,
        }
    }

    /// 评估当前潜态的价值、学习进步好奇心与 5-expectile 分布式带宽（零副作用只读推理）。
    pub fn evaluate_state(
        &self,
        latent_16: &[f32; 16],
        jepa_surprise: f64,
        safe_to_explore: bool,
    ) -> DopamineEvaluation {
        let s = self.build_state_20(latent_16);
        let cache = self.forward_cache(&s);
        // Oudeyer (2007) 学习进步：若意外度在可学习地收敛则有额外进步增益；若长期停滞高噪（噪声电视）则被衰减
        let lp = (self.surprise_ema_slow - self.surprise_ema_fast).max(0.0);
        let noisy_tv_damping = if self.surprise_ema_fast > 0.85 && lp < 0.01 {
            0.55
        } else {
            1.0
        };
        let surprise_bonus = (jepa_surprise.clamp(0.0, 1.0) * noisy_tv_damping + 0.35 * lp)
            .clamp(0.0, 1.0)
            * if safe_to_explore { 1.0 } else { 0.0 };
        let curiosity_drive = (0.55 * cache.curiosity + 0.45 * surprise_bonus)
            * if safe_to_explore { 1.0 } else { 0.15 };
        let should_explore =
            safe_to_explore && curiosity_drive >= 0.62 && self.affect.energy >= 0.30;

        let value_spread = (self.expectile_values[4] - self.expectile_values[0]).max(0.0);
        let optimism_bias = (self.expectile_values[4] - self.expectile_values[2])
            - (self.expectile_values[2] - self.expectile_values[0]);

        let rationale = if should_explore {
            format!(
                "多巴胺价值={:+.2}（带宽={:.2}），好奇心={:.2}（进步={:+.2}, 意外={:.2}且安全），触发自主探索",
                cache.value, value_spread, curiosity_drive, lp, jepa_surprise
            )
        } else {
            format!(
                "多巴胺价值={:+.2}（带宽={:.2}），好奇心={:.2}（安全={}，精力={:.0}%），保持稳态",
                cache.value,
                value_spread,
                curiosity_drive,
                safe_to_explore,
                self.affect.energy * 100.0
            )
        };

        DopamineEvaluation {
            value_estimate: cache.value,
            last_td_error: self.last_td_error,
            curiosity_drive,
            learning_progress: lp,
            value_spread,
            optimism_bias,
            should_proactively_explore: should_explore,
            affect: self.affect,
            rationale,
        }
    }

    /// 观察一步真实世界转移与回报：
    /// 合成内稳态强化学习奖励 + 学习进步更新 + 5-expectile 分布式多巴胺 + True Online TD(λ) 资格迹 + ReDo 激活监控。
    pub fn observe_reward_and_step(
        &mut self,
        prev_latent_16: &[f32; 16],
        next_latent_16: &[f32; 16],
        reward: f64,
        jepa_surprise: f64,
        safe_to_explore: bool,
        now_ms: i64,
    ) -> DopamineEvaluation {
        let s_t = self.build_state_20(prev_latent_16);
        let c_t = self.forward_cache(&s_t);
        self.plasticity.observe_activations(&c_t.h2);

        // 内稳态强化学习（Keramati & Gutkin 2014）：比较演化前后距理想稳态的距离缩减量
        let dist_before = homeostatic_distance(&self.affect);
        self.evolve_affect(&s_t, &c_t.h2, reward, jepa_surprise, safe_to_explore);
        let dist_after = homeostatic_distance(&self.affect);
        let homeo_reward = 0.25 * (dist_before - dist_after);
        let effective_reward = (reward + homeo_reward).clamp(-1.0, 1.0);

        // 学习进步双速 EMA 更新（Oudeyer 2007）
        let clamped_s = jepa_surprise.clamp(0.0, 2.0);
        self.surprise_ema_slow = 0.94 * self.surprise_ema_slow + 0.06 * clamped_s;
        self.surprise_ema_fast = 0.75 * self.surprise_ema_fast + 0.25 * clamped_s;

        let s_next = self.build_state_20(next_latent_16);
        let c_next = self.forward_cache(&s_next);
        let td_target = (effective_reward + self.weights.gamma * c_next.value).clamp(-1.0, 1.0);
        let td_error = td_target - c_t.value;
        self.last_td_error = td_error;
        self.last_value = c_next.value;

        // 5-Expectile 分布式多巴胺价值更新（Dabney et al., Nature 2020）
        for (idx, &tau) in EXPECTILE_TAUS.iter().enumerate() {
            let delta = td_target - self.expectile_values[idx];
            let alpha = if delta >= 0.0 {
                0.14 * tau
            } else {
                0.14 * (1.0 - tau)
            };
            self.expectile_values[idx] =
                (self.expectile_values[idx] + alpha * delta).clamp(-1.0, 1.0);
        }

        // True Online TD(λ) 资格迹更新（把跨越数轮/数小时的延迟反馈沿着资格迹归因回 w_val）
        let lambda = 0.72;
        if self.eligibility_val.len() != CRITIC_H2 {
            self.eligibility_val = vec![0.0; CRITIC_H2];
        }
        let deriv_val = 1.0 - c_t.value * c_t.value;
        for (j, trace) in self.eligibility_val.iter_mut().enumerate() {
            *trace =
                (self.weights.gamma * lambda * *trace + c_t.h2[j] * deriv_val).clamp(-4.0, 4.0);
            self.weights.w_val[j] += 0.008 * td_error.clamp(-1.5, 1.5) * *trace;
        }

        let lp = (self.surprise_ema_slow - self.surprise_ema_fast).max(0.0);
        let curiosity_target =
            if safe_to_explore && (jepa_surprise >= 0.25 || reward > 0.25 || lp > 0.03) {
                let noisy_tv = self.surprise_ema_fast > 0.85 && lp < 0.01;
                let base = if noisy_tv { 0.30 } else { 0.45 };
                (base + 0.50 * (jepa_surprise.clamp(0.0, 1.5) / 1.5) + 0.25 * lp).clamp(0.0, 1.0)
            } else {
                0.05
            };

        let exp = DopamineExperience {
            state_20: s_t,
            next_state_20: s_next,
            reward: effective_reward,
            curiosity_target,
            at_ms: now_ms,
        };
        if self.replay_buffer.len() >= MAX_TD_BUFFER {
            self.replay_buffer.pop_front();
        }
        self.replay_buffer.push_back(exp.clone());

        // 单步温和在线 TD 更新（lr 较小以保稳定；深度巩固留给睡眠期批量重放）
        let _ = self.train_batch(&[exp], 0.015, 1e-4);

        let eval = self.evaluate_state(next_latent_16, jepa_surprise, safe_to_explore);
        self.last_curiosity = eval.curiosity_drive;
        eval
    }

    fn evolve_affect(
        &mut self,
        s_t: &[f32; CRITIC_IN_DIM],
        h2: &[f64; CRITIC_H2],
        reward: f64,
        surprise: f64,
        safe: bool,
    ) {
        let cur = self.affect.as_array();
        let mut next = cur;
        let drive_bias = [
            reward.clamp(-1.0, 1.0) * 0.65,
            (surprise.clamp(0.0, 1.5) * 0.45 + reward.abs() * 0.25).clamp(0.0, 1.0),
            (0.85 - surprise.clamp(0.0, 1.0) * 0.15 + reward.max(0.0) * 0.10).clamp(0.1, 1.0),
            if safe {
                (0.45 + surprise.clamp(0.0, 1.5) * 0.35).clamp(0.0, 1.0)
            } else {
                0.15
            },
        ];

        for i in 0..AFFECT_DIM {
            let mut cand = self.weights.b_aff[i];
            let row_aff = i * CRITIC_H2;
            for (j, &hj) in h2.iter().enumerate() {
                cand += self.weights.w_aff[row_aff + j] * hj;
            }
            let mut gate_pre = self.weights.b_gate[i];
            let row_g = i * CRITIC_IN_DIM;
            for (j, &sj) in s_t.iter().enumerate() {
                gate_pre += self.weights.w_gate[row_g + j] * (sj as f64);
            }
            let alpha = sigmoid(gate_pre).clamp(0.05, 0.55);
            let target_i = if i == 0 {
                (0.5 * cand.tanh() + 0.5 * drive_bias[i]).clamp(-1.0, 1.0)
            } else {
                (0.35 * sigmoid(cand) + 0.65 * drive_bias[i]).clamp(0.0, 1.0)
            };
            next[i] = (1.0 - alpha) * cur[i] + alpha * target_i;
        }
        self.affect = AffectiveVector {
            valence: next[0].clamp(-1.0, 1.0),
            arousal: next[1].clamp(0.0, 1.0),
            energy: next[2].clamp(0.05, 1.0),
            curiosity_reserve: next[3].clamp(0.0, 1.0),
        };
    }

    /// 计算单条经验的 Semi-Gradient TD + Curiosity 损失与精确解析梯度（可做有限差分校验）。
    #[allow(clippy::needless_range_loop)]
    pub fn loss_and_grads_fixed_target(
        &self,
        state_20: &[f32; CRITIC_IN_DIM],
        value_target: f64,
        curiosity_target: f64,
    ) -> (f64, CriticGrads) {
        let mut grads = CriticGrads::zeros();
        let c = self.forward_cache(state_20);

        let val_err = c.value - value_target;
        let val_loss = 0.5 * val_err * val_err;
        let cur_p = c.curiosity.clamp(1e-7, 1.0 - 1e-7);
        let cur_loss =
            -(curiosity_target * cur_p.ln() + (1.0 - curiosity_target) * (1.0 - cur_p).ln());
        let total_loss = val_loss + 0.35 * cur_loss;

        let draw_val = val_err * (1.0 - c.value * c.value);
        let draw_cur = 0.35 * (c.curiosity - curiosity_target);
        grads.b_val += draw_val;
        grads.b_cur += draw_cur;

        let mut dh2 = [0.0_f64; CRITIC_H2];
        for j in 0..CRITIC_H2 {
            grads.w_val[j] += draw_val * c.h2[j];
            grads.w_cur[j] += draw_cur * c.h2[j];
            dh2[j] = draw_val * self.weights.w_val[j] + draw_cur * self.weights.w_cur[j];
        }

        let mut dh1 = [0.0_f64; CRITIC_H1];
        for i in 0..CRITIC_H2 {
            let dpre2 = dh2[i] * silu_deriv(c.pre2[i]);
            grads.b2[i] += dpre2;
            let row = i * CRITIC_H1;
            for j in 0..CRITIC_H1 {
                grads.w2[row + j] += dpre2 * c.h1[j];
                dh1[j] += dpre2 * self.weights.w2[row + j];
            }
        }

        for i in 0..CRITIC_H1 {
            let dpre1 = dh1[i] * silu_deriv(c.pre1[i]);
            grads.b1[i] += dpre1;
            let row = i * CRITIC_IN_DIM;
            for (j, &sj) in state_20.iter().enumerate() {
                grads.w1[row + j] += dpre1 * (sj as f64);
            }
        }

        (total_loss, grads)
    }

    /// 批量 TD + Curiosity 训练一步（用于在线步进和后台睡眠重放巩固）。
    pub fn train_batch(&mut self, batch: &[DopamineExperience], lr: f64, weight_decay: f64) -> f64 {
        if batch.is_empty() {
            return 0.0;
        }
        // Semi-gradient TD target: stop-gradient on V(s_{t+1})
        let targets: Vec<f64> = batch
            .iter()
            .map(|e| {
                let next_v = self.forward_cache(&e.next_state_20).value;
                (e.reward + self.weights.gamma * next_v).clamp(-1.0, 1.0)
            })
            .collect();

        let mut acc = CriticGrads::zeros();
        let mut total_loss = 0.0;
        for (exp, &vt) in batch.iter().zip(targets.iter()) {
            let (loss, g) =
                self.loss_and_grads_fixed_target(&exp.state_20, vt, exp.curiosity_target);
            total_loss += loss;
            acc.add_assign(&g);
        }

        let inv_n = 1.0 / (batch.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], decay: f64| {
            for (wi, &gi) in w.iter_mut().zip(g.iter()) {
                let grad = (gi * inv_n).clamp(-5.0, 5.0);
                *wi = *wi * (1.0 - lr * decay) - lr * grad;
            }
        };
        apply(&mut self.weights.w1, &acc.w1, weight_decay);
        apply(&mut self.weights.b1, &acc.b1, 0.0);
        apply(&mut self.weights.w2, &acc.w2, weight_decay);
        apply(&mut self.weights.b2, &acc.b2, 0.0);
        apply(&mut self.weights.w_val, &acc.w_val, weight_decay);
        self.weights.b_val -= lr * (acc.b_val * inv_n).clamp(-5.0, 5.0);
        apply(&mut self.weights.w_cur, &acc.w_cur, weight_decay);
        self.weights.b_cur -= lr * (acc.b_cur * inv_n).clamp(-5.0, 5.0);
        self.weights.model_version = self.weights.model_version.saturating_add(1);
        self.total_td_updates = self.total_td_updates.saturating_add(1);

        total_loss * inv_n
    }

    /// 在给定验证集上计算 TD 价值 MSE（用于睡眠巩固门禁验证，防劣化）。
    pub fn eval_mse(&self, batch: &[DopamineExperience]) -> f64 {
        if batch.is_empty() {
            return 0.0;
        }
        let sum: f64 = batch
            .iter()
            .map(|e| {
                let v = self.forward_cache(&e.state_20).value;
                let next_v = self.forward_cache(&e.next_state_20).value;
                let target = (e.reward + self.weights.gamma * next_v).clamp(-1.0, 1.0);
                (v - target).powi(2)
            })
            .sum();
        sum / (batch.len() as f64)
    }
}

struct CriticCache {
    pre1: [f64; CRITIC_H1],
    h1: [f64; CRITIC_H1],
    pre2: [f64; CRITIC_H2],
    h2: [f64; CRITIC_H2],
    value: f64,
    curiosity: f64,
}

#[derive(Clone, Debug)]
pub struct CriticGrads {
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub w_val: Vec<f64>,
    pub b_val: f64,
    pub w_cur: Vec<f64>,
    pub b_cur: f64,
}

impl CriticGrads {
    fn zeros() -> Self {
        Self {
            w1: vec![0.0; CRITIC_H1 * CRITIC_IN_DIM],
            b1: vec![0.0; CRITIC_H1],
            w2: vec![0.0; CRITIC_H2 * CRITIC_H1],
            b2: vec![0.0; CRITIC_H2],
            w_val: vec![0.0; CRITIC_H2],
            b_val: 0.0,
            w_cur: vec![0.0; CRITIC_H2],
            b_cur: 0.0,
        }
    }

    fn add_assign(&mut self, other: &Self) {
        for (a, b) in self.w1.iter_mut().zip(&other.w1) {
            *a += *b;
        }
        for (a, b) in self.b1.iter_mut().zip(&other.b1) {
            *a += *b;
        }
        for (a, b) in self.w2.iter_mut().zip(&other.w2) {
            *a += *b;
        }
        for (a, b) in self.b2.iter_mut().zip(&other.b2) {
            *a += *b;
        }
        for (a, b) in self.w_val.iter_mut().zip(&other.w_val) {
            *a += *b;
        }
        self.b_val += other.b_val;
        for (a, b) in self.w_cur.iter_mut().zip(&other.w_cur) {
            *a += *b;
        }
        self.b_cur += other.b_cur;
    }
}

fn homeostatic_distance(a: &AffectiveVector) -> f64 {
    let arr = a.as_array();
    let mut sq = 0.0;
    for (v, sp) in arr.iter().zip(HOMEOSTATIC_SETPOINT.iter()) {
        let d = v - sp;
        sq += d * d;
    }
    sq.sqrt()
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

fn silu_deriv(x: f64) -> f64 {
    let s = sigmoid(x);
    s * (1.0 + x * (1.0 - s))
}

struct Lcg(u64);
impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        self.0
    }
    fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn param_count_and_finite_diff_gradients_verified() {
        let net = DopamineCriticNet::new(123);
        assert_eq!(net.weights.param_count(), CRITIC_PARAM_COUNT);

        let state = [0.25_f32; CRITIC_IN_DIM];
        let vt = 0.65;
        let ct = 0.80;
        let (_, g) = net.loss_and_grads_fixed_target(&state, vt, ct);
        let h = 1e-5;

        let check = |plus: DopamineCriticNet, minus: DopamineCriticNet, analytic: f64| {
            let lp = plus.loss_and_grads_fixed_target(&state, vt, ct).0;
            let lm = minus.loss_and_grads_fixed_target(&state, vt, ct).0;
            let num = (lp - lm) / (2.0 * h);
            assert!(
                (analytic - num).abs() < 1e-5,
                "analytic={analytic}, numeric={num}"
            );
        };

        let (mut p, mut m) = (net.clone(), net.clone());
        p.weights.w_val[4] += h;
        m.weights.w_val[4] -= h;
        check(p, m, g.w_val[4]);

        let (mut p, mut m) = (net.clone(), net.clone());
        p.weights.w_cur[9] += h;
        m.weights.w_cur[9] -= h;
        check(p, m, g.w_cur[9]);

        let (mut p, mut m) = (net.clone(), net.clone());
        p.weights.w2[17] += h;
        m.weights.w2[17] -= h;
        check(p, m, g.w2[17]);

        let (mut p, mut m) = (net.clone(), net.clone());
        p.weights.w1[23] += h;
        m.weights.w1[23] -= h;
        check(p, m, g.w1[23]);
    }

    #[test]
    fn td_learning_separates_rewarding_and_penalizing_states() {
        let mut net = DopamineCriticNet::new(2026);
        let good_latent = [0.45_f32; 16];
        let bad_latent = [-0.45_f32; 16];

        for step in 0..40 {
            let ts = (step as i64) * 1_000;
            net.observe_reward_and_step(&good_latent, &good_latent, 0.85, 0.70, true, ts);
            net.observe_reward_and_step(&bad_latent, &bad_latent, -0.85, 0.10, false, ts + 500);
        }
        let batch: Vec<_> = net.replay_buffer.iter().cloned().collect();
        for _ in 0..45 {
            net.train_batch(&batch, 0.14, 1e-4);
        }

        let eval_good = net.evaluate_state(&good_latent, 0.85, true);
        let eval_bad = net.evaluate_state(&bad_latent, 0.85, false);
        assert!(
            eval_good.value_estimate > eval_bad.value_estimate + 0.5,
            "good={} vs bad={}",
            eval_good.value_estimate,
            eval_bad.value_estimate
        );
        assert!(eval_good.should_proactively_explore);
        assert!(!eval_bad.should_proactively_explore);
    }
}
