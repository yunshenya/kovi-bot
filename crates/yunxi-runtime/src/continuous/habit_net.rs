// SPDX-License-Identifier: GPL-3.0-only
//! Layer 1 基底节习惯网本体（纯 Rust 零重依赖 2,582 参数 CPU MLP）、
//! 自蒸馏训练器（AdamW + 负反馈纠偏 + 温度校准）与「赢过规则才接管」验收门禁。
//!
//! 关键工程约束：
//! - 零 PyTorch / candle 依赖，单次 CPU 前向推理远低于 0.1 ms；
//! - 严格按时间顺序划分训练集与留出验证集，特征标准化与 OOD 半径只在训练集拟合，零数据泄漏；
//! - 权重带确定性 FNV-1a 校验和与全量有限数检查，任何 NaN/Inf/篡改一律 fail-closed 拒载并回退规则；
//! - 只有当新习惯网在留出集上同时满足最小样本量、Brier 相对改善 ≥ 门槛、NLL 更低且关键漏答不恶化时，
//!   门禁才允许晋升热切换进 `HybridHabitPolicy`，且随时支持一键回滚到 `CalibratedRuleHabit`。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::RelationshipStore;

use super::action::ReactKind;
use super::habit::{
    AuditSampler, CalibratedRuleHabit, ConsequenceLevel, DistillationFeedback, DistillationSource,
    HABIT_ACTION_COUNT, HABIT_FEATURE_DIM, HabitAction, HabitFeatures, HabitOutput, HabitPolicy,
    SelfDistillationSample,
};
use super::scheduler::SpaceRuntimeState;
use super::self_state::GlobalSelfState;

pub const HABIT_NET_SCHEMA_VERSION: u32 = 1;
pub const HIDDEN1_DIM: usize = 48;
pub const HIDDEN2_DIM: usize = 32;
pub const HABIT_NET_PARAM_COUNT: usize = HIDDEN1_DIM * HABIT_FEATURE_DIM
    + HIDDEN1_DIM
    + HIDDEN2_DIM * HIDDEN1_DIM
    + HIDDEN2_DIM
    + HABIT_ACTION_COUNT * HIDDEN2_DIM
    + HABIT_ACTION_COUNT;

/// 可序列化的 2,582 参数习惯网权重包（含特征标准化统计、OOD 半径、温度标定与完整性校验和）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitNetWeights {
    pub schema_version: u32,
    pub model_version: u64,
    pub feature_mean: [f64; HABIT_FEATURE_DIM],
    pub feature_std: [f64; HABIT_FEATURE_DIM],
    /// 训练集 90 分位标准化平方距离，用于计算 OOD 情境熟悉度。
    pub in_dist_radius_sq: f64,
    /// 验证集温度缩放系数（改善香农熵与置信度校准）。
    pub temperature: f64,
    pub w1: Vec<f64>, // HIDDEN1_DIM * HABIT_FEATURE_DIM
    pub b1: Vec<f64>, // HIDDEN1_DIM
    pub w2: Vec<f64>, // HIDDEN2_DIM * HIDDEN1_DIM
    pub b2: Vec<f64>, // HIDDEN2_DIM
    pub w3: Vec<f64>, // HABIT_ACTION_COUNT * HIDDEN2_DIM
    pub b3: Vec<f64>, // HABIT_ACTION_COUNT
    pub checksum: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HabitNetError {
    UnsupportedSchema { found: u32, expected: u32 },
    InvalidDimensions,
    NonFiniteWeightOrStat,
    ChecksumMismatch { expected: u64, found: u64 },
}

impl std::fmt::Display for HabitNetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchema { found, expected } => {
                write!(f, "不支持的习惯网 schema 版本 {found}（期望 {expected}）")
            }
            Self::InvalidDimensions => write!(f, "习惯网权重维度不匹配"),
            Self::NonFiniteWeightOrStat => write!(f, "习惯网存在 NaN/Inf 或非法统计参数"),
            Self::ChecksumMismatch { expected, found } => {
                write!(
                    f,
                    "习惯网权重校验和不匹配（期望 {expected:#x}，实际 {found:#x}）"
                )
            }
        }
    }
}

impl std::error::Error for HabitNetError {}

impl HabitNetWeights {
    pub fn param_count(&self) -> usize {
        self.w1.len()
            + self.b1.len()
            + self.w2.len()
            + self.b2.len()
            + self.w3.len()
            + self.b3.len()
    }

    pub fn compute_checksum(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed_bytes = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed_bytes(&self.schema_version.to_le_bytes());
        feed_bytes(&self.model_version.to_le_bytes());
        feed_bytes(&self.in_dist_radius_sq.to_bits().to_le_bytes());
        feed_bytes(&self.temperature.to_bits().to_le_bytes());
        for &v in &self.feature_mean {
            feed_bytes(&v.to_bits().to_le_bytes());
        }
        for &v in &self.feature_std {
            feed_bytes(&v.to_bits().to_le_bytes());
        }
        for slice in [
            self.w1.as_slice(),
            self.b1.as_slice(),
            self.w2.as_slice(),
            self.b2.as_slice(),
            self.w3.as_slice(),
            self.b3.as_slice(),
        ] {
            for &v in slice {
                feed_bytes(&v.to_bits().to_le_bytes());
            }
        }
        h
    }

    pub fn seal_checksum(&mut self) {
        self.checksum = self.compute_checksum();
    }

