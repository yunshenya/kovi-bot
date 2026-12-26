// SPDX-License-Identifier: GPL-3.0-only
//! 决策概率埋点（Propensity / DR-OPE）、共形预测 + Online ACI 与集成分歧认知不确定性（WP-Q）。
//!
//! 理论依据：
//! 1. **Propensity Logging & Doubly Robust OPE**（Dudík et al., 2011, arXiv:1103.4601）：
//!    每次 Layer 1 / 规则 / 工具路由做决策时，记录各动作概率（propensity），
//!    使后续能用 SNIPS / DR 无偏离线评估“神经策略是否真的打败规则”，并用 Learn-then-Test 门控晋升；
//! 2. **Split Conformal / APS + Adaptive Conformal Inference (ACI)**（Angelopoulos & Bates 2021, arXiv:2107.07511；
//!    Gibbs & Candès 2021, arXiv:2106.00170）：
//!    用校准集有限样本分位数输出合法动作预测集；当预测集大小 `!= 1`（存在歧义或空集）时升级给 Layer 2，
//!    并通过 `alpha_{t+1} = alpha_t + gamma * (alpha - err_t)` 实时适应非平稳分布漂移；
//! 3. **Deep Ensembles 集成分歧**（Lakshminarayanan et al., 2017, arXiv:1612.01474）：
//!    3 个独立初始化的轻量潜态预测头，通过头间预测方差单独刻画**认知不确定性（Epistemic）**，
//!    避免把用户本身随机（偶然不确定性 Aleatoric）误判成 OOD 新场景而频繁惊动大模型。

use super::habit::DistillationConsent;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use yunxi_contracts::identity::SpaceId;

const MAX_PROPENSITY_RECORDS: usize = 512;
const MAX_CONFORMAL_WINDOW: usize = 200;
pub const ENSEMBLE_MEMBERS: usize = 3;
pub const ENSEMBLE_IN_DIM: usize = 16;
pub const ENSEMBLE_HIDDEN: usize = 12;
pub const ENSEMBLE_OUT_DIM: usize = 16;
/// 每个成员 `12*16 + 12 + 16*12 + 16 = 412` 参数，3 个成员共 `1,236` 参数。
pub const ENSEMBLE_PARAM_COUNT: usize = ENSEMBLE_MEMBERS
    * (ENSEMBLE_HIDDEN * ENSEMBLE_IN_DIM
        + ENSEMBLE_HIDDEN
        + ENSEMBLE_OUT_DIM * ENSEMBLE_HIDDEN
        + ENSEMBLE_OUT_DIM);

// ============================================================================
// 1. 决策概率埋点与 SNIPS / DR 离线策略评估
// ============================================================================

/// 候选排序分数、实际选择和日志策略的采样概率是三种不同的证据。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecisionPropensityRecord {
    #[serde(default)]
    pub live_approved: bool,
    pub id: String,
    pub at_ms: i64,
    pub space_id: String,
    pub policy_name: String,
    pub chosen_action: String,
    pub action_probs: Vec<(String, f64)>,
    #[serde(default)]
    pub chosen_propensity: Option<f64>,
    // 旧记录曾把 top-k 分数或默认 1 当作采样概率，不能自动采信。
    #[serde(default)]
    pub verified_distribution: bool,
    #[serde(default)]
    pub ranking_scores: Vec<(String, f64)>,
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub execution_status: Option<String>,
    #[serde(default)]
    pub turn: Option<u64>,
    pub escalated_to_llm: bool,
    pub conformal_set_size: usize,
    pub epistemic_uncertainty: f64,
    /// 后续回填的真实回报（如主人正向回复/工具成功 +1，嫌吵/失败 -1，静默正常 0）
    pub observed_reward: Option<f64>,
    /// 记录当时的基线价值预测（供 Doubly Robust 直接项使用）
    pub predicted_reward: f64,
}

/// 离线策略评估（OPE）报告：比较目标策略相对线上日志策略的期望回报。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpeEvaluationReport {
    pub sample_count: usize,
    pub logging_mean_reward: f64,
    pub snips_estimate: f64,
    pub doubly_robust_estimate: f64,
    pub effective_sample_size: f64,
    /// 近似 95% 置信下界（Learn-then-Test 晋升校验可用）
    pub dr_lower_ci95: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PropensityLogBuffer {
    pub records: VecDeque<DecisionPropensityRecord>,
    pub total_logged: u64,
}

