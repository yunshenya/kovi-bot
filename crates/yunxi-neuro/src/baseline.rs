//! 决策前基线：逻辑回归（无交互）+ 单元查找表（有交互）。
//!
//! 规则决策本身就是标签，所以模型评估是「模仿规则 + 是否比最强基线更好」。
//! 闸门必须超过最强基线，而不是恒为 1.0 的 `propensity >= 0.5`。

use crate::features::{TurnReplayRow, trivial_baseline_features};
use std::collections::HashMap;

/// 线性逻辑回归：`attention` 四类 + `event_type` 九类 one-hot。
#[derive(Debug, Clone)]
pub struct TrivialFeatureBaseline {
    weights: Vec<f32>,
    bias: f32,
    threshold: f32,
}

impl TrivialFeatureBaseline {
    #[must_use]
    pub fn predict_logit(&self, row: &TurnReplayRow) -> f32 {
        let x = trivial_baseline_features(row);
        debug_assert_eq!(x.len(), self.weights.len());
        let mut z = self.bias;
        for (weight, value) in self.weights.iter().zip(x.iter()) {
            z += weight * value;
        }
        z
    }

    #[must_use]
    pub fn predict_proba(&self, row: &TurnReplayRow) -> f32 {
        let z = self.predict_logit(row).clamp(-20.0, 20.0);
        1.0 / (1.0 + (-z).exp())
    }

    #[must_use]
    pub fn threshold(&self) -> f32 {
        self.threshold
    }

    #[must_use]
    pub fn with_threshold(mut self, threshold: f32) -> Self {
        self.threshold = threshold;
        self
    }

    #[must_use]
    pub fn predict_speak(&self, row: &TurnReplayRow) -> bool {
        self.predict_proba(row) >= self.threshold
    }
}

/// Lookup-table cell: attention × event_type × priority × scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LookupCellKey {
    pub attention: String,
    pub event_type: String,
    pub priority: String,
    pub scope: String,
}

impl LookupCellKey {
    #[must_use]
    pub fn from_row(row: &TurnReplayRow) -> Self {
        Self {
            attention: row.attention.clone(),
            event_type: row.event_type.clone(),
            priority: canon_priority(&row.priority),
            scope: row.scope_kind.clone(),
        }
    }
}

fn canon_priority(priority: &str) -> String {
    let lowered = priority.to_lowercase();
    if lowered == "critical" {
        "high".to_string()
    } else {
        lowered
    }
}

/// Laplace-smoothed speak rate per (attention, event_type, priority, scope) cell.
#[derive(Debug, Clone)]
pub struct LookupTableBaseline {
    rates: HashMap<LookupCellKey, f32>,
    global_rate: f32,
    threshold: f32,
}

impl LookupTableBaseline {
    #[must_use]
    pub fn threshold(&self) -> f32 {
        self.threshold
    }

    #[must_use]
    pub fn with_threshold(mut self, threshold: f32) -> Self {
        self.threshold = threshold;
        self
    }

    #[must_use]
    pub fn predict_proba(&self, row: &TurnReplayRow) -> f32 {
        self.rates
            .get(&LookupCellKey::from_row(row))
            .copied()
            .unwrap_or(self.global_rate)
    }

    #[must_use]
    pub fn predict_speak(&self, row: &TurnReplayRow) -> bool {
        self.predict_proba(row) >= self.threshold
    }
}

/// Fit a Laplace-smoothed lookup table (`α = 1`) on `rows`. Threshold starts at 0.5.
#[must_use]
pub fn train_lookup_table_baseline(rows: &[TurnReplayRow], alpha: f32) -> LookupTableBaseline {
    let alpha = alpha.max(0.0);
    let mut speak: HashMap<LookupCellKey, usize> = HashMap::new();
    let mut total: HashMap<LookupCellKey, usize> = HashMap::new();
    let mut global_speak = 0usize;
    for row in rows {
        let key = LookupCellKey::from_row(row);
        *total.entry(key.clone()).or_insert(0) += 1;
        if row.chosen_action == "speak" {
            *speak.entry(key).or_insert(0) += 1;
            global_speak += 1;
        }
    }
    let n = rows.len() as f32;
    let global_rate = if n == 0.0 {
        0.5
    } else {
        (global_speak as f32 + alpha) / (n + 2.0 * alpha)
    };
    let rates = total
        .into_iter()
        .map(|(key, count)| {
            let pos = speak.get(&key).copied().unwrap_or(0) as f32;
            let rate = (pos + alpha) / (count as f32 + 2.0 * alpha);
            (key, rate)
        })
        .collect();
    LookupTableBaseline {
        rates,
        global_rate,
        threshold: 0.5,
    }
}

