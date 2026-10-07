//! Less-separable synthetic turn-decision data.
//!
//! Labels depend on a combination of salience / attention / priority / state,
//! not on propensity alone. Propensity is only a noisy correlate, so a
//! `propensity >= 0.5` baseline cannot score a perfect F1.

use crate::features::TurnReplayRow;
use crate::mlp::Rng;

/// Generate `count` synthetic replay rows with seed `seed`.
///
/// Speak labels follow a latent score mixed from several features, then ~12%
/// of labels are flipped. Propensity is a weakly correlated proxy, not the
/// label itself.
pub fn generate_noisy_turn_rows(count: usize, seed: u64) -> Vec<TurnReplayRow> {
    let mut rng = Rng::new(seed);
    let attentions = ["attend", "must_handle", "observe_only", "ignore"];
    let priorities = ["urgent", "high", "normal", "low"];
    let mut rows = Vec::with_capacity(count);

    for _ in 0..count {
        let salience = rng.uniform(5.0, 95.0) as i16;
        let attention = attentions[rng.range(0, attentions.len())];
        let priority = priorities[rng.range(0, priorities.len())];
        let scope_kind = if rng.uniform(0.0, 1.0) < 0.6 {
            "conversation"
        } else {
            "group"
        };
        let state_delta_lines = if rng.uniform(0.0, 1.0) < 0.4 {
            rng.range(1, 5) as i16
        } else {
            0
        };
        let action_results = rng.range(0, 3) as i32;

        let att_score = match attention {
            "must_handle" => 0.90,
            "attend" => 0.65,
            "observe_only" => 0.20,
            _ => 0.05,
        };
        let pri_score = match priority {
            "urgent" => 0.85,
            "high" => 0.60,
            "normal" => 0.35,
            _ => 0.15,
        };
        let latent = 0.35 * (salience as f32 / 100.0)
            + 0.30 * att_score
            + 0.20 * pri_score
            + 0.10 * if state_delta_lines > 0 { 1.0 } else { 0.0 }
            + 0.05
                * if scope_kind == "conversation" {
                    1.0
                } else {
                    0.0
                };

        let speak = if rng.uniform(0.0, 1.0) < 0.12 {
            latent < 0.48
        } else {
            latent >= 0.48
        };

        // Weakly correlated proxy: mix latent with independent noise so
        // propensity >= 0.5 is not a perfect separator.
        let propensity = (0.40 * latent + 0.60 * rng.uniform(0.0, 1.0)).clamp(0.0, 1.0);

        rows.push(TurnReplayRow {
            propensity,
            salience,
            attention: attention.to_owned(),
            priority: priority.to_owned(),
            scope_kind: scope_kind.to_owned(),
            event_type: "message_received".to_owned(),
            state_delta_lines,
            action_results,
            chosen_action: if speak {
                "speak".to_owned()
            } else {
                "silent".to_owned()
            },
            delivered: speak,
            ..TurnReplayRow::default()
        });
    }

    rows
}

/// Speak F1 of the `propensity >= 0.5` baseline on `rows`.
pub fn propensity_baseline_f1(rows: &[TurnReplayRow]) -> f32 {
    let mut tp = 0;
    let mut fp = 0;
    let mut fn_count = 0;
    for row in rows {
        let pred = row.propensity >= 0.5;
        let truth = row.delivered && row.chosen_action.contains("speak");
        match (pred, truth) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, true) => fn_count += 1,
            (false, false) => {}
        }
    }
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
    if precision + recall > 0.0 {
        2.0 * precision * recall / (precision + recall)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heads::turn_decision::TurnSubtask;
    use crate::{
        EncoderConfig, FeatureSchema, SharedEncoder, TrainingConfig, TurnDecisionConfig,
        TurnDecisionHead, extract_features_from_replay,
    };

    #[test]
    fn noisy_synthetic_is_not_trivially_separable_by_propensity() {
        let rows = generate_noisy_turn_rows(400, 42);
        let baseline = propensity_baseline_f1(&rows);
        assert!(
            baseline < 0.95,
            "propensity baseline F1={baseline:.3} should not be near-perfect"
        );
        assert!(
            baseline > 0.20,
            "propensity should still be a weak signal, F1={baseline:.3}"
        );
    }

    #[test]
    fn noisy_synthetic_model_reports_f1_against_baseline() {
        let train_rows = generate_noisy_turn_rows(400, 42);
        let val_rows = generate_noisy_turn_rows(120, 99);
        let schema = FeatureSchema::current();
        let encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 16,
                output_dim: 16,
            },
            42,
        );
        let mut head = TurnDecisionHead::new(16, TurnDecisionConfig::default(), 43);

        let train_features: Vec<_> = train_rows
            .iter()
            .map(extract_features_from_replay)
            .collect();
        let x_train: Vec<Vec<f32>> = train_features
            .iter()
            .map(|f| encoder.encode(&f.features))
            .collect();
        let y_train: Vec<f32> = train_features.iter().map(|f| f.label).collect();
        let speak_rate = y_train.iter().filter(|l| **l > 0.5).count() as f32 / y_train.len() as f32;
        let config = TrainingConfig {
            learning_rate: 0.02,
            l2_lambda: 0.0001,
            epochs: 1,
            batch_size: 32,
            class_weight_positive: 1.0 / speak_rate.max(0.01),
            focal_loss: None,
        };
        let mut rng = Rng::new(42);
        for _ in 0..80 {
            let _ = head.train_subtask(TurnSubtask::Speak, &x_train, &y_train, &config, &mut rng);
        }

        let val_features: Vec<_> = val_rows.iter().map(extract_features_from_replay).collect();
        let mut tp = 0;
        let mut fp = 0;
        let mut fn_count = 0;
        for features in &val_features {
            let encoded = encoder.encode(&features.features);
            let output = head.predict_structured(&encoded);
            let pred = output.speak_prob >= 0.5;
            let truth = features.label > 0.5;
            match (pred, truth) {
                (true, true) => tp += 1,
                (true, false) => fp += 1,
                (false, true) => fn_count += 1,
                (false, false) => {}
            }
        }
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
        let model_f1 = if precision + recall > 0.0 {
            2.0 * precision * recall / (precision + recall)
        } else {
            0.0
        };
        let baseline_f1 = propensity_baseline_f1(&val_rows);

        eprintln!("[synthetic] model Speak F1={model_f1:.3} baseline F1={baseline_f1:.3}");
        assert!(
            baseline_f1 < 0.95,
            "validation baseline must not be trivially separable, F1={baseline_f1:.3}"
        );
        assert!(
            model_f1.is_finite(),
            "model F1 should be a real number, got {model_f1}"
        );
    }
}
