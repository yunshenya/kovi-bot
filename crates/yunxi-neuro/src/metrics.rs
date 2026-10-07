//! Ranking and calibration metrics for the turn-decision gate.

use chrono::Duration;

/// Average precision (PR-AUC) for binary scores.
///
/// Matches sklearn `average_precision_score`: sort by descending score,
/// then `Σ (R − R_prev) · P` after each **tied-score group**.
/// Within a tie the contribution does not depend on input order.
#[must_use]
pub fn average_precision(scores: &[f32], labels: &[bool]) -> f32 {
    debug_assert_eq!(scores.len(), labels.len());
    let n_pos = labels.iter().filter(|&&y| y).count();
    if n_pos == 0 || scores.is_empty() {
        return 0.0;
    }

    let mut order: Vec<usize> = (0..scores.len()).collect();
    order.sort_by(|&a, &b| {
        scores[b]
            .partial_cmp(&scores[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut tp = 0usize;
    let mut fp = 0usize;
    let mut prev_recall = 0.0f32;
    let mut ap = 0.0f32;
    let n_pos_f = n_pos as f32;
    let mut i = 0;
    while i < order.len() {
        let score = scores[order[i]];
        let mut j = i + 1;
        while j < order.len() && scores[order[j]] == score {
            j += 1;
        }
        for &idx in &order[i..j] {
            if labels[idx] {
                tp += 1;
            } else {
                fp += 1;
            }
        }
        let precision = tp as f32 / (tp + fp) as f32;
        let recall = tp as f32 / n_pos_f;
        ap += (recall - prev_recall) * precision;
        prev_recall = recall;
        i = j;
    }
    ap
}

/// One bin of a reliability (calibration) table.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReliabilityBin {
    pub lo: f32,
    pub hi: f32,
    pub count: usize,
    pub mean_pred: f32,
    pub mean_label: f32,
}

/// Equal-width reliability table. The last bin is closed on the right so 1.0 lands in it.
#[must_use]
pub fn reliability_table(scores: &[f32], labels: &[bool], bins: usize) -> Vec<ReliabilityBin> {
    debug_assert_eq!(scores.len(), labels.len());
    let bins = bins.max(1);
    let width = 1.0 / bins as f32;
    let mut counts = vec![0usize; bins];
    let mut pred_sum = vec![0.0f32; bins];
    let mut label_sum = vec![0.0f32; bins];

    for (&score, &label) in scores.iter().zip(labels.iter()) {
        let clamped = score.clamp(0.0, 1.0);
        let mut idx = (clamped / width).floor() as usize;
        if idx >= bins {
            idx = bins - 1;
        }
        counts[idx] += 1;
        pred_sum[idx] += clamped;
        label_sum[idx] += f32::from(label);
    }

    (0..bins)
        .map(|i| {
            let lo = i as f32 * width;
            let hi = if i + 1 == bins {
                1.0
            } else {
                (i + 1) as f32 * width
            };
            let n = counts[i];
            ReliabilityBin {
                lo,
                hi,
                count: n,
                mean_pred: if n == 0 { 0.0 } else { pred_sum[i] / n as f32 },
                mean_label: if n == 0 { 0.0 } else { label_sum[i] / n as f32 },
            }
        })
        .collect()
}

/// Threshold grid used to tune F1 on a train holdout (never on val/test).
#[must_use]
pub fn default_threshold_grid() -> Vec<f32> {
    let mut grid = Vec::with_capacity(20);
    let mut t = 0.05f32;
    while t < 0.999 {
        grid.push((t * 100.0).round() / 100.0);
        t += 0.05;
    }
    grid
}

/// Pick the threshold on `grid` that maximises F1 of `scores` vs `labels`.
///
/// Ties prefer the threshold closest to 0.5.
#[must_use]
pub fn tune_binary_threshold(scores: &[f32], labels: &[bool], grid: &[f32]) -> (f32, f32) {
    if scores.is_empty() || grid.is_empty() {
        return (0.5, 0.0);
    }
    let mut best_t = grid[0];
    let mut best_f1 = -1.0f32;
    for &threshold in grid {
        let metrics = crate::baseline::evaluate_scores(scores, labels, threshold);
        if metrics.f1 > best_f1 + 1e-6
            || ((metrics.f1 - best_f1).abs() <= 1e-6
                && (threshold - 0.5).abs() < (best_t - 0.5).abs())
        {
            best_f1 = metrics.f1;
            best_t = threshold;
        }
    }
    (best_t, best_f1.max(0.0))
}

/// Split `items` into (fit, holdout) by taking the last `frac` as holdout.
///
/// `frac <= 0` uses the whole slice for fitting and returns an empty holdout.
/// Tiny slices (< 2) are not split.
#[must_use]
pub fn split_holdout<T>(items: &[T], frac: f32) -> (&[T], &[T]) {
    if items.len() < 2 || frac <= 0.0 {
        return (items, &[]);
    }
    let hold = ((items.len() as f32) * frac).round() as usize;
    let hold = hold.clamp(1, items.len() - 1);
    let split = items.len() - hold;
    (&items[..split], &items[split..])
}

/// Default rolling window: 1 day when the val span is under 14 days, else 7.
///
/// `requested = None` means `--window-days auto`.
#[must_use]
pub fn resolve_window_days(val_span: Duration, requested: Option<i64>) -> i64 {
    match requested {
        Some(days) => days.max(1),
        None => {
            if val_span < Duration::days(14) {
                1
            } else {
                7
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn average_precision_matches_known_tiny_example() {
        // Ranked: (0.8, +), (0.4, −), (0.35, +), (0.1, −)
        // P@1 = 1.0, R = 0.5  →  +0.5 * 1.0
        // P@3 = 2/3, R = 1.0  →  +0.5 * 2/3
        // AP = 5/6
        let scores = [0.1, 0.4, 0.35, 0.8];
        let labels = [false, false, true, true];
        let ap = average_precision(&scores, &labels);
        assert!((ap - 5.0 / 6.0).abs() < 1e-5, "expected 5/6, got {ap}");
    }

    #[test]
    fn average_precision_is_one_when_positives_rank_first() {
        let scores = [0.9, 0.8, 0.2, 0.1];
        let labels = [true, true, false, false];
        assert!((average_precision(&scores, &labels) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn average_precision_is_zero_without_positives() {
        assert_eq!(average_precision(&[0.9, 0.1], &[false, false]), 0.0);
    }

    #[test]
    fn average_precision_groups_ties_like_sklearn() {
        // sklearn.metrics.average_precision_score([0, 1, 1, 0], [0.1, 0.4, 0.4, 0.8]) == 2/3
        let scores = [0.1, 0.4, 0.4, 0.8];
        let labels = [false, true, true, false];
        let ap = average_precision(&scores, &labels);
        assert!((ap - 2.0 / 3.0).abs() < 1e-5, "expected 2/3, got {ap}");

        let scores_a = [0.5, 0.5, 0.2, 0.2];
        let labels_a = [true, false, true, false];
        let labels_b = [false, true, false, true];
        let ap_a = average_precision(&scores_a, &labels_a);
        let ap_b = average_precision(&scores_a, &labels_b);
        assert!(
            (ap_a - ap_b).abs() < 1e-6,
            "tied-score AP must not depend on row order: {ap_a} vs {ap_b}"
        );
        let reversed_scores: Vec<f32> = scores_a.iter().copied().rev().collect();
        let reversed_labels: Vec<bool> = labels_a.iter().copied().rev().collect();
        let ap_rev = average_precision(&reversed_scores, &reversed_labels);
        assert!(
            (ap_a - ap_rev).abs() < 1e-6,
            "reversing rows must not change tied AP: {ap_a} vs {ap_rev}"
        );
    }

    #[test]
    fn reliability_table_has_ten_bins_and_places_one() {
        let scores = [0.05, 0.15, 1.0];
        let labels = [false, true, true];
        let table = reliability_table(&scores, &labels, 10);
        assert_eq!(table.len(), 10);
        assert_eq!(table[0].count, 1);
        assert_eq!(table[1].count, 1);
        assert_eq!(table[9].count, 1);
        assert!((table[9].mean_pred - 1.0).abs() < 1e-6);
        assert!((table[9].mean_label - 1.0).abs() < 1e-6);
    }

    #[test]
    fn split_holdout_keeps_fit_and_holdout_disjoint() {
        let items: Vec<usize> = (0..10).collect();
        let (fit, hold) = split_holdout(&items, 0.2);
        assert_eq!(fit, &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(hold, &[8, 9]);
        let (all, none) = split_holdout(&items, 0.0);
        assert_eq!(all.len(), 10);
        assert!(none.is_empty());
    }

    #[test]
    fn auto_window_days_is_one_on_short_spans() {
        assert_eq!(resolve_window_days(Duration::days(5), None), 1);
        assert_eq!(resolve_window_days(Duration::days(20), None), 7);
        assert_eq!(resolve_window_days(Duration::days(3), Some(4)), 4);
    }
}