/// F1 of the stronger of the supplied baselines.
#[must_use]
pub fn strongest_baseline_f1(f1s: &[f32]) -> f32 {
    f1s.iter().copied().fold(0.0, f32::max)
}

/// Shared train/eval contract: tune thresholds on the training tail, then
/// refit both baselines on all training rows. No validation/test rows enter.
/// A neural `--no-refit` experiment must not weaken its competitors.
pub fn calibrated_baselines(
    rows: &[TurnReplayRow],
    holdout_fraction: f32,
) -> (TrivialFeatureBaseline, LookupTableBaseline) {
    let (fit, hold) = crate::split_holdout(rows, holdout_fraction);
    let lr = train_trivial_feature_baseline(fit, 80);
    let lookup = train_lookup_table_baseline(fit, 1.0);
    if hold.is_empty() {
        return (lr, lookup);
    }
    let labels: Vec<bool> = hold
        .iter()
        .map(|row| row.chosen_action == "speak")
        .collect();
    let lr_scores: Vec<f32> = hold.iter().map(|row| lr.predict_proba(row)).collect();
    let lookup_scores: Vec<f32> = hold.iter().map(|row| lookup.predict_proba(row)).collect();
    let grid = crate::default_threshold_grid();
    let (lr_threshold, _) = crate::tune_binary_threshold(&lr_scores, &labels, &grid);
    let (lookup_threshold, _) = crate::tune_binary_threshold(&lookup_scores, &labels, &grid);
    (
        train_trivial_feature_baseline(rows, 80).with_threshold(lr_threshold),
        train_lookup_table_baseline(rows, 1.0).with_threshold(lookup_threshold),
    )
}

/// 在训练集上拟合平凡特征逻辑回归。
pub fn train_trivial_feature_baseline(
    rows: &[TurnReplayRow],
    epochs: usize,
) -> TrivialFeatureBaseline {
    let dim = trivial_baseline_features(&TurnReplayRow {
        salience: 0,
        attention: String::new(),
        priority: String::new(),
        scope_kind: String::new(),
        event_type: String::new(),
        state_delta_lines: 0,
        chosen_action: String::new(),
        hour_of_day: None,
        ..TurnReplayRow::default()
    })
    .len();

    let mut weights = vec![0.0f32; dim];
    let mut bias = 0.0f32;
    if rows.is_empty() {
        return TrivialFeatureBaseline {
            weights,
            bias,
            threshold: 0.5,
        };
    }

    let speak_rate = rows
        .iter()
        .filter(|row| row.chosen_action == "speak")
        .count() as f32
        / rows.len() as f32;
    let pos_weight = 1.0 / speak_rate.max(0.01);
    let lr = 0.2;

    for _ in 0..epochs {
        let mut grad_w = vec![0.0f32; dim];
        let mut grad_b = 0.0f32;
        for row in rows {
            let x = trivial_baseline_features(row);
            let mut z = bias;
            for (weight, value) in weights.iter().zip(x.iter()) {
                z += weight * value;
            }
            let pred = 1.0 / (1.0 + (-z.clamp(-20.0, 20.0)).exp());
            let y = f32::from(row.chosen_action == "speak");
            let weight = if y > 0.5 { pos_weight } else { 1.0 };
            let err = weight * (pred - y);
            for (grad, value) in grad_w.iter_mut().zip(x.iter()) {
                *grad += err * value;
            }
            grad_b += err;
        }
        let n = rows.len() as f32;
        for (weight, grad) in weights.iter_mut().zip(grad_w.iter()) {
            *weight -= lr * grad / n;
        }
        bias -= lr * grad_b / n;
    }

    TrivialFeatureBaseline {
        weights,
        bias,
        threshold: 0.5,
    }
}

