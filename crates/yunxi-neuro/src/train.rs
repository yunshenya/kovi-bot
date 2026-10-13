//! Joint encoder + speak-head training.

use crate::encoder::{EncoderMode, SharedEncoder};
use crate::heads::TurnDecisionHead;
use crate::heads::turn_decision::TurnSubtask;
use crate::mlp::{Rng, TrainingConfig};

/// One epoch of speak-head training.
///
/// MLP encoder: backprop through the head into `W1`/`b1` of the encoder
/// (the projection that `encode()` actually uses). Identity encoder: train
/// the head on raw features only.
pub fn train_speak_epoch(
    encoder: &mut SharedEncoder,
    head: &mut TurnDecisionHead,
    x_raw: &[Vec<f32>],
    y: &[f32],
    config: &TrainingConfig,
    rng: &mut Rng,
) -> (f32, f32) {
    match encoder.mode() {
        EncoderMode::Identity => head.train_subtask(TurnSubtask::Speak, x_raw, y, config, rng),
        EncoderMode::Mlp => train_joint_mlp(encoder, head, x_raw, y, config, rng),
    }
}

fn train_joint_mlp(
    encoder: &mut SharedEncoder,
    head: &mut TurnDecisionHead,
    x_raw: &[Vec<f32>],
    y: &[f32],
    config: &TrainingConfig,
    rng: &mut Rng,
) -> (f32, f32) {
    assert_eq!(x_raw.len(), y.len());
    let n = x_raw.len();
    if n == 0 {
        return (0.0, 0.0);
    }

    let mut indices: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        let j = rng.range(0, i + 1);
        indices.swap(i, j);
    }

    let output_dim = encoder.output_dim();
    let enc_hidden = encoder.mlp().hidden_size();
    let enc_input = encoder.mlp().input_size();
    let head_hidden = head.speak_mlp().hidden_size();
    let head_input = head.speak_mlp().input_size();

    let mut total_loss = 0.0;
    let mut correct = 0;

    for batch_start in (0..n).step_by(config.batch_size) {
        let batch_end = (batch_start + config.batch_size).min(n);
        let batch_indices = &indices[batch_start..batch_end];

        let mut enc_grad_w1 = vec![0.0; enc_hidden * enc_input];
        let mut enc_grad_b1 = vec![0.0; enc_hidden];
        let mut head_grad_w1 = vec![0.0; head_hidden * head_input];
        let mut head_grad_b1 = vec![0.0; head_hidden];
        let mut head_grad_w2 = vec![0.0; head_hidden];
        let mut head_grad_b2 = 0.0;

        for &idx in batch_indices {
            let x = &x_raw[idx];
            let target = y[idx];
            let hidden = encoder.hidden_activations(x);
            let encoded: Vec<f32> = hidden.iter().take(output_dim).copied().collect();
            let (pred, head_hidden_act) = head.speak_mlp().forward(&encoded);
            total_loss += crate::mlp::compute_loss(
                pred,
                target,
                &config.focal_loss,
                config.class_weight_positive,
            );
            if (pred >= 0.5) == (target > 0.5) {
                correct += 1;
            }

            let d_encoded = head.speak_mlp().backward(
                &encoded,
                &head_hidden_act,
                pred,
                target,
                &config.focal_loss,
                config.class_weight_positive,
                &mut head_grad_w1,
                &mut head_grad_b1,
                &mut head_grad_w2,
                &mut head_grad_b2,
            );

            let mut d_hidden = vec![0.0; hidden.len()];
            for (i, &grad) in d_encoded.iter().take(d_hidden.len()).enumerate() {
                d_hidden[i] = grad;
                if hidden[i] <= 0.0 {
                    d_hidden[i] = 0.0;
                }
            }
            for i in 0..enc_hidden {
                if d_hidden[i].abs() > 1e-10 {
                    for j in 0..enc_input {
                        enc_grad_w1[i * enc_input + j] += d_hidden[i] * x[j];
                    }
                    enc_grad_b1[i] += d_hidden[i];
                }
            }
        }

        head.speak_mlp_mut().apply_sgd(
            &head_grad_w1,
            &head_grad_b1,
            &head_grad_w2,
            head_grad_b2,
            config.learning_rate,
            config.l2_lambda,
            batch_indices.len(),
        );
        encoder.mlp_mut().apply_input_layer_sgd(
            &enc_grad_w1,
            &enc_grad_b1,
            config.learning_rate,
            config.l2_lambda,
            batch_indices.len(),
        );
    }

    (total_loss / n as f32, correct as f32 / n as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joint_and_identity_training_report_the_optimized_focal_loss() {
        let x = vec![vec![0.2, 0.8]];
        let y = vec![1.0];
        let config = TrainingConfig {
            learning_rate: 0.0,
            class_weight_positive: 3.0,
            ..Default::default()
        };
        for mut encoder in [
            SharedEncoder::identity(2),
            SharedEncoder::new(
                2,
                crate::EncoderConfig {
                    hidden_size: 4,
                    output_dim: 2,
                },
                1,
            ),
        ] {
            let mut head = TurnDecisionHead::new(2, crate::TurnDecisionConfig::default(), 2);
            let p = head.predict_structured(&encoder.encode(&x[0])).speak_prob;
            let expected =
                crate::mlp::compute_loss(p, y[0], &config.focal_loss, config.class_weight_positive);
            let (loss, _) =
                train_speak_epoch(&mut encoder, &mut head, &x, &y, &config, &mut Rng::new(3));
            assert_eq!(loss, expected);
        }
    }
}