fn verified_probability(probs: &[(String, f64)], chosen: &str) -> Option<f64> {
    let mut unique = std::collections::HashSet::new();
    let mut sum = 0.;
    for (name, p) in probs {
        if name.is_empty() || !unique.insert(name) || !(0.0..=1.0).contains(p) {
            return None;
        }
        sum += p;
    }
    if (sum - 1.).abs() > 1e-6 {
        return None;
    }
    probs
        .iter()
        .find(|(n, p)| n == chosen && *p > 0.)
        .map(|x| x.1)
}

impl PropensityLogBuffer {
    #[allow(clippy::too_many_arguments)]
    pub fn record_decision(
        &mut self,
        at_ms: i64,
        space_id: impl Into<String>,
        policy_name: impl Into<String>,
        chosen_action: impl Into<String>,
        action_probs: Vec<(String, f64)>,
        escalated_to_llm: bool,
        conformal_set_size: usize,
        epistemic_uncertainty: f64,
        predicted_reward: f64,
    ) -> String {
        let chosen = chosen_action.into();
        let chosen_propensity = verified_probability(&action_probs, &chosen);
        self.total_logged = self.total_logged.saturating_add(1);
        let id = format!("prop-{at_ms}-{}", self.total_logged);
        if self.records.len() >= MAX_PROPENSITY_RECORDS {
            self.records.pop_front();
        }
        self.records.push_back(DecisionPropensityRecord {
            live_approved: false,
            id: id.clone(),
            at_ms,
            space_id: space_id.into(),
            policy_name: policy_name.into(),
            chosen_action: chosen,
            action_probs,
            chosen_propensity,
            verified_distribution: chosen_propensity.is_some(),
            ranking_scores: Vec::new(),
            execution_id: None,
            execution_status: None,
            turn: None,
            escalated_to_llm,
            conformal_set_size,
            epistemic_uncertainty,
            observed_reward: None,
            predicted_reward,
        });
        id
    }

    /// 精确按决定 ID 回填一次。不得给同一空间的另一次选择赋奖。
    pub fn backfill_reward(&mut self, id: &str, reward: f64) -> bool {
        if reward.is_finite()
            && let Some(row) = self
                .records
                .iter_mut()
                .find(|r| r.id == id && r.observed_reward.is_none())
        {
            row.observed_reward = Some(reward.clamp(-2., 2.));
            return true;
        }
        false
    }

    /// 执行工单可能晚于下一轮对话完成。待审批、结果不明及用户未回复都没有回报标签。
    pub fn observe_tool_result(&mut self, execution_id: &str, status: &str) -> bool {
        let reward = match status {
            "ok" | "executed" => 1.0,
            "error" | "failed" => -1.0,
            _ => return false,
        };
        let Some(row) = self.records.iter_mut().find(|r| {
            r.execution_id.as_deref() == Some(execution_id) && r.observed_reward.is_none()
        }) else {
            return false;
        };
        row.execution_status = Some(status.to_owned());
        let id = row.id.clone();
        self.backfill_reward(&id, reward)
    }

    pub fn quarantine_legacy_scores(&mut self) {
        for row in &mut self.records {
            if !row.verified_distribution {
                row.chosen_propensity = None;
                if !row.action_probs.is_empty() {
                    row.ranking_scores = std::mem::take(&mut row.action_probs);
                }
            }
        }
    }