/// Speak 精确率 / 召回 / F1 / 准确率。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClassMetrics {
    pub precision: f32,
    pub recall: f32,
    pub f1: f32,
    pub accuracy: f32,
    pub true_positives: usize,
    pub false_positives: usize,
    pub true_negatives: usize,
    pub false_negatives: usize,
}

impl ClassMetrics {
    #[must_use]
    pub fn from_counts(tp: usize, fp: usize, tn: usize, fn_count: usize) -> Self {
        let precision = if tp + fp > 0 {
            tp as f32 / (tp + fp) as f32
        } else {
            0.0
        };
        let recall = if tp + fn_count > 0 {
            tp as f32 / (tp + fn_count) as f32
        } else {
            0.0
        };
        let f1 = if precision + recall > 0.0 {
            2.0 * precision * recall / (precision + recall)
        } else {
            0.0
        };
        let total = tp + fp + tn + fn_count;
        let accuracy = if total > 0 {
            (tp + tn) as f32 / total as f32
        } else {
            0.0
        };
        Self {
            precision,
            recall,
            f1,
            accuracy,
            true_positives: tp,
            false_positives: fp,
            true_negatives: tn,
            false_negatives: fn_count,
        }
    }

    #[must_use]
    pub fn positives(&self) -> usize {
        self.true_positives + self.false_negatives
    }
}

/// 二项比例的 Wilson 95% 置信区间。
#[must_use]
pub fn wilson_interval(successes: usize, n: usize) -> (f32, f32) {
    if n == 0 {
        return (0.0, 1.0);
    }
    let z = 1.96f64;
    let n = n as f64;
    let phat = successes as f64 / n;
    let z2 = z * z;
    let denom = 1.0 + z2 / n;
    let center = (phat + z2 / (2.0 * n)) / denom;
    let margin = (z / denom) * (phat * (1.0 - phat) / n + z2 / (4.0 * n * n)).sqrt();
    (
        ((center - margin).max(0.0)) as f32,
        ((center + margin).min(1.0)) as f32,
    )
}

pub fn evaluate_scores(scores: &[f32], labels: &[bool], threshold: f32) -> ClassMetrics {
    debug_assert_eq!(scores.len(), labels.len());
    let mut tp = 0;
    let mut fp = 0;
    let mut tn = 0;
    let mut fn_count = 0;
    for (&score, &truth) in scores.iter().zip(labels.iter()) {
        let pred = score >= threshold;
        match (pred, truth) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, false) => tn += 1,
            (false, true) => fn_count += 1,
        }
    }
    ClassMetrics::from_counts(tp, fp, tn, fn_count)
}

