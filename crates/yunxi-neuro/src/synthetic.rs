//! Less-separable synthetic turn-decision data.
//!
//! Labels depend on a combination of salience / attention / priority / state /
//! event type, not on a constant propensity. The trivial-feature baseline
//! (attention + event_type) is a real but incomplete signal.

use crate::features::TurnReplayRow;
use crate::mlp::Rng;

/// Generate `count` synthetic replay rows with seed `seed`.
///
/// Speak labels follow a latent score mixed from several pre-decision
/// features, then ~12% of labels are flipped.
pub fn generate_noisy_turn_rows(count: usize, seed: u64) -> Vec<TurnReplayRow> {
    let mut rng = Rng::new(seed);
    let attentions = ["attend", "must_handle", "observe_only", "ignore"];
    let priorities = ["high", "normal", "low"];
    let scopes = ["conversation", "global", "person"];
    let events = [
        "message_received",
        "idle_tick",
        "message_interpreted",
        "interaction_cues_observed",
        "autonomous_conversation_tick",
        "maintenance_tick",
        "message_collision_detected",
        "tool_completed",
    ];
    let mut rows = Vec::with_capacity(count);

    for _ in 0..count {
        let salience = rng.uniform(5.0, 95.0) as i16;
        let attention = attentions[rng.range(0, attentions.len())];
        let priority = priorities[rng.range(0, priorities.len())];
        let scope_kind = scopes[rng.range(0, scopes.len())];
        let event_type = events[rng.range(0, events.len())];
        let state_delta_lines = if rng.uniform(0.0, 1.0) < 0.4 {
            rng.range(1, 5) as i16
        } else {
            0
        };
        let hour_of_day = Some(rng.range(0, 24) as u8);

        let att_score = match attention {
            "must_handle" => 0.90,
            "attend" => 0.65,
            "observe_only" => 0.20,
            _ => 0.05,
        };
        let pri_score = match priority {
            "high" => 0.60,
            "normal" => 0.35,
            _ => 0.15,
        };
        let event_score = match event_type {
            "message_received" | "autonomous_conversation_tick" => 0.55,
            "tool_completed" | "message_interpreted" => 0.35,
            _ => 0.10,
        };
        let latent = 0.28 * (salience as f32 / 100.0)
            + 0.24 * att_score
            + 0.16 * pri_score
            + 0.16 * event_score
            + 0.10 * if state_delta_lines > 0 { 1.0 } else { 0.0 }
            + 0.06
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

        rows.push(TurnReplayRow {
            salience,
            attention: attention.to_owned(),
            priority: priority.to_owned(),
            scope_kind: scope_kind.to_owned(),
            event_type: event_type.to_owned(),
            state_delta_lines,
            chosen_action: if speak {
                "speak".to_owned()
            } else {
                "silent".to_owned()
            },
            hour_of_day,
            ..TurnReplayRow::default()
        });
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::baseline::{evaluate_binary, train_trivial_feature_baseline};
    use crate::heads::turn_decision::TurnSubtask;
    use crate::{
        EncoderConfig, FeatureSchema, SharedEncoder, TrainingConfig, TurnDecisionConfig,
        TurnDecisionHead, extract_features_from_replay,
    };

    #[test]
    fn noisy_synthetic_is_not_trivially_separable_by_attention_event() {
        let rows = generate_noisy_turn_rows(400, 42);
        let baseline = train_trivial_feature_baseline(&rows, 60);
        let metrics = evaluate_binary(|row| baseline.predict_speak(row), &rows);
        assert!(
            metrics.f1 < 0.95,
            "trivial-feature baseline F1={:.3} should not be near-perfect",
            metrics.f1
        );
        assert!(
            metrics.f1 > 0.15,
            "attention+event_type should still be a weak signal, F1={:.3}",
            metrics.f1
        );
    }

    #[test]
    fn noisy_synthetic_model_reports_f1_against_trivial_baseline() {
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
        let mut rng = crate::Rng::new(42);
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
        let baseline = train_trivial_feature_baseline(&train_rows, 60);
        let baseline_metrics = evaluate_binary(|row| baseline.predict_speak(row), &val_rows);

        eprintln!(
            "[synthetic] model Speak F1={model_f1:.3} trivial baseline F1={:.3}",
            baseline_metrics.f1
        );
        assert!(
            baseline_metrics.f1 < 0.95,
            "validation baseline must not be trivially separable, F1={:.3}",
            baseline_metrics.f1
        );
        assert!(
            model_f1.is_finite(),
            "model F1 should be a real number, got {model_f1}"
        );
    }

    fn fit_speak(
        encoder: &mut crate::SharedEncoder,
        head: &mut TurnDecisionHead,
        train_rows: &[TurnReplayRow],
        epochs: usize,
        seed: u64,
    ) {
        let train_features: Vec<_> = train_rows
            .iter()
            .map(extract_features_from_replay)
            .collect();
        let x_train: Vec<Vec<f32>> = train_features.iter().map(|f| f.features.clone()).collect();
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
        let mut rng = crate::Rng::new(seed);
        for _ in 0..epochs {
            let _ = crate::train_speak_epoch(encoder, head, &x_train, &y_train, &config, &mut rng);
        }
    }

    fn speak_f1(
        encoder: &crate::SharedEncoder,
        head: &TurnDecisionHead,
        rows: &[TurnReplayRow],
    ) -> f32 {
        let mut tp = 0;
        let mut fp = 0;
        let mut fn_count = 0;
        for row in rows {
            let features = extract_features_from_replay(row);
            let encoded = encoder.encode(&features.features);
            let pred = head.predict_structured(&encoded).speak_prob >= 0.5;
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
        if precision + recall > 0.0 {
            2.0 * precision * recall / (precision + recall)
        } else {
            0.0
        }
    }

    #[test]
    fn encoder_vs_no_encoder_on_noisy_synthetic() {
        let train_rows = generate_noisy_turn_rows(400, 42);
        let val_rows = generate_noisy_turn_rows(120, 99);
        let schema = FeatureSchema::current();

        let mut mlp_encoder = SharedEncoder::new(
            schema.feature_count(),
            EncoderConfig {
                hidden_size: 16,
                output_dim: 16,
            },
            42,
        );
        let mut mlp_head = TurnDecisionHead::new(16, TurnDecisionConfig::default(), 43);
        fit_speak(&mut mlp_encoder, &mut mlp_head, &train_rows, 80, 42);
        let mlp_f1 = speak_f1(&mlp_encoder, &mlp_head, &val_rows);

        let mut raw_encoder = SharedEncoder::identity(schema.feature_count());
        let mut raw_head =
            TurnDecisionHead::new(schema.feature_count(), TurnDecisionConfig::default(), 43);
        fit_speak(&mut raw_encoder, &mut raw_head, &train_rows, 80, 42);
        let raw_f1 = speak_f1(&raw_encoder, &raw_head, &val_rows);

        eprintln!(
            "[synthetic encoder] end-to-end MLP F1={mlp_f1:.3}  --no-encoder raw F1={raw_f1:.3}"
        );
        assert!(mlp_f1.is_finite() && raw_f1.is_finite());
    }
}