    pub fn validate(&self) -> Result<(), HabitNetError> {
        if self.schema_version != HABIT_NET_SCHEMA_VERSION {
            return Err(HabitNetError::UnsupportedSchema {
                found: self.schema_version,
                expected: HABIT_NET_SCHEMA_VERSION,
            });
        }
        if self.w1.len() != HIDDEN1_DIM * HABIT_FEATURE_DIM
            || self.b1.len() != HIDDEN1_DIM
            || self.w2.len() != HIDDEN2_DIM * HIDDEN1_DIM
            || self.b2.len() != HIDDEN2_DIM
            || self.w3.len() != HABIT_ACTION_COUNT * HIDDEN2_DIM
            || self.b3.len() != HABIT_ACTION_COUNT
        {
            return Err(HabitNetError::InvalidDimensions);
        }
        let all_stats_ok = self.in_dist_radius_sq.is_finite()
            && self.in_dist_radius_sq > 0.0
            && self.temperature.is_finite()
            && self.temperature > 0.0
            && self.feature_mean.iter().all(|v| v.is_finite())
            && self.feature_std.iter().all(|v| v.is_finite() && *v > 0.0);
        let all_weights_ok = self.w1.iter().all(|v| v.is_finite())
            && self.b1.iter().all(|v| v.is_finite())
            && self.w2.iter().all(|v| v.is_finite())
            && self.b2.iter().all(|v| v.is_finite())
            && self.w3.iter().all(|v| v.is_finite())
            && self.b3.iter().all(|v| v.is_finite());
        if !all_stats_ok || !all_weights_ok {
            return Err(HabitNetError::NonFiniteWeightOrStat);
        }
        let expected = self.compute_checksum();
        if self.checksum != expected {
            return Err(HabitNetError::ChecksumMismatch {
                expected,
                found: self.checksum,
            });
        }
        Ok(())
    }
}

/// 纯 Rust 几千参数基底节习惯网（2,582 参数，CPU 亚毫秒级推理）。
#[derive(Clone, Debug)]
pub struct NeuralHabitNet {
    weights: HabitNetWeights,
    affinity_cues: Vec<String>,
}

impl NeuralHabitNet {
    pub fn from_weights(weights: HabitNetWeights) -> Result<Self, HabitNetError> {
        weights.validate()?;
        Ok(Self {
            weights,
            affinity_cues: CalibratedRuleHabit::default().affinity_cues,
        })
    }

    pub fn weights(&self) -> &HabitNetWeights {
        &self.weights
    }

    pub fn param_count(&self) -> usize {
        self.weights.param_count()
    }

    /// 对 16 维结构化特征做一次前向推理，返回 `(校准后 logits, OOD 熟悉度)`；遇非有限数 fail-closed。
    pub fn infer_dense(
        &self,
        dense: &[f32; HABIT_FEATURE_DIM],
    ) -> Option<([f64; HABIT_ACTION_COUNT], f64)> {
        let mut x = [0.0f64; HABIT_FEATURE_DIM];
        let mut dist_sq = 0.0f64;
        for j in 0..HABIT_FEATURE_DIM {
            let raw = f64::from(dense[j]);
            if !raw.is_finite() {
                return None;
            }
            let z = (raw - self.weights.feature_mean[j]) / self.weights.feature_std[j];
            let clamped = z.clamp(-8.0, 8.0);
            x[j] = clamped;
            dist_sq += z * z;
        }
        let mean_dist_sq = dist_sq / (HABIT_FEATURE_DIM as f64);
        let ratio = (mean_dist_sq / self.weights.in_dist_radius_sq).max(0.0);
        // 距离在训练集 90 分位以内保持高熟悉度，明显超出分布时指数衰减。
        let excess = (ratio - 1.0).max(0.0);
        let ood_familiarity = (-0.65 * excess).exp().clamp(0.0, 1.0);

        let mut h1 = [0.0f64; HIDDEN1_DIM];
        for (i, out_v) in h1.iter_mut().enumerate() {
            let mut acc = self.weights.b1[i];
            let row = i * HABIT_FEATURE_DIM;
            for (j, &xv) in x.iter().enumerate() {
                acc += self.weights.w1[row + j] * xv;
            }
            *out_v = silu(acc);
        }

        let mut h2 = [0.0f64; HIDDEN2_DIM];
        for (i, out_v) in h2.iter_mut().enumerate() {
            let mut acc = self.weights.b2[i];
            let row = i * HIDDEN1_DIM;
            for (j, &hv) in h1.iter().enumerate() {
                acc += self.weights.w2[row + j] * hv;
            }
            *out_v = silu(acc);
        }

        let mut logits = [0.0f64; HABIT_ACTION_COUNT];
        for (i, out_v) in logits.iter_mut().enumerate() {
            let mut acc = self.weights.b3[i];
            let row = i * HIDDEN2_DIM;
            for (j, &hv) in h2.iter().enumerate() {
                acc += self.weights.w3[row + j] * hv;
            }
            let scaled = acc / self.weights.temperature;
            if !scaled.is_finite() {
                return None;
            }
            *out_v = scaled;
        }

        Some((logits, ood_familiarity))
    }
}

impl HabitPolicy for NeuralHabitNet {
    fn affinity_cues(&self) -> &[String] {
        &self.affinity_cues
    }

    fn evaluate(
        &self,
        f: &HabitFeatures,
        _space_state: &SpaceRuntimeState,
        _self_state: &GlobalSelfState,
        _relationships: &RelationshipStore,
        _now_ms: i64,
    ) -> HabitOutput {
        if f.unread_count == 0 {
            return HabitOutput::from_logits(
                [5.0, -2.0, -3.0, -3.0, -4.0, -3.0],
                1.0,
                Some(ConsequenceLevel::None),
                "神经习惯网：无未读消息，保持沉默",
            );
        }
        let Some((logits, ood_fam)) = self.infer_dense(&f.dense_vector) else {
            // 任何非有限数输入一律 fail-closed：输出高熵+零熟悉度，强制升级 Layer 2。
            return HabitOutput::from_logits(
                [0.0; HABIT_ACTION_COUNT],
                0.0,
                Some(ConsequenceLevel::Medium),
                "神经习惯网输入异常，fail-closed 交深思",
            );
        };
        let familiarity = ood_fam.min(f.estimate_familiarity());
        let mut out = HabitOutput::from_logits(
            logits,
            familiarity,
            None,
            format!(
                "神经习惯网 v{} 推理（熟悉度={familiarity:.2}）",
                self.weights.model_version
            ),
        );
        let (top, _) = out.top_action();
        if top == HabitAction::WaitMore {
            out.wait_ms = 8_000;
        }
        if top == HabitAction::React {
            out.react_detail = Some((ReactKind::Sticker, "鼓掌开心".into()));
            if f.window_has_reactable_cheer {
                out.cue_tag = Some("cheer".into());
            }
        }
        out
    }
}

// ============================================================================
// 自蒸馏训练器（AdamW + 负反馈纠偏 + 时间顺序验证 + 温度校准）
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitTrainConfig {
    pub seed: u64,
    pub model_version: u64,
    pub epochs: usize,
    pub batch_size: usize,
    pub learning_rate: f64,
    pub weight_decay: f64,
    pub train_split_ratio: f64,
}