    pub fn export_live_jsonl(&self, consent: &DistillationConsent) -> String {
        self.records
            .iter()
            .filter(|r| {
                let space = SpaceId(r.space_id.clone());
                r.live_approved
                    && consent.allowed_live_spaces.contains(&space)
                    && consent.allows_export(&space)
            })
            .filter_map(|r| serde_json::to_string(r).ok())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 导出标准 JSONL 供离线分析或回放审计。
    pub fn export_jsonl(&self) -> String {
        self.records
            .iter()
            .filter_map(|r| serde_json::to_string(r).ok())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 用 SNIPS 与 Doubly Robust (Dudík 2011) 评估任意候选策略 `eval_prob(record, action) -> prob`。
    pub fn evaluate_policy<F>(&self, eval_prob: F) -> Option<OpeEvaluationReport>
    where
        F: Fn(&DecisionPropensityRecord, &str) -> f64,
    {
        let labeled = &self.records;
        // 禁止只拿有标签的子集报告完整策略收益。日志、支持集或回报任一未知时放弃。
        if labeled.is_empty() {
            return None;
        }

        let mut log_sum = 0.0;
        let mut w_sum = 0.0;
        let mut w_sq_sum = 0.0;
        let mut snips_num = 0.0;
        let mut dr_vals = Vec::with_capacity(labeled.len());

        for rec in labeled {
            let r = rec.observed_reward?;
            if !r.is_finite() || !rec.predicted_reward.is_finite() || !rec.verified_distribution {
                return None;
            }
            let pi_b = verified_probability(&rec.action_probs, &rec.chosen_action)?;
            if rec.chosen_propensity != Some(pi_b) {
                return None;
            }
            let mut total = 0.;
            let mut pi_e = 0.;
            for (action, logging) in &rec.action_probs {
                let p = eval_prob(rec, action);
                if !(0.0..=1.).contains(&p) || (*logging == 0. && p > 0.) {
                    return None;
                }
                total += p;
                if action == &rec.chosen_action {
                    pi_e = p;
                }
            }
            if (total - 1.).abs() > 1e-6 {
                return None;
            }
            log_sum += r;
            let w = pi_e / pi_b;
            if !w.is_finite() {
                return None;
            }
            w_sum += w;
            w_sq_sum += w * w;
            snips_num += w * r;

            // Doubly Robust: \hat{r}_i + w_i * (r_i - \hat{r}_i)
            let dr_i = rec.predicted_reward + w * (r - rec.predicted_reward);
            dr_vals.push(dr_i);
        }

        let n = labeled.len() as f64;
        let logging_mean_reward = log_sum / n;
        if w_sum <= 1e-9 || !w_sq_sum.is_finite() {
            return None;
        }
        let snips_estimate = snips_num / w_sum;
        let dr_mean = dr_vals.iter().sum::<f64>() / n;
        let dr_var = if labeled.len() > 1 {
            dr_vals.iter().map(|v| (v - dr_mean).powi(2)).sum::<f64>() / (n - 1.0)
        } else {
            0.0
        };
        let dr_se = (dr_var / n).sqrt();
        let ess = if w_sq_sum > 1e-9 {
            (w_sum * w_sum) / w_sq_sum
        } else {
            0.0
        };

        Some(OpeEvaluationReport {
            sample_count: labeled.len(),
            logging_mean_reward,
            snips_estimate,
            doubly_robust_estimate: dr_mean,
            effective_sample_size: ess,
            dr_lower_ci95: dr_mean - 1.96 * dr_se,
        })
    }
}

// ============================================================================
// 2. Split Conformal / APS + Adaptive Conformal Inference (ACI)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConformalPredictionSet {
    pub included_indices: Vec<usize>,
    pub set_size: usize,
    pub quantile_threshold: f64,
    pub alpha_t: f64,
    /// `set_size != 1`（存在多个同样可信的动作，或空集 OOD）→ 建议升级给 Layer 2 深思
    pub should_escalate: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConformalStatus {
    pub target_alpha: f64,
    pub current_alpha_t: f64,
    pub calibration_samples: usize,
    pub quantile_threshold: f64,
    pub empirical_coverage: f64,
    pub total_decisions: u64,
    pub conformal_escalations: u64,
}

/// 在线自适应共形校准器（APS 非符合性分数 + Online ACI 漂移跟踪）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdaptiveConformalCalibrator {
    pub target_alpha: f64,
    pub current_alpha_t: f64,
    pub aci_gamma: f64,
    /// 校准窗：存储最近的历史 APS 非符合性分数 `s_i ∈ [0, 1]`
    pub nonconformity_scores: VecDeque<f64>,
    pub covered_count: u64,
    pub evaluated_count: u64,
    pub total_decisions: u64,
    pub conformal_escalations: u64,
}

impl Default for AdaptiveConformalCalibrator {
    fn default() -> Self {
        Self::new(0.10, 0.05)
    }
}

impl AdaptiveConformalCalibrator {
    pub fn new(target_alpha: f64, aci_gamma: f64) -> Self {
        let mut cal = Self {
            target_alpha: target_alpha.clamp(0.01, 0.35),
            current_alpha_t: target_alpha.clamp(0.01, 0.35),
            aci_gamma: aci_gamma.clamp(0.005, 0.25),
            nonconformity_scores: VecDeque::with_capacity(MAX_CONFORMAL_WINDOW),
            covered_count: 0,
            evaluated_count: 0,
            total_decisions: 0,
            conformal_escalations: 0,
        };
        // 冷启动先验校准分位数（避免前几次决策全空集）：温和分布 0.12..0.68
        for i in 0..16 {
            let s = 0.10 + (i as f64) * 0.036;
            cal.nonconformity_scores.push_back(s);
        }
        cal
    }

