// SPDX-License-Identifier: GPL-3.0-only
//! 7×24 在线持续学习稳定性基础件（WP-Q）：
//! 1. **Schedule-Free AdamW**（Defazio et al., NeurIPS 2024）：
//!    彻底淘汰依赖预设总步数的 warmup + cosine 调度，适合无终点的在线学习；
//! 2. **ReDo / Continual Backprop 休眠神经元检测与零扰动回收**（Sokar et al., 2023, arXiv:2302.12902；
//!    Dohare et al., Nature 2024, arXiv:2306.13812）：
//!    监控隐藏层休眠神经元比例 `dormant_ratio`，对长期低效用神经元重新 Kaiming 初始化入边、
//!    置零出边（保证重置瞬间输出零跳变）并同步清空优化器动量状态，维持 7×24 可塑性；
//! 3. **Greedy Model Soup**（Wortsman et al., ICML 2022, arXiv:2203.05482）与
//!    **Learn-then-Test 配对统计晋升门控**（Angelopoulos et al., 2021, arXiv:2110.01052）。

use serde::{Deserialize, Serialize};

// ============================================================================
// 1. Schedule-Free AdamW（免预设总步数的在线自适应优化器）
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduleFreeAdamW {
    pub lr: f64,
    pub beta1: f64,
    pub beta2: f64,
    pub weight_decay: f64,
    pub eps: f64,
    /// 非平稳在线场景下 Polyak 平均步长下限（防历史权重永久僵化）
    pub min_interp_c: f64,
    pub step: u64,
    /// 基础迭代点 z
    pub z: Vec<f64>,
    /// 二阶矩估计 v
    pub v: Vec<f64>,
}

impl ScheduleFreeAdamW {
    pub fn new(initial_params: &[f64], lr: f64, weight_decay: f64) -> Self {
        Self {
            lr,
            beta1: 0.9,
            beta2: 0.999,
            weight_decay,
            eps: 1e-8,
            min_interp_c: 0.02,
            step: 0,
            z: initial_params.to_vec(),
            v: vec![0.0; initial_params.len()],
        }
    }

    pub fn ensure_synced(&mut self, params: &[f64]) {
        if self.z.len() != params.len() {
            self.z = params.to_vec();
            self.v = vec![0.0; params.len()];
            self.step = 0;
        }
    }

    /// 计算当前评估权重 `params` 对应的梯度求值点 `y = (1 - beta1) * z + beta1 * x`。
    pub fn eval_to_train_point(&self, x_params: &[f64]) -> Vec<f64> {
        if self.z.len() != x_params.len() {
            return x_params.to_vec();
        }
        let b1 = self.beta1;
        x_params
            .iter()
            .zip(self.z.iter())
            .map(|(&x, &z)| (1.0 - b1) * z + b1 * x)
            .collect()
    }

    /// 使用梯度 `grads` 执行一步 Schedule-Free AdamW 更新，直接就地更新推理权重 `x_params`。
    pub fn step_update(&mut self, x_params: &mut [f64], grads: &[f64], grad_clip: f64) {
        self.ensure_synced(x_params);
        self.step = self.step.saturating_add(1);
        let t = self.step as f64;
        let bc2 = 1.0 - self.beta2.powf(t);
        let c_t = (1.0 / t).max(self.min_interp_c);
        let b1 = self.beta1;

        for i in 0..x_params.len() {
            let g = grads[i].clamp(-grad_clip, grad_clip);
            let y_i = (1.0 - b1) * self.z[i] + b1 * x_params[i];
            self.v[i] = self.beta2 * self.v[i] + (1.0 - self.beta2) * g * g;
            let denom = (self.v[i] / bc2.max(1e-12)).sqrt() + self.eps;
            self.z[i] -= self.lr * (g / denom + self.weight_decay * y_i);
            x_params[i] = (1.0 - c_t) * x_params[i] + c_t * self.z[i];
        }
    }

    /// 供 ReDo 回收神经元时清空指定参数区间的优化器动量状态，同步 `z[idx] = new_val`。
    pub fn reset_param_slot(&mut self, idx: usize, new_val: f64) {
        if idx < self.z.len() {
            self.z[idx] = new_val;
            self.v[idx] = 0.0;
        }
    }
}