pub fn evaluate_binary(
    pred_speak: impl Fn(&TurnReplayRow) -> bool,
    rows: &[TurnReplayRow],
) -> ClassMetrics {
    let mut tp = 0;
    let mut fp = 0;
    let mut tn = 0;
    let mut fn_count = 0;
    for row in rows {
        let pred = pred_speak(row);
        let truth = row.chosen_action == "speak";
        match (pred, truth) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, false) => tn += 1,
            (false, true) => fn_count += 1,
        }
    }
    ClassMetrics::from_counts(tp, fp, tn, fn_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_baselines_refit_all_training_rows_and_keep_holdout_thresholds() {
        let mut rows = vec![xor_row("attend", "message_received", false); 80];
        rows.extend(vec![xor_row("attend", "message_received", true); 20]);
        let (fit, hold) = crate::split_holdout(&rows, 0.2);
        let labels = vec![true; hold.len()];
        let fit_lr = train_trivial_feature_baseline(fit, 80);
        let fit_lookup = train_lookup_table_baseline(fit, 1.0);
        let lr_scores: Vec<_> = hold.iter().map(|r| fit_lr.predict_proba(r)).collect();
        let lookup_scores: Vec<_> = hold.iter().map(|r| fit_lookup.predict_proba(r)).collect();
        let lr_t =
            crate::tune_binary_threshold(&lr_scores, &labels, &crate::default_threshold_grid()).0;
        let lookup_t =
            crate::tune_binary_threshold(&lookup_scores, &labels, &crate::default_threshold_grid())
                .0;
        let (lr, lookup) = calibrated_baselines(&rows, 0.2);
        assert_eq!(lr.threshold(), lr_t);
        assert_eq!(lookup.threshold(), lookup_t);
        assert_eq!(
            lr.predict_proba(&rows[0]),
            train_trivial_feature_baseline(&rows, 80).predict_proba(&rows[0])
        );
        assert_eq!(
            lookup.predict_proba(&rows[0]),
            train_lookup_table_baseline(&rows, 1.0).predict_proba(&rows[0])
        );
        assert_ne!(lr.predict_proba(&rows[0]), fit_lr.predict_proba(&rows[0]));
        assert_ne!(
            lookup.predict_proba(&rows[0]),
            fit_lookup.predict_proba(&rows[0])
        );
    }

    fn row(attention: &str, event_type: &str, speak: bool) -> TurnReplayRow {
        TurnReplayRow {
            salience: 50,
            attention: attention.to_owned(),
            priority: "normal".to_owned(),
            scope_kind: "conversation".to_owned(),
            event_type: event_type.to_owned(),
            state_delta_lines: 0,
            chosen_action: if speak {
                "speak".to_owned()
            } else {
                "silent".to_owned()
            },
            hour_of_day: Some(12),
            ..TurnReplayRow::default()
        }
    }

    #[test]
    fn trivial_baseline_recovers_attention_rule() {
        let mut rows = Vec::new();
        for i in 0..80 {
            rows.push(row("must_handle", "message_received", true));
            rows.push(row("ignore", "idle_tick", false));
            if i % 4 == 0 {
                rows.push(row("observe_only", "maintenance_tick", false));
            }
        }
        let baseline = train_trivial_feature_baseline(&rows, 80);
        let metrics = evaluate_binary(|row| baseline.predict_speak(row), &rows);
        assert!(
            metrics.f1 > 0.90,
            "separable attention rule should be recovered, F1={:.3}",
            metrics.f1
        );
    }

    #[test]
    fn wilson_interval_is_within_unit_range() {
        let (lo, hi) = wilson_interval(24, 100);
        assert!(lo < 0.24 && hi > 0.24);
        assert!((0.0..=1.0).contains(&lo));
        assert!((0.0..=1.0).contains(&hi));
    }

    fn xor_row(attention: &str, event_type: &str, speak: bool) -> TurnReplayRow {
        TurnReplayRow {
            salience: 50,
            attention: attention.to_owned(),
            priority: "normal".to_owned(),
            scope_kind: "conversation".to_owned(),
            event_type: event_type.to_owned(),
            state_delta_lines: 0,
            chosen_action: if speak {
                "speak".to_owned()
            } else {
                "silent".to_owned()
            },
            hour_of_day: Some(12),
            ..TurnReplayRow::default()
        }
    }

    /// XOR-like interaction: speak only on (must_handle, idle) or (ignore, message).
    /// Additive logistic regression on the margins cannot represent this; a cell
    /// lookup can.
    fn interaction_heavy_rows() -> Vec<TurnReplayRow> {
        let mut rows = Vec::new();
        for _ in 0..40 {
            rows.push(xor_row("must_handle", "message_received", false));
            rows.push(xor_row("must_handle", "idle_tick", true));
            rows.push(xor_row("ignore", "message_received", true));
            rows.push(xor_row("ignore", "idle_tick", false));
        }
        rows
    }

    #[test]
    fn lookup_baseline_beats_logistic_regression_on_interaction_fixture() {
        let rows = interaction_heavy_rows();
        let lr = train_trivial_feature_baseline(&rows, 80);
        let lookup = train_lookup_table_baseline(&rows, 1.0);
        let lr_metrics = evaluate_binary(|row| lr.predict_speak(row), &rows);
        let lookup_metrics = evaluate_binary(|row| lookup.predict_speak(row), &rows);
        assert!(
            lookup_metrics.f1 > lr_metrics.f1 + 0.15,
            "lookup F1={:.3} should beat additive LR F1={:.3} on XOR-like cells",
            lookup_metrics.f1,
            lr_metrics.f1
        );
        assert!(
            lookup_metrics.f1 > 0.90,
            "lookup should recover the interaction, F1={:.3}",
            lookup_metrics.f1
        );
    }
}