    /// 计算有限样本共形分位数阈值 `q_hat = Quantile(ceil((n+1)*(1-alpha_t))/n)`。
    pub fn quantile_threshold(&self) -> f64 {
        if self.nonconformity_scores.is_empty() {
            return (1.0 - self.current_alpha_t).clamp(0.50, 0.99);
        }
        let mut sorted: Vec<f64> = self.nonconformity_scores.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let level = (((n as f64 + 1.0) * (1.0 - self.current_alpha_t)).ceil() as usize).clamp(1, n);
        sorted[level - 1].clamp(0.05, 0.999)
    }

    /// 给定动作概率分布 `probs`，构造 APS 共形预测集：
    /// 按概率降序累加，直到累积概率首次覆盖分位数阈值 `q_hat`。
    pub fn predict_set(&mut self, probs: &[f64]) -> ConformalPredictionSet {
        self.total_decisions = self.total_decisions.saturating_add(1);
        if probs.is_empty() {
            self.conformal_escalations = self.conformal_escalations.saturating_add(1);
            return ConformalPredictionSet {
                included_indices: Vec::new(),
                set_size: 0,
                quantile_threshold: self.quantile_threshold(),
                alpha_t: self.current_alpha_t,
                should_escalate: true,
            };
        }

        let q_hat = self.quantile_threshold();
        let mut order: Vec<(usize, f64)> = probs
            .iter()
            .copied()
            .enumerate()
            .map(|(i, p)| (i, if p.is_finite() { p.max(0.0) } else { 0.0 }))
            .collect();
        order.sort_by(|a, b| b.1.total_cmp(&a.1));

        let mut included = Vec::new();
        let mut cum = 0.0;
        for (idx, p) in &order {
            // APS 非符合性规则：若累积质量尚未达到 q_hat，纳入该动作
            if cum < q_hat {
                included.push(*idx);
                cum += *p;
            } else {
                break;
            }
        }

        let set_size = included.len();
        let should_escalate = set_size != 1;
        if should_escalate {
            self.conformal_escalations = self.conformal_escalations.saturating_add(1);
        }

        ConformalPredictionSet {
            included_indices: included,
            set_size,
            quantile_threshold: q_hat,
            alpha_t: self.current_alpha_t,
            should_escalate,
        }
    }

    /// 观测真实正确动作（来自 Layer 2 审计或真实反馈），更新校准窗并执行 Online ACI 漂移追踪。
    pub fn observe_ground_truth(&mut self, probs: &[f64], true_action_idx: usize) -> bool {
        if probs.is_empty() || true_action_idx >= probs.len() {
            return false;
        }
        // 计算本次预测集是否覆盖了真实动作
        let q_hat = self.quantile_threshold();
        let mut order: Vec<(usize, f64)> = probs.iter().copied().enumerate().collect();
        order.sort_by(|a, b| b.1.total_cmp(&a.1));

        let mut aps_score = 0.0;
        let mut covered = false;
        let mut cum_before = 0.0;
        for &(idx, p) in &order {
            if cum_before < q_hat && idx == true_action_idx {
                covered = true;
            }
            aps_score += p;
            if idx == true_action_idx {
                break;
            }
            cum_before += p;
        }

        self.evaluated_count = self.evaluated_count.saturating_add(1);
        if covered {
            self.covered_count = self.covered_count.saturating_add(1);
        }

        // 记录 APS 非符合性分数
        if self.nonconformity_scores.len() >= MAX_CONFORMAL_WINDOW {
            self.nonconformity_scores.pop_front();
        }
        self.nonconformity_scores
            .push_back(aps_score.clamp(0.0, 1.0));

        // Gibbs & Candès (2021) Online ACI 更新：alpha_{t+1} = alpha_t + gamma * (target_alpha - err_t)
        let err_t = if covered { 0.0 } else { 1.0 };
        self.current_alpha_t =
            (self.current_alpha_t + self.aci_gamma * (self.target_alpha - err_t)).clamp(0.01, 0.35);
        covered
    }