// ============================================================================
// 2. ReDo / Continual Backprop 休眠神经元追踪与零扰动重置
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RedoStats {
    pub hidden_dim: usize,
    pub dormant_count: usize,
    pub dormant_ratio: f64,
    pub total_recycled: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NeuronPlasticityTracker {
    pub act_ema: Vec<f64>,
    pub ages: Vec<u64>,
    pub dormant_threshold: f64,
    pub maturity_steps: u64,
    pub total_recycled: u64,
    pub rng_state: u64,
}

impl NeuronPlasticityTracker {
    pub fn new(hidden_dim: usize, seed: u64) -> Self {
        Self {
            act_ema: vec![0.25; hidden_dim],
            ages: vec![0; hidden_dim],
            dormant_threshold: 0.10,
            maturity_steps: 24,
            total_recycled: 0,
            rng_state: seed ^ 0x5245_444f_4342_5031,
        }
    }

    /// 每次前向传播后更新隐藏层神经元的平均绝对激活 EMA 与成熟步数。
    pub fn observe_activations(&mut self, hidden_acts: &[f64]) {
        if self.act_ema.len() != hidden_acts.len() {
            self.act_ema = vec![0.25; hidden_acts.len()];
            self.ages = vec![0; hidden_acts.len()];
        }
        for (i, &a) in hidden_acts.iter().enumerate() {
            let mag = a.abs().min(20.0);
            self.act_ema[i] = 0.92 * self.act_ema[i] + 0.08 * mag;
            self.ages[i] = self.ages[i].saturating_add(1);
        }
    }

    /// 计算当前休眠神经元统计（归一化活性 `< dormant_threshold` 的占比）。
    pub fn stats(&self) -> RedoStats {
        let n = self.act_ema.len();
        if n == 0 {
            return RedoStats {
                hidden_dim: 0,
                dormant_count: 0,
                dormant_ratio: 0.0,
                total_recycled: self.total_recycled,
            };
        }
        let mean = (self.act_ema.iter().sum::<f64>() / n as f64).max(1e-8);
        let dormant_count = self
            .act_ema
            .iter()
            .filter(|&&v| (v / mean) < self.dormant_threshold)
            .count();
        RedoStats {
            hidden_dim: n,
            dormant_count,
            dormant_ratio: dormant_count as f64 / n as f64,
            total_recycled: self.total_recycled,
        }
    }

    /// 按 ReDo / Continual Backprop 规则回收休眠且已成熟的神经元（每次最多回收 `max_recycle` 个）：
    /// - 入边权重 `w_in[i, :]` 重新 Kaiming 初始化，偏置 `b_in[i]` 置 0；
    /// - 出边权重 `w_out[:, i]` 置 0（零输出扰动！）；
    /// - 若提供了 `ScheduleFreeAdamW`，同步重置对应槽位的动量/二阶矩。
    #[allow(clippy::too_many_arguments)]
    pub fn recycle_dormant_layer(
        &mut self,
        in_dim: usize,
        out_dim: usize,
        w_in: &mut [f64],
        b_in: &mut [f64],
        w_out: &mut [f64],
        mut opt_in: Option<&mut ScheduleFreeAdamW>,
        mut opt_out: Option<&mut ScheduleFreeAdamW>,
        max_recycle: usize,
    ) -> usize {
        let hidden = self.act_ema.len();
        if hidden == 0 || max_recycle == 0 {
            return 0;
        }
        let mean = (self.act_ema.iter().sum::<f64>() / hidden as f64).max(1e-8);
        let mut candidates: Vec<(usize, f64)> = self
            .act_ema
            .iter()
            .enumerate()
            .filter(|&(i, &v)| {
                self.ages[i] >= self.maturity_steps && (v / mean) < self.dormant_threshold
            })
            .map(|(i, &v)| (i, v / mean))
            .collect();
        candidates.sort_by(|a, b| a.1.total_cmp(&b.1));

        let scale = (2.0 / in_dim.max(1) as f64).sqrt();
        let mut recycled = 0usize;
        for (idx, _) in candidates.into_iter().take(max_recycle) {
            // 1) 重置入边权重（Kaiming）与偏置
            let row = idx * in_dim;
            for j in 0..in_dim {
                let new_w = (self.next_unit() * 2.0 - 1.0) * scale;
                w_in[row + j] = new_w;
                if let Some(opt) = opt_in.as_deref_mut() {
                    opt.reset_param_slot(row + j, new_w);
                }
            }
            b_in[idx] = 0.0;

            // 2) 出边置 0（保证回收当步对前向输出零破坏）
            for o in 0..out_dim {
                let slot = o * hidden + idx;
                if slot < w_out.len() {
                    w_out[slot] = 0.0;
                    if let Some(opt) = opt_out.as_deref_mut() {
                        opt.reset_param_slot(slot, 0.0);
                    }
                }
            }

            // 3) 重置该神经元年龄与活性估计
            self.ages[idx] = 0;
            self.act_ema[idx] = mean;
            self.total_recycled = self.total_recycled.saturating_add(1);
            recycled += 1;
        }
        recycled
    }

    fn next_unit(&mut self) -> f64 {
        self.rng_state = self
            .rng_state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((self.rng_state >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

// ============================================================================
// 3. Learn-then-Test 统计晋升检验 & Greedy Model Soup 权重融合
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromotionTestResult {
    pub approved: bool,
    pub mean_before: f64,
    pub mean_after: f64,
    pub mean_improvement: f64,
    pub t_stat: f64,
    pub sample_count: usize,
}

/// 配对单侧统计晋升门控（Learn-then-Test 思路）：
/// 对同一批验证样本的逐样本损失 `(before_i, after_i)` 计算配对差值 `d_i = before_i - after_i`。
/// - 样本数 `< 4` 时退化为严格改进检查 `mean_after < mean_before - 1e-6`；
/// - 样本数 `>= 4` 时要求均值为正且满足 `t_stat >= min_t_stat`（默认 `1.28` 对应单侧 90% 置信，防偶然噪声晋升）。
pub fn statistical_promotion_test(
    before_losses: &[f64],
    after_losses: &[f64],
    min_t_stat: f64,
) -> PromotionTestResult {
    let n = before_losses.len().min(after_losses.len());
    if n == 0 {
        return PromotionTestResult {
            approved: false,
            mean_before: 0.0,
            mean_after: 0.0,
            mean_improvement: 0.0,
            t_stat: 0.0,
            sample_count: 0,
        };
    }
    let nf = n as f64;
    let mean_before = before_losses[..n].iter().sum::<f64>() / nf;
    let mean_after = after_losses[..n].iter().sum::<f64>() / nf;
    let diffs: Vec<f64> = before_losses[..n]
        .iter()
        .zip(after_losses[..n].iter())
        .map(|(b, a)| b - a)
        .collect();
    let mean_imp = diffs.iter().sum::<f64>() / nf;
    if n < 4 {
        return PromotionTestResult {
            approved: mean_imp > 1e-6,
            mean_before,
            mean_after,
            mean_improvement: mean_imp,
            t_stat: if mean_imp > 0.0 { 2.0 } else { 0.0 },
            sample_count: n,
        };
    }
    let var = diffs.iter().map(|d| (d - mean_imp).powi(2)).sum::<f64>() / (nf - 1.0);
    let se = (var / nf).sqrt();
    let t_stat = if se < 1e-12 {
        if mean_imp > 1e-9 { 10.0 } else { 0.0 }
    } else {
        mean_imp / se
    };
    let approved = mean_imp > 1e-6 && t_stat >= min_t_stat;
    PromotionTestResult {
        approved,
        mean_before,
        mean_after,
        mean_improvement: mean_imp,
        t_stat,
        sample_count: n,
    }
}

/// Greedy Model Soup（Wortsman et al., 2022）：
/// 对一组 `(candidate_weights_flat, val_loss)` 按验证损失升序排列，贪心逐个尝试等权平均，
/// 仅当平均后的融合权重在验证函数 `eval_loss` 上严格更低时才纳入汤锅。
pub fn greedy_model_soup<F>(candidates: &[(Vec<f64>, f64)], eval_loss: F) -> (Vec<f64>, f64, usize)
where
    F: Fn(&[f64]) -> f64,
{
    if candidates.is_empty() {
        return (Vec::new(), f64::INFINITY, 0);
    }
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| candidates[a].1.total_cmp(&candidates[b].1));

    let mut best_weights = candidates[order[0]].0.clone();
    let mut best_loss = candidates[order[0]].1;
    let mut soup_count = 1usize;

    for &idx in order.iter().skip(1) {
        let cand = &candidates[idx].0;
        if cand.len() != best_weights.len() {
            continue;
        }
        let k = (soup_count + 1) as f64;
        let mut trial = vec![0.0_f64; best_weights.len()];
        for i in 0..best_weights.len() {
            trial[i] = (best_weights[i] * (soup_count as f64) + cand[i]) / k;
        }
        let trial_loss = eval_loss(&trial);
        if trial_loss < best_loss - 1e-7 {
            best_weights = trial;
            best_loss = trial_loss;
            soup_count += 1;
        }
    }

    (best_weights, best_loss, soup_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_free_adamw_converges_without_horizon() {
        let mut params = vec![2.5, -3.0, 1.8];
        let target = [0.5, 1.0, -0.5];
        let mut opt = ScheduleFreeAdamW::new(&params, 0.15, 1e-4);
        for _ in 0..260 {
            let y = opt.eval_to_train_point(&params);
            let grads: Vec<f64> = y.iter().zip(&target).map(|(a, b)| a - b).collect();
            opt.step_update(&mut params, &grads, 5.0);
        }
        for (p, t) in params.iter().zip(&target) {
            assert!(
                (p - t).abs() < 0.08,
                "expected convergence near {t}, got {p}"
            );
        }
    }

    #[test]
    fn redo_recycles_dormant_neurons_with_zero_output_perturbation() {
        let in_dim = 4;
        let hidden = 6;
        let out_dim = 2;
        let mut w_in = vec![0.5; hidden * in_dim];
        let mut b_in = vec![0.0; hidden];
        let mut w_out = vec![0.3; out_dim * hidden];
        let mut tracker = NeuronPlasticityTracker::new(hidden, 77);

        // 模拟 0 号神经元彻底休眠（激活恒 0），其余神经元正常活跃（激活 1.0）
        for _ in 0..40 {
            tracker.observe_activations(&[0.0, 1.0, 0.9, 1.1, 0.85, 0.95]);
        }
        let st = tracker.stats();
        assert_eq!(st.dormant_count, 1);
        assert!((st.dormant_ratio - 1.0 / 6.0).abs() < 1e-6);

        let recycled = tracker.recycle_dormant_layer(
            in_dim, out_dim, &mut w_in, &mut b_in, &mut w_out, None, None, 2,
        );
        assert_eq!(recycled, 1);
        // 0 号神经元的出边必须置 0，确保重置瞬间零输出扰动
        assert_eq!(w_out[0], 0.0);
        assert_eq!(w_out[hidden], 0.0);
    }

    #[test]
    fn greedy_soup_and_statistical_promotion_gate_work() {
        let before = [0.80, 0.75, 0.82, 0.78, 0.85, 0.79];
        let after = [0.50, 0.48, 0.51, 0.49, 0.55, 0.52];
        let res = statistical_promotion_test(&before, &after, 1.28);
        assert!(res.approved);
        assert!(res.t_stat > 5.0);

        // 两个各有相反偏移的候选，均值恰好命中真值 1.0 → soup 必胜单体
        let c1 = (vec![0.7, 1.3], 0.09);
        let c2 = (vec![1.3, 0.7], 0.09);
        let (soup, loss, count) =
            greedy_model_soup(&[c1, c2], |w| (w[0] - 1.0).powi(2) + (w[1] - 1.0).powi(2));
        assert_eq!(count, 2);
        assert!(loss < 1e-9);
        assert!((soup[0] - 1.0).abs() < 1e-6);
    }
}