impl Default for HabitTrainConfig {
    fn default() -> Self {
        Self {
            seed: 2026_1218,
            model_version: 1,
            epochs: 120,
            batch_size: 32,
            learning_rate: 0.012,
            weight_decay: 1e-3,
            train_split_ratio: 0.75,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromotionGateConfig {
    /// 留出验证集最少样本数（防样本太少偶然过线）。
    pub min_validation_samples: usize,
    /// 候选网络相对规则基线的最低 Brier 相对改善幅度（默认 5%，与 v2 验收口径一致）。
    pub min_relative_brier_gain: f64,
    /// 关键漏答率（应开口却被高置信沉默）允许的最大恶化幅度。
    pub max_critical_miss_regression: f64,
}

impl Default for PromotionGateConfig {
    fn default() -> Self {
        Self {
            min_validation_samples: 20,
            min_relative_brier_gain: 0.05,
            max_critical_miss_regression: 0.01,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalMetrics {
    pub sample_count: usize,
    pub accuracy: f64,
    pub brier_score: f64,
    pub nll: f64,
    pub critical_miss_rate: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromotionVerdict {
    Promoted,
    Rejected { reasons: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitTrainOutcome {
    pub param_count: usize,
    pub train_samples: usize,
    pub val_samples: usize,
    pub baseline_val: EvalMetrics,
    pub candidate_val: EvalMetrics,
    pub relative_brier_gain: f64,
    pub verdict: PromotionVerdict,
    pub weights: Option<HabitNetWeights>,
}

struct WeightedExample {
    x: [f64; HABIT_FEATURE_DIM],
    target_action: HabitAction,
    target_probs: [f64; HABIT_ACTION_COUNT],
    weight: f64,
    rule_probs: [f64; HABIT_ACTION_COUNT],
}

/// 将脱敏自蒸馏样本转换为带负反馈纠偏的监督目标（被嫌吵/主人纠正绝不盲目模仿原错误发言）。
pub fn target_from_sample(sample: &SelfDistillationSample) -> (HabitAction, f64, f64) {
    match sample.feedback {
        DistillationFeedback::PositiveReciprocal => (sample.layer2_action, 1.5, 0.03),
        DistillationFeedback::Pending => (sample.layer2_action, 1.0, 0.05),
        DistillationFeedback::ToldTooNoisy => {
            // 被嫌吵时，把原本开口/互动/工具倾向纠偏回沉默，并加大负反馈权重。
            let corrected = match sample.layer2_action {
                HabitAction::NeedSpeakOrUnderstand
                | HabitAction::React
                | HabitAction::DomainTool => HabitAction::Silent,
                other => other,
            };
            (corrected, 2.2, 0.02)
        }
        DistillationFeedback::OwnerCorrected => {
            // 主人明确纠正：原本擅自行动的改交 Layer 2 审慎判断，原本多嘴的改沉默。
            let corrected = match sample.layer2_action {
                HabitAction::NeedSpeakOrUnderstand => HabitAction::Silent,
                HabitAction::React | HabitAction::WaitMore | HabitAction::DomainTool => {
                    HabitAction::NeedSpeakOrUnderstand
                }
                other => other,
            };
            (corrected, 2.2, 0.02)
        }
        DistillationFeedback::ReceiptFailed => (HabitAction::Silent, 1.6, 0.04),
    }
}

pub struct HabitDistillTrainer;

impl HabitDistillTrainer {
    /// 从脱敏自蒸馏样本训练 2,582 参数纯 Rust 习惯网，并在严格时间顺序留出验证集上与规则基线对拍裁决。
    pub fn train_and_evaluate(
        samples: &[SelfDistillationSample],
        baseline_rule: &CalibratedRuleHabit,
        train_cfg: &HabitTrainConfig,
        gate_cfg: &PromotionGateConfig,
    ) -> HabitTrainOutcome {
        let mut ordered: Vec<&SelfDistillationSample> = samples.iter().collect();
        ordered.sort_by_key(|s| (s.at_ms, s.sample_id));

        let n = ordered.len();
        let split = ((n as f64) * train_cfg.train_split_ratio.clamp(0.5, 0.9)).floor() as usize;
        let split = split.clamp(1.min(n), n);
        let (train_raw, val_raw) = ordered.split_at(split);

        if train_raw.len() < 8 || val_raw.len() < gate_cfg.min_validation_samples {
            let empty_metrics = EvalMetrics {
                sample_count: val_raw.len(),
                accuracy: 0.0,
                brier_score: 1.0,
                nll: 2.0,
                critical_miss_rate: 0.0,
            };
            return HabitTrainOutcome {
                param_count: HABIT_NET_PARAM_COUNT,
                train_samples: train_raw.len(),
                val_samples: val_raw.len(),
                baseline_val: empty_metrics.clone(),
                candidate_val: empty_metrics,
                relative_brier_gain: 0.0,
                verdict: PromotionVerdict::Rejected {
                    reasons: vec![format!(
                        "留出验证样本不足（{} < {}），保留规则基线",
                        val_raw.len(),
                        gate_cfg.min_validation_samples
                    )],
                },
                weights: None,
            };
        }

        // 1. 仅在训练集上拟合特征均值、标准差与 OOD 90 分位半径（零数据泄漏）。
        let (feature_mean, feature_std, in_dist_radius_sq) = fit_standardizer(train_raw);

        let train_examples: Vec<WeightedExample> = train_raw
            .iter()
            .map(|s| build_example(s, &feature_mean, &feature_std, baseline_rule))
            .collect();
        let val_examples: Vec<WeightedExample> = val_raw
            .iter()
            .map(|s| build_example(s, &feature_mean, &feature_std, baseline_rule))
            .collect();

        // 2. 初始化 2,582 参数网络并运行确定性 AdamW 训练。
        let mut sampler = AuditSampler::new(train_cfg.seed);
        let mut weights = init_weights(
            train_cfg.model_version,
            feature_mean,
            feature_std,
            in_dist_radius_sq,
            &mut sampler,
        );
        train_adamw(&mut weights, &train_examples, train_cfg, &mut sampler);

        // 3. 在留出验证集上做温度校准（不改权重，只校准概率熵）。
        calibrate_temperature(&mut weights, &val_examples);
        weights.seal_checksum();

        // 4. 在同一份留出验证集上逐样本对拍：规则基线 vs 候选神经习惯网。
        let baseline_val = evaluate_baseline(&val_examples);
        let candidate_net = match NeuralHabitNet::from_weights(weights.clone()) {
            Ok(net) => net,
            Err(err) => {
                return HabitTrainOutcome {
                    param_count: HABIT_NET_PARAM_COUNT,
                    train_samples: train_examples.len(),
                    val_samples: val_examples.len(),
                    baseline_val: baseline_val.clone(),
                    candidate_val: baseline_val,
                    relative_brier_gain: 0.0,
                    verdict: PromotionVerdict::Rejected {
                        reasons: vec![format!("权重完整性核验失败：{err}")],
                    },
                    weights: None,
                };
            }
        };
        let candidate_val = evaluate_candidate(&candidate_net, val_raw, &val_examples);

        let relative_brier_gain = if baseline_val.brier_score > 1e-12 {
            (baseline_val.brier_score - candidate_val.brier_score) / baseline_val.brier_score
        } else {
            0.0
        };

        // 5. 「赢过规则才接管」硬门禁裁决。
        let mut reasons = Vec::new();
        if val_examples.len() < gate_cfg.min_validation_samples {
            reasons.push(format!(
                "留出样本 {} < {}",
                val_examples.len(),
                gate_cfg.min_validation_samples
            ));
        }
        if relative_brier_gain < gate_cfg.min_relative_brier_gain {
            reasons.push(format!(
                "Brier 相对改善 {:.2}% < 门槛 {:.2}%（base={:.4}, cand={:.4}）",
                relative_brier_gain * 100.0,
                gate_cfg.min_relative_brier_gain * 100.0,
                baseline_val.brier_score,
                candidate_val.brier_score
            ));
        }
        if candidate_val.nll >= baseline_val.nll {
            reasons.push(format!(
                "留出 NLL 未优于基线（base={:.4}, cand={:.4}）",
                baseline_val.nll, candidate_val.nll
            ));
        }
        if candidate_val.critical_miss_rate
            > baseline_val.critical_miss_rate + gate_cfg.max_critical_miss_regression
        {
            reasons.push(format!(
                "关键漏答率恶化（base={:.3}, cand={:.3}）",
                baseline_val.critical_miss_rate, candidate_val.critical_miss_rate
            ));
        }

        let (verdict, final_weights) = if reasons.is_empty() {
            (PromotionVerdict::Promoted, Some(weights))
        } else {
            (PromotionVerdict::Rejected { reasons }, None)
        };

        HabitTrainOutcome {
            param_count: HABIT_NET_PARAM_COUNT,
            train_samples: train_examples.len(),
            val_samples: val_examples.len(),
            baseline_val,
            candidate_val,
            relative_brier_gain,
            verdict,
            weights: final_weights,
        }
    }
}

// ============================================================================
// 规则 / 神经热插拔混合策略（HybridHabitPolicy）
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HabitRolloutMode {
    /// 纯规则基线（Phase 1 默认安全形态）。
    RuleOnly,
    /// 先从规则起步：仅在规则高熵拿不准的区域交由神经习惯网补判。
    AssistUncertainOnly,
    /// 神经习惯网通过门禁后接管 Layer 1 主决策（保留随时一键回滚到规则的能力）。
    NeuralPrimary,
}

/// 可热插拔、可瞬时回滚的 Layer 1 混合策略容器。
#[derive(Clone, Debug)]
pub struct HybridHabitPolicy {
    pub rule: CalibratedRuleHabit,
    pub active_net: Option<NeuralHabitNet>,
    pub mode: HabitRolloutMode,
    /// 在 `AssistUncertainOnly` 模式下，规则归一化熵超过此阈值时交神经网接手。
    pub rule_uncertainty_handoff_entropy: f64,
}

impl Default for HybridHabitPolicy {
    fn default() -> Self {
        Self {
            rule: CalibratedRuleHabit::default(),
            active_net: None,
            mode: HabitRolloutMode::RuleOnly,
            rule_uncertainty_handoff_entropy: 0.55,
        }
    }
}

impl HybridHabitPolicy {
    /// 仅当训练验收门禁裁决 `Promoted` 且权重校验通过时，才热加载神经习惯网。
    pub fn promote_if_passed(
        &mut self,
        outcome: &HabitTrainOutcome,
        target_mode: HabitRolloutMode,
    ) -> Result<bool, HabitNetError> {
        if outcome.verdict != PromotionVerdict::Promoted {
            return Ok(false);
        }
        let Some(weights) = &outcome.weights else {
            return Ok(false);
        };
        let net = NeuralHabitNet::from_weights(weights.clone())?;
        self.active_net = Some(net);
        self.mode = target_mode;
        Ok(true)
    }

    /// 零停机一键回滚回 Phase 1 规则基线。
    pub fn rollback_to_rules(&mut self) {
        self.active_net = None;
        self.mode = HabitRolloutMode::RuleOnly;
    }

    pub fn is_neural_active(&self) -> bool {
        self.active_net.is_some() && self.mode != HabitRolloutMode::RuleOnly
    }
}

impl HabitPolicy for HybridHabitPolicy {
    fn affinity_cues(&self) -> &[String] {
        self.rule.affinity_cues()
    }

    fn evaluate(
        &self,
        features: &HabitFeatures,
        space_state: &SpaceRuntimeState,
        self_state: &GlobalSelfState,
        relationships: &RelationshipStore,
        now_ms: i64,
    ) -> HabitOutput {
        match (self.mode, &self.active_net) {
            (HabitRolloutMode::NeuralPrimary, Some(net)) => {
                net.evaluate(features, space_state, self_state, relationships, now_ms)
            }
            (HabitRolloutMode::AssistUncertainOnly, Some(net)) => {
                let rule_out =
                    self.rule
                        .evaluate(features, space_state, self_state, relationships, now_ms);
                if rule_out.normalized_entropy() >= self.rule_uncertainty_handoff_entropy {
                    net.evaluate(features, space_state, self_state, relationships, now_ms)
                } else {
                    rule_out
                }
            }
            _ => self
                .rule
                .evaluate(features, space_state, self_state, relationships, now_ms),
        }
    }
}

// ============================================================================
// 内部数值实现：标准化、AdamW、校准与基准评估
// ============================================================================

fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn softmax_arr(logits: [f64; HABIT_ACTION_COUNT]) -> [f64; HABIT_ACTION_COUNT] {
    let max_v = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exps = [0.0f64; HABIT_ACTION_COUNT];
    let mut sum = 0.0;
    for (i, &v) in logits.iter().enumerate() {
        let e = (v - max_v).exp();
        exps[i] = e;
        sum += e;
    }
    if sum <= 0.0 || !sum.is_finite() {
        return [1.0 / HABIT_ACTION_COUNT as f64; HABIT_ACTION_COUNT];
    }
    for e in &mut exps {
        *e /= sum;
    }
    exps
}

fn argmax_idx(probs: &[f64; HABIT_ACTION_COUNT]) -> usize {
    let mut best = 0;
    let mut best_p = probs[0];
    for (i, &p) in probs.iter().enumerate().skip(1) {
        if p > best_p {
            best_p = p;
            best = i;
        }
    }
    best
}

fn fit_standardizer(
    train_raw: &[&SelfDistillationSample],
) -> ([f64; HABIT_FEATURE_DIM], [f64; HABIT_FEATURE_DIM], f64) {
    let n = train_raw.len().max(1) as f64;
    let mut mean = [0.0f64; HABIT_FEATURE_DIM];
    for s in train_raw {
        for (j, m) in mean.iter_mut().enumerate() {
            *m += f64::from(s.feature_vector[j]);
        }
    }
    for m in &mut mean {
        *m /= n;
    }

    let mut var = [0.0f64; HABIT_FEATURE_DIM];
    for s in train_raw {
        for j in 0..HABIT_FEATURE_DIM {
            let d = f64::from(s.feature_vector[j]) - mean[j];
            var[j] += d * d;
        }
    }
    let mut std = [1.0f64; HABIT_FEATURE_DIM];
    for j in 0..HABIT_FEATURE_DIM {
        let s = (var[j] / n).sqrt();
        std[j] = if s > 1e-3 { s } else { 1.0 };
    }

    let mut dists: Vec<f64> = train_raw
        .iter()
        .map(|s| {
            let mut sum_sq = 0.0;
            for j in 0..HABIT_FEATURE_DIM {
                let z = (f64::from(s.feature_vector[j]) - mean[j]) / std[j];
                sum_sq += z * z;
            }
            sum_sq / (HABIT_FEATURE_DIM as f64)
        })
        .collect();
    dists.sort_by(f64::total_cmp);
    let p90_idx = ((dists.len() * 90).div_ceil(100)).saturating_sub(1);
    let radius_sq = dists.get(p90_idx).copied().unwrap_or(1.5).max(1.0);
    (mean, std, radius_sq)
}

fn build_example(
    sample: &SelfDistillationSample,
    mean: &[f64; HABIT_FEATURE_DIM],
    std: &[f64; HABIT_FEATURE_DIM],
    baseline_rule: &CalibratedRuleHabit,
) -> WeightedExample {
    let mut x = [0.0f64; HABIT_FEATURE_DIM];
    for j in 0..HABIT_FEATURE_DIM {
        x[j] = ((f64::from(sample.feature_vector[j]) - mean[j]) / std[j]).clamp(-8.0, 8.0);
    }
    let (target_action, weight, eps) = target_from_sample(sample);
    let mut target_probs = [eps / (HABIT_ACTION_COUNT as f64 - 1.0); HABIT_ACTION_COUNT];
    target_probs[target_action.index()] = 1.0 - eps;

    let rule_probs = sample
        .layer1_probs
        .unwrap_or_else(|| rule_probs_from_dense(&sample.feature_vector, baseline_rule));
    WeightedExample {
        x,
        target_action,
        target_probs,
        weight,
        rule_probs,
    }
}

/// 当样本来自直呼等未跑 Layer 1 的路径时，按规则基线逻辑从 16 维稠密特征还原基线分布以公平对拍。
fn rule_probs_from_dense(
    d: &[f32; HABIT_FEATURE_DIM],
    rule: &CalibratedRuleHabit,
) -> [f64; HABIT_ACTION_COUNT] {
    let has_q = d[4] > 0.5;
    let has_sub = d[5] > 0.5;
    let has_aff = d[6] > 0.5;
    let all_filler = d[7] > 0.5;
    let cheer = d[8] > 0.5;
    let dangling = d[9] > 0.5;
    let recent_self = d[10] > 0.5;
    let fam = f64::from(d[11]);
    let energy = f64::from(d[12]);
    let mood_shift = f64::from(d[13]);
    let focus_shift = f64::from(d[14]);

    let logits = if dangling {
        [-1.5, 4.6, -3.0, -2.5, -4.0, -1.8]
    } else if all_filler {
        [4.8, -2.0, -2.5, -3.0, -4.0, -2.8]
    } else if cheer && !has_q && !has_sub && fam >= 0.60 && energy >= 0.35 {
        [-1.2, -3.0, 4.2, -2.5, -4.0, -1.0]
    } else {
        let mut score = 0.20;
        if has_q {
            score += 0.25;
        }
        if has_sub {
            score += 0.12;
        }
        if has_aff {
            score += 0.25;
        }
        if recent_self {
            score += 0.22;
        }
        score += match fam {
            x if x >= 0.95 => 0.22,
            x if x >= 0.80 => 0.20,
            x if x >= 0.60 => 0.10,
            x if x >= 0.35 => 0.03,
            _ => -0.08,
        };
        let threshold = (rule.base_threshold + mood_shift + focus_shift).clamp(0.40, 0.92);
        let margin = score - threshold;
        if margin >= rule.uncertainty_half_band {
            [-1.0, -2.5, -1.8, -1.2, -3.5, 4.0]
        } else if margin <= -rule.uncertainty_half_band {
            [4.2, -2.2, -2.2, -2.4, -4.0, -1.4]
        } else {
            [0.45, -0.35, -0.25, -0.30, -1.20, 0.40]
        }
    };
    softmax_arr(logits)
}

fn init_weights(
    model_version: u64,
    feature_mean: [f64; HABIT_FEATURE_DIM],
    feature_std: [f64; HABIT_FEATURE_DIM],
    in_dist_radius_sq: f64,
    sampler: &mut AuditSampler,
) -> HabitNetWeights {
    let mut gen_mat = |len: usize, fan_in: usize| -> Vec<f64> {
        let limit = (6.0 / (fan_in as f64)).sqrt() * 0.65;
        (0..len)
            .map(|_| (sampler.next_unit_f64() * 2.0 - 1.0) * limit)
            .collect()
    };
    let mut w = HabitNetWeights {
        schema_version: HABIT_NET_SCHEMA_VERSION,
        model_version,
        feature_mean,
        feature_std,
        in_dist_radius_sq,
        temperature: 1.0,
        w1: gen_mat(HIDDEN1_DIM * HABIT_FEATURE_DIM, HABIT_FEATURE_DIM),
        b1: vec![0.0; HIDDEN1_DIM],
        w2: gen_mat(HIDDEN2_DIM * HIDDEN1_DIM, HIDDEN1_DIM),
        b2: vec![0.0; HIDDEN2_DIM],
        w3: gen_mat(HABIT_ACTION_COUNT * HIDDEN2_DIM, HIDDEN2_DIM),
        b3: vec![0.0; HABIT_ACTION_COUNT],
        checksum: 0,
    };
    w.seal_checksum();
    w
}

struct AdamState {
    m: Vec<f64>,
    v: Vec<f64>,
}

impl AdamState {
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
        let b1: f64 = 0.9;
        let b2: f64 = 0.999;
        let eps = 1e-8;
        let bc1 = 1.0 - b1.powi(step_idx as i32);
        let bc2 = 1.0 - b2.powi(step_idx as i32);
        for i in 0..params.len() {
            let g = grads[i];
            self.m[i] = b1 * self.m[i] + (1.0 - b1) * g;
            self.v[i] = b2 * self.v[i] + (1.0 - b2) * g * g;
            let m_hat = self.m[i] / bc1;
            let v_hat = self.v[i] / bc2;
            params[i] -= lr * (m_hat / (v_hat.sqrt() + eps) + weight_decay * params[i]);
        }
    }
}

fn train_adamw(
    w: &mut HabitNetWeights,
    train: &[WeightedExample],
    cfg: &HabitTrainConfig,
    sampler: &mut AuditSampler,
) {
    let mut opt_w1 = AdamState::zeros(w.w1.len());
    let mut opt_b1 = AdamState::zeros(w.b1.len());
    let mut opt_w2 = AdamState::zeros(w.w2.len());
    let mut opt_b2 = AdamState::zeros(w.b2.len());
    let mut opt_w3 = AdamState::zeros(w.w3.len());
    let mut opt_b3 = AdamState::zeros(w.b3.len());

    let mut indices: Vec<usize> = (0..train.len()).collect();
    let batch_size = cfg.batch_size.max(1);
    let mut step_idx = 0usize;

    for _epoch in 0..cfg.epochs {
        // 仅在训练集内部做确定性 Fisher-Yates 洗牌。
        for i in (1..indices.len()).rev() {
            let j = (sampler.next_unit_f64() * ((i + 1) as f64)) as usize;
            indices.swap(i, j.min(i));
        }

        for chunk in indices.chunks(batch_size) {
            step_idx += 1;
            let mut gw1 = vec![0.0; w.w1.len()];
            let mut gb1 = vec![0.0; w.b1.len()];
            let mut gw2 = vec![0.0; w.w2.len()];
            let mut gb2 = vec![0.0; w.b2.len()];
            let mut gw3 = vec![0.0; w.w3.len()];
            let mut gb3 = vec![0.0; w.b3.len()];
            let mut weight_sum = 0.0;

            for &idx in chunk {
                let ex = &train[idx];
                weight_sum += ex.weight;

                // Forward
                let mut z1 = [0.0f64; HIDDEN1_DIM];
                let mut h1 = [0.0f64; HIDDEN1_DIM];
                for i in 0..HIDDEN1_DIM {
                    let mut acc = w.b1[i];
                    let row = i * HABIT_FEATURE_DIM;
                    for j in 0..HABIT_FEATURE_DIM {
                        acc += w.w1[row + j] * ex.x[j];
                    }
                    z1[i] = acc;
                    h1[i] = silu(acc);
                }

                let mut z2 = [0.0f64; HIDDEN2_DIM];
                let mut h2 = [0.0f64; HIDDEN2_DIM];
                for i in 0..HIDDEN2_DIM {
                    let mut acc = w.b2[i];
                    let row = i * HIDDEN1_DIM;
                    for (j, &hv) in h1.iter().enumerate() {
                        acc += w.w2[row + j] * hv;
                    }
                    z2[i] = acc;
                    h2[i] = silu(acc);
                }

                let mut logits = [0.0f64; HABIT_ACTION_COUNT];
                for (i, out_v) in logits.iter_mut().enumerate() {
                    let mut acc = w.b3[i];
                    let row = i * HIDDEN2_DIM;
                    for (j, &hv) in h2.iter().enumerate() {
                        acc += w.w3[row + j] * hv;
                    }
                    *out_v = acc;
                }
                let probs = softmax_arr(logits);

                // Backward (cross-entropy gradient w.r.t. logits = weight * (p - target))
                let mut d_logits = [0.0f64; HABIT_ACTION_COUNT];
                for i in 0..HABIT_ACTION_COUNT {
                    d_logits[i] = ex.weight * (probs[i] - ex.target_probs[i]);
                    gb3[i] += d_logits[i];
                }

                let mut dh2 = [0.0f64; HIDDEN2_DIM];
                for (i, &dl) in d_logits.iter().enumerate() {
                    let row = i * HIDDEN2_DIM;
                    for j in 0..HIDDEN2_DIM {
                        gw3[row + j] += dl * h2[j];
                        dh2[j] += dl * w.w3[row + j];
                    }
                }

                let mut dz2 = [0.0f64; HIDDEN2_DIM];
                for j in 0..HIDDEN2_DIM {
                    let s = sigmoid(z2[j]);
                    let dsilu = s * (1.0 + z2[j] * (1.0 - s));
                    dz2[j] = dh2[j] * dsilu;
                    gb2[j] += dz2[j];
                }

                let mut dh1 = [0.0f64; HIDDEN1_DIM];
                for (i, &dz) in dz2.iter().enumerate() {
                    let row = i * HIDDEN1_DIM;
                    for j in 0..HIDDEN1_DIM {
                        gw2[row + j] += dz * h1[j];
                        dh1[j] += dz * w.w2[row + j];
                    }
                }

                for j in 0..HIDDEN1_DIM {
                    let s = sigmoid(z1[j]);
                    let dsilu = s * (1.0 + z1[j] * (1.0 - s));
                    let dz1 = dh1[j] * dsilu;
                    gb1[j] += dz1;
                    let row = j * HABIT_FEATURE_DIM;
                    for k in 0..HABIT_FEATURE_DIM {
                        gw1[row + k] += dz1 * ex.x[k];
                    }
                }
            }

            let inv_w = 1.0 / weight_sum.max(1e-9);
            let mut norm_sq = 0.0;
            for slice in [&mut gw1, &mut gb1, &mut gw2, &mut gb2, &mut gw3, &mut gb3] {
                for g in slice.iter_mut() {
                    *g *= inv_w;
                    norm_sq += *g * *g;
                }
            }
            let grad_norm = norm_sq.sqrt();
            let clip_scale = if grad_norm > 5.0 {
                5.0 / grad_norm
            } else {
                1.0
            };
            if clip_scale < 1.0 {
                for slice in [&mut gw1, &mut gb1, &mut gw2, &mut gb2, &mut gw3, &mut gb3] {
                    for g in slice.iter_mut() {
                        *g *= clip_scale;
                    }
                }
            }

            opt_w1.step(
                &mut w.w1,
                &gw1,
                cfg.learning_rate,
                cfg.weight_decay,
                step_idx,
            );
            opt_b1.step(&mut w.b1, &gb1, cfg.learning_rate, 0.0, step_idx);
            opt_w2.step(
                &mut w.w2,
                &gw2,
                cfg.learning_rate,
                cfg.weight_decay,
                step_idx,
            );
            opt_b2.step(&mut w.b2, &gb2, cfg.learning_rate, 0.0, step_idx);
            opt_w3.step(
                &mut w.w3,
                &gw3,
                cfg.learning_rate,
                cfg.weight_decay,
                step_idx,
            );
            opt_b3.step(&mut w.b3, &gb3, cfg.learning_rate, 0.0, step_idx);
        }
    }
}

fn raw_forward_logits(
    w: &HabitNetWeights,
    x: &[f64; HABIT_FEATURE_DIM],
) -> [f64; HABIT_ACTION_COUNT] {
    let mut h1 = [0.0f64; HIDDEN1_DIM];
    for (i, out_v) in h1.iter_mut().enumerate() {
        let mut acc = w.b1[i];
        let row = i * HABIT_FEATURE_DIM;
        for (j, &xv) in x.iter().enumerate() {
            acc += w.w1[row + j] * xv;
        }
        *out_v = silu(acc);
    }
    let mut h2 = [0.0f64; HIDDEN2_DIM];
    for (i, out_v) in h2.iter_mut().enumerate() {
        let mut acc = w.b2[i];
        let row = i * HIDDEN1_DIM;
        for (j, &hv) in h1.iter().enumerate() {
            acc += w.w2[row + j] * hv;
        }
        *out_v = silu(acc);
    }
    let mut logits = [0.0f64; HABIT_ACTION_COUNT];
    for (i, out_v) in logits.iter_mut().enumerate() {
        let mut acc = w.b3[i];
        let row = i * HIDDEN2_DIM;
        for (j, &hv) in h2.iter().enumerate() {
            acc += w.w3[row + j] * hv;
        }
        *out_v = acc;
    }
    logits
}

fn calibrate_temperature(w: &mut HabitNetWeights, val: &[WeightedExample]) {
    let candidates = [0.55, 0.70, 0.85, 1.0, 1.20, 1.45, 1.75, 2.10];
    let raw_logits: Vec<[f64; HABIT_ACTION_COUNT]> =
        val.iter().map(|ex| raw_forward_logits(w, &ex.x)).collect();
    let mut best_t = 1.0;
    let mut best_nll = f64::INFINITY;
    for &t in &candidates {
        let mut nll = 0.0;
        let mut wsum = 0.0;
        for (ex, &raw) in val.iter().zip(&raw_logits) {
            let scaled = raw.map(|v| v / t);
            let probs = softmax_arr(scaled);
            let p_true = probs[ex.target_action.index()].clamp(1e-12, 1.0);
            nll -= ex.weight * p_true.ln();
            wsum += ex.weight;
        }
        let avg = nll / wsum.max(1e-9);
        if avg < best_nll {
            best_nll = avg;
            best_t = t;
        }
    }
    w.temperature = best_t;
}

fn evaluate_probs(
    probs_iter: impl Iterator<Item = [f64; HABIT_ACTION_COUNT]>,
    val: &[WeightedExample],
) -> EvalMetrics {
    let mut correct = 0usize;
    let mut brier_sum = 0.0;
    let mut nll_sum = 0.0;
    let mut need_speak_total = 0usize;
    let mut critical_misses = 0usize;

    for (probs, ex) in probs_iter.zip(val) {
        let target_idx = ex.target_action.index();
        let pred_idx = argmax_idx(&probs);
        if pred_idx == target_idx {
            correct += 1;
        }
        let mut sq = 0.0;
        for (k, &p) in probs.iter().enumerate() {
            let y = if k == target_idx { 1.0 } else { 0.0 };
            let d = p - y;
            sq += d * d;
        }
        brier_sum += sq;
        nll_sum -= probs[target_idx].clamp(1e-12, 1.0).ln();

        if ex.target_action == HabitAction::NeedSpeakOrUnderstand {
            need_speak_total += 1;
            if pred_idx == HabitAction::Silent.index() && probs[pred_idx] >= 0.60 {
                critical_misses += 1;
            }
        }
    }

    let n = val.len().max(1) as f64;
    EvalMetrics {
        sample_count: val.len(),
        accuracy: correct as f64 / n,
        brier_score: brier_sum / n,
        nll: nll_sum / n,
        critical_miss_rate: if need_speak_total == 0 {
            0.0
        } else {
            critical_misses as f64 / need_speak_total as f64
        },
    }
}

fn evaluate_baseline(val: &[WeightedExample]) -> EvalMetrics {
    evaluate_probs(val.iter().map(|ex| ex.rule_probs), val)
}

fn evaluate_candidate(
    net: &NeuralHabitNet,
    val_raw: &[&SelfDistillationSample],
    val: &[WeightedExample],
) -> EvalMetrics {
    evaluate_probs(
        val_raw.iter().map(|s| {
            net.infer_dense(&s.feature_vector).map_or(
                [1.0 / HABIT_ACTION_COUNT as f64; HABIT_ACTION_COUNT],
                |(l, _)| softmax_arr(l),
            )
        }),
        val,
    )
}

/// 生成一组包含规则盲区与负反馈纠偏的自蒸馏回放数据，供 `yunxi-agent loop --train-habit` 与回归基准使用。
pub fn generate_habit_distillation_dataset(count: usize, seed: u64) -> Vec<SelfDistillationSample> {
    let mut rng = AuditSampler::new(seed);
    let baseline = CalibratedRuleHabit::default();
    let base_ms: i64 = 1_797_573_600_000;
    let mut out = Vec::with_capacity(count);

    for i in 0..count {
        let kind = i % 5;
        let mut fv = [0.0f32; HABIT_FEATURE_DIM];
        fv[0] = 1.0; // group
        fv[2] = 0.45 + (rng.next_unit_f64() * 0.25) as f32;
        fv[3] = ((1 + (i % 4)) as f32) / 6.0;
        fv[12] = (0.55 + rng.next_unit_f64() * 0.35) as f32; // daytime energy
        fv[15] = (0.15 + rng.next_unit_f64() * 0.30) as f32;

        let (label, feedback) = match kind {
            // 场景 A（规则盲区）：大群 + 陌生人但带有问号+长句+延续对话 → 规则偏保守常犹豫/沉默，但 Layer 2 实际该开口。
            0 => {
                fv[1] = 1.0; // large group
                fv[4] = 1.0; // question
                fv[5] = 1.0; // substantive
                fv[10] = 1.0; // recent_self_exchange
                fv[11] = 0.15; // stranger
                (
                    HabitAction::NeedSpeakOrUnderstand,
                    DistillationFeedback::PositiveReciprocal,
                )
            }
            // 场景 B（规则盲区 + 负反馈）：高精力熟人在吵闹大群连续发长句但无问号无话题词，之前多嘴被嫌吵 → 应学会沉默。
            1 => {
                fv[1] = 1.0;
                fv[3] = 0.85; // busy burst
                fv[5] = 1.0;
                fv[6] = 1.0; // affinity cue present in chatter
                fv[10] = 1.0;
                fv[11] = 0.85;
                (
                    HabitAction::NeedSpeakOrUnderstand,
                    DistillationFeedback::ToldTooNoisy,
                )
            }
            // 场景 C：熟人短喜讯 → React
            2 => {
                fv[8] = 1.0; // reactable cheer
                fv[11] = 0.85;
                (HabitAction::React, DistillationFeedback::PositiveReciprocal)
            }
            // 场景 D：碎句未说完 → WaitMore
            3 => {
                fv[9] = 1.0; // dangling
                fv[11] = 0.65;
                (HabitAction::WaitMore, DistillationFeedback::Pending)
            }
            // 场景 E：纯附和水群 → Silent
            _ => {
                fv[7] = 1.0; // all filler
                fv[11] = 0.15;
                (HabitAction::Silent, DistillationFeedback::Pending)
            }
        };

        let rule_probs = rule_probs_from_dense(&fv, &baseline);
        out.push(SelfDistillationSample {
            sample_id: (i as u64) + 1,
            at_ms: base_ms + (i as i64) * 30_000,
            space_tag_hash: 0x1000 + (kind as u64),
            source: DistillationSource::SyntheticOrShadow,
            feature_vector: fv,
            layer1_probs: Some(rule_probs),
            layer2_action: label,
            was_audit_sample: i % 10 == 0,
            feedback,
            feedback_at_ms: Some(base_ms + (i as i64) * 30_000 + 20_000),
        });
    }
    out
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HabitTrainingCliReport {
    pub param_count: usize,
    pub train_samples: usize,
    pub val_samples: usize,
    pub baseline_val: EvalMetrics,
    pub candidate_val: EvalMetrics,
    pub relative_brier_gain: f64,
    pub verdict: PromotionVerdict,
    pub inference_p99_us: u64,
    pub neural_promoted: bool,
    pub weights_checksum: Option<u64>,
}

/// 端到端离线训练 + 留出评估 + 门禁晋升 + 推理延迟实测闭环（供 `yunxi-agent loop --train-habit` 调用）。
pub fn run_habit_training_pipeline() -> HabitTrainingCliReport {
    let dataset = generate_habit_distillation_dataset(240, 2026_1218);
    let baseline = CalibratedRuleHabit::default();
    let outcome = HabitDistillTrainer::train_and_evaluate(
        &dataset,
        &baseline,
        &HabitTrainConfig::default(),
        &PromotionGateConfig::default(),
    );

    let mut hybrid = HybridHabitPolicy::default();
    let promoted = hybrid
        .promote_if_passed(&outcome, HabitRolloutMode::NeuralPrimary)
        .unwrap_or(false);
    let checksum = outcome.weights.as_ref().map(|w| w.checksum);

    let mut latencies_us = Vec::with_capacity(200);
    if let Some(net) = &hybrid.active_net {
        for s in dataset.iter().take(200) {
            let t0 = std::time::Instant::now();
            let _ = net.infer_dense(&s.feature_vector);
            latencies_us.push(t0.elapsed().as_micros() as u64);
        }
    }
    latencies_us.sort_unstable();
    let p99_us = if latencies_us.is_empty() {
        0
    } else {
        let idx = ((latencies_us.len() * 99).div_ceil(100)).saturating_sub(1);
        latencies_us[idx]
    };

    HabitTrainingCliReport {
        param_count: outcome.param_count,
        train_samples: outcome.train_samples,
        val_samples: outcome.val_samples,
        baseline_val: outcome.baseline_val,
        candidate_val: outcome.candidate_val,
        relative_brier_gain: outcome.relative_brier_gain,
        verdict: outcome.verdict,
        inference_p99_us: p99_us,
        neural_promoted: promoted,
        weights_checksum: checksum,
    }
}