    pub fn status(&self) -> ConformalStatus {
        let cov = if self.evaluated_count > 0 {
            self.covered_count as f64 / self.evaluated_count as f64
        } else {
            1.0 - self.target_alpha
        };
        ConformalStatus {
            target_alpha: self.target_alpha,
            current_alpha_t: self.current_alpha_t,
            calibration_samples: self.nonconformity_scores.len(),
            quantile_threshold: self.quantile_threshold(),
            empirical_coverage: cov,
            total_decisions: self.total_decisions,
            conformal_escalations: self.conformal_escalations,
        }
    }
}

// ============================================================================
// 3. 3-头轻量潜态预测集成（Epistemic Ensemble Disagreement）
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EnsembleHead {
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
}

impl EnsembleHead {
    fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x454e_5345_4d42_4c45;
        let mut next = || -> f64 {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((s >> 11) as f64) / ((1u64 << 53) as f64) * 2.0 - 1.0
        };
        let s1 = (2.0 / ENSEMBLE_IN_DIM as f64).sqrt();
        let s2 = (2.0 / ENSEMBLE_HIDDEN as f64).sqrt();
        Self {
            w1: (0..ENSEMBLE_HIDDEN * ENSEMBLE_IN_DIM)
                .map(|_| next() * s1)
                .collect(),
            b1: (0..ENSEMBLE_HIDDEN).map(|_| next() * 0.1).collect(),
            w2: (0..ENSEMBLE_OUT_DIM * ENSEMBLE_HIDDEN)
                .map(|_| next() * s2)
                .collect(),
            b2: (0..ENSEMBLE_OUT_DIM).map(|_| next() * 0.1).collect(),
        }
    }

    #[allow(clippy::needless_range_loop)]
    fn forward(
        &self,
        x: &[f64; ENSEMBLE_IN_DIM],
    ) -> ([f64; ENSEMBLE_HIDDEN], [f64; ENSEMBLE_OUT_DIM]) {
        let mut h = [0.0_f64; ENSEMBLE_HIDDEN];
        for i in 0..ENSEMBLE_HIDDEN {
            let mut sum = self.b1[i];
            let row = i * ENSEMBLE_IN_DIM;
            for j in 0..ENSEMBLE_IN_DIM {
                sum += self.w1[row + j] * x[j];
            }
            h[i] = sum.tanh();
        }
        let mut y = [0.0_f64; ENSEMBLE_OUT_DIM];
        for i in 0..ENSEMBLE_OUT_DIM {
            let mut sum = self.b2[i];
            let row = i * ENSEMBLE_HIDDEN;
            for j in 0..ENSEMBLE_HIDDEN {
                sum += self.w2[row + j] * h[j];
            }
            y[i] = sum;
        }
        (h, y)
    }

    #[allow(clippy::needless_range_loop)]
    fn train_step(
        &mut self,
        x: &[f64; ENSEMBLE_IN_DIM],
        target: &[f64; ENSEMBLE_OUT_DIM],
        lr: f64,
    ) -> f64 {
        let (h, y) = self.forward(x);
        let mut loss = 0.0;
        let mut dy = [0.0_f64; ENSEMBLE_OUT_DIM];
        let inv_d = 1.0 / (ENSEMBLE_OUT_DIM as f64);
        for i in 0..ENSEMBLE_OUT_DIM {
            let diff = y[i] - target[i];
            loss += 0.5 * diff * diff * inv_d;
            dy[i] = diff * inv_d;
        }
        let mut dh = [0.0_f64; ENSEMBLE_HIDDEN];
        for i in 0..ENSEMBLE_OUT_DIM {
            self.b2[i] -= lr * dy[i].clamp(-2.0, 2.0);
            let row = i * ENSEMBLE_HIDDEN;
            for j in 0..ENSEMBLE_HIDDEN {
                dh[j] += dy[i] * self.w2[row + j];
                self.w2[row + j] -= lr * (dy[i] * h[j]).clamp(-2.0, 2.0);
            }
        }
        for i in 0..ENSEMBLE_HIDDEN {
            let dpre = dh[i] * (1.0 - h[i] * h[i]);
            self.b1[i] -= lr * dpre.clamp(-2.0, 2.0);
            let row = i * ENSEMBLE_IN_DIM;
            for j in 0..ENSEMBLE_IN_DIM {
                self.w1[row + j] -= lr * (dpre * x[j]).clamp(-2.0, 2.0);
            }
        }
        loss
    }
}

