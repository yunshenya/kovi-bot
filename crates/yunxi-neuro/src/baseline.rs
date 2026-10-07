//! 平凡特征基线：只看决策前的 `attention` + `event_type`。
//!
//! 规则决策本身就是标签，所以模型评估是「模仿规则 + 是否比平凡特征更好」。
//! 闸门必须超过这个基线，而不是恒为 1.0 的 `propensity >= 0.5`。

use crate::features::{TurnReplayRow, trivial_baseline_features};

/// 线性逻辑回归：`attention` 四类 + `event_type` 九类 one-hot。
#[derive(Debug, Clone)]
pub struct TrivialFeatureBaseline {
    weights: Vec<f32>,
    bias: f32,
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
    pub fn predict_speak(&self, row: &TurnReplayRow) -> bool {
        self.predict_logit(row) >= 0.0
    }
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
    })
    .len();

    let mut weights = vec![0.0f32; dim];
    let mut bias = 0.0f32;
    if rows.is_empty() {
        return TrivialFeatureBaseline { weights, bias };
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

    TrivialFeatureBaseline { weights, bias }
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
}