/// 3-头潜态预测器集成：用成员间分歧（方差）区分认知不确定性 vs 偶然噪声。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpistemicPredictorEnsemble {
    pub heads: Vec<EnsembleHead>,
    pub baseline_disagreement_ema: f64,
    pub total_updates: u64,
}

impl Default for EpistemicPredictorEnsemble {
    fn default() -> Self {
        Self::new(2026_1225)
    }
}

impl EpistemicPredictorEnsemble {
    pub fn new(seed: u64) -> Self {
        let heads = (0..ENSEMBLE_MEMBERS)
            .map(|m| EnsembleHead::init_seeded(seed.wrapping_add((m as u64 + 1) * 1009)))
            .collect();
        Self {
            heads,
            baseline_disagreement_ema: 0.08,
            total_updates: 0,
        }
    }

    pub fn param_count(&self) -> usize {
        self.heads
            .iter()
            .map(|h| h.w1.len() + h.b1.len() + h.w2.len() + h.b2.len())
            .sum()
    }

    /// 计算输入潜态的认知不确定性（3 个头预测向量间的平均方差）与相对基线倍率。
    pub fn epistemic_disagreement(&self, z_in: &[f64; ENSEMBLE_IN_DIM]) -> (f64, f64) {
        if self.heads.len() < 2 {
            return (0.0, 1.0);
        }
        let preds: Vec<[f64; ENSEMBLE_OUT_DIM]> =
            self.heads.iter().map(|h| h.forward(z_in).1).collect();
        let m = preds.len() as f64;
        let mut var_sum = 0.0;
        for d in 0..ENSEMBLE_OUT_DIM {
            let mean = preds.iter().map(|p| p[d]).sum::<f64>() / m;
            let var = preds.iter().map(|p| (p[d] - mean).powi(2)).sum::<f64>() / m;
            var_sum += var;
        }
        let disagreement = var_sum / (ENSEMBLE_OUT_DIM as f64);
        let ratio = disagreement / self.baseline_disagreement_ema.max(1e-4);
        (disagreement, ratio)
    }

    /// 在线更新全部集成成员（对见过的情境，所有头迅速收敛到条件均值 → 分歧缩小；
    /// 即使目标本身有随机噪声，条件均值依然一致，从而精准分离认知与偶然不确定性）。
    pub fn observe_transition(
        &mut self,
        z_t: &[f64; ENSEMBLE_IN_DIM],
        z_next: &[f64; ENSEMBLE_OUT_DIM],
        lr: f64,
    ) -> f64 {
        let (disagreement, _) = self.epistemic_disagreement(z_t);
        for (idx, head) in self.heads.iter_mut().enumerate() {
            // 轻微错开学习率，保留未见区域的多样性
            let head_lr = lr * (0.85 + 0.15 * (idx as f64));
            head.train_step(z_t, z_next, head_lr);
        }
        self.total_updates = self.total_updates.saturating_add(1);
        self.baseline_disagreement_ema =
            0.94 * self.baseline_disagreement_ema + 0.06 * disagreement.clamp(1e-4, 2.0);
        disagreement
    }

    /// 判断当前输入是否属于高认知不确定性（OOD 未见场景，应升级大模型）。
    pub fn is_high_epistemic(&self, z_in: &[f64; ENSEMBLE_IN_DIM]) -> bool {
        let (dis, ratio) = self.epistemic_disagreement(z_in);
        dis > 0.02 && ratio > 2.2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aci_conformal_tracks_distribution_shift_and_escalates_ambiguous_sets() {
        let mut cal = AdaptiveConformalCalibrator::new(0.10, 0.05);
        // 明确高置信分布 → 预测集大小为 1，不升级
        let sharp = cal.predict_set(&[0.95, 0.02, 0.02, 0.01]);
        assert_eq!(sharp.set_size, 1);
        assert!(!sharp.should_escalate);

        // 模糊均匀分布 → 预测集大小 > 1，触发升级
        let ambig = cal.predict_set(&[0.32, 0.30, 0.25, 0.13]);
        assert!(ambig.set_size > 1);
        assert!(ambig.should_escalate);

        // 持续遭遇分布漂移错失覆盖 → alpha_t 自动收缩（更保守、扩大预测集）
        let alpha_before = cal.current_alpha_t;
        for _ in 0..8 {
            cal.observe_ground_truth(&[0.90, 0.04, 0.03, 0.03], 3);
        }
        assert!(
            cal.current_alpha_t < alpha_before,
            "ACI should tighten alpha_t under miscoverage: before={alpha_before}, after={}",
            cal.current_alpha_t
        );
    }

    #[test]
    fn epistemic_ensemble_separates_seen_noisy_state_from_unseen_ood_state() {
        let mut ens = EpistemicPredictorEnsemble::new(42);
        let seen_z = [0.5_f64; ENSEMBLE_IN_DIM];
        let ood_z = [
            -2.5_f64, 2.0, -1.8, 2.2, -2.0, 1.9, -1.5, 2.1, -1.7, 1.6, -2.2, 2.4, -1.9, 1.8, -2.1,
            2.3,
        ];

        // 在 seen_z 上反复观测带随机正负噪声的目标（高偶然不确定性，但条件均值 = 0.2）
        for step in 0..120 {
            let noise = if step % 2 == 0 { 0.35 } else { -0.35 };
            let target = [0.2 + noise; ENSEMBLE_OUT_DIM];
            ens.observe_transition(&seen_z, &target, 0.12);
        }

        let (dis_seen, _) = ens.epistemic_disagreement(&seen_z);
        let (dis_ood, _) = ens.epistemic_disagreement(&ood_z);
        assert!(
            dis_ood > dis_seen * 3.0,
            "OOD disagreement ({dis_ood}) should vastly exceed seen noisy state ({dis_seen})"
        );
    }

    #[test]
    fn missing_propensities_stale_ids_or_incomplete_support_cannot_estimate_reward() {
        let mut b = PropensityLogBuffer::default();
        let prior = b.record_decision(
            1,
            "room",
            "tool",
            "not-ranked",
            vec![("x".into(), 1.)],
            true,
            1,
            0.,
            0.,
        );
        let next = b.record_decision(
            1,
            "room",
            "tool",
            "x",
            vec![("x".into(), 1.)],
            true,
            1,
            0.,
            0.,
        );
        assert_eq!(b.records[0].chosen_propensity, None);
        assert!(b.backfill_reward(&prior, -0.7));
        assert!(!b.backfill_reward(&prior, 0.2));
        assert_eq!(b.records[1].observed_reward, None);
        assert!(b.backfill_reward(&next, 1.));
        assert!(b.evaluate_policy(|_, _| 1.).is_none());
        b.records.pop_front();
        assert!(b.evaluate_policy(|_, _| 0.2).is_none());
        assert!(b.evaluate_policy(|_, _| 1.).is_some());
        b.records[0].verified_distribution = false;
        assert!(b.evaluate_policy(|_, _| 1.).is_none());
        b.quarantine_legacy_scores();
        assert_eq!(b.records[0].chosen_propensity, None);
    }

    #[test]
    fn propensity_log_computes_snips_and_doubly_robust_ope() {
        let mut buf = PropensityLogBuffer::default();
        for i in 0..20 {
            let act = if i % 2 == 0 { "silent" } else { "speak" };
            let probs = vec![("silent".into(), 0.5), ("speak".into(), 0.5)];
            let id =
                buf.record_decision(i * 1000, "room-1", "habit", act, probs, false, 1, 0.02, 0.2);
            let r = if act == "silent" { 0.8 } else { -0.4 };
            assert!(buf.backfill_reward(&id, r));
        }

        // 候选策略总是选 silent（真实回报 0.8）
        let rep = buf
            .evaluate_policy(|_, a| if a == "silent" { 1.0 } else { 0.0 })
            .unwrap();
        assert_eq!(rep.sample_count, 20);
        assert!((rep.logging_mean_reward - 0.2).abs() < 1e-6);
        assert!(rep.snips_estimate > 0.75);
        assert!(rep.doubly_robust_estimate > 0.75);
        assert!(rep.dr_lower_ci95 > rep.logging_mean_reward);
    }
}
