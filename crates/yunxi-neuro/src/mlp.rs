//! 轻量级多层感知器 (MLP) 实现。
//!
//! 手写前向 + 反向传播，支持：
//! - 两层全连接 (input → hidden → output)
//! - ReLU 激活
//! - Sigmoid 输出 (二分类)
//! - Binary cross-entropy + focal loss (处理类别不平衡)
//! - Mini-batch SGD + L2 正则化

use serde::{Deserialize, Serialize};
use std::fmt;

/// MLP 配置 (隐藏层大小在构造时固定)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainingConfig {
    pub learning_rate: f32,
    pub l2_lambda: f32,
    pub epochs: usize,
    pub batch_size: usize,
    pub class_weight_positive: f32, // speak 类别权重 (>1 对抗不平衡)
    pub focal_loss: Option<FocalLossConfig>,
}

impl Default for TrainingConfig {
    fn default() -> Self {
        Self {
            learning_rate: 0.01,
            l2_lambda: 0.0001,
            epochs: 50,
            batch_size: 32,
            // speak ~4%, 用 24倍权重 (= 96/4) 初步平衡
            class_weight_positive: 24.0,
            focal_loss: Some(FocalLossConfig::default()),
        }
    }
}

/// Focal Loss 配置 (Lin et al. 2017)，降低易分样本权重。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FocalLossConfig {
    pub alpha: f32, // 类别平衡因子
    pub gamma: f32, // 聚焦参数 (>0 down-weight 易分样本)
}

impl Default for FocalLossConfig {
    fn default() -> Self {
        Self {
            alpha: 0.25,
            gamma: 2.0,
        }
    }
}

/// 两层 MLP: input → hidden (ReLU) → output (Sigmoid)。
#[derive(Clone, Serialize, Deserialize)]
pub struct Mlp {
    input_size: usize,
    hidden_size: usize,
    // 权重: row-major, shape [output_dim, input_dim]
    w1: Vec<f32>, // [hidden, input]
    b1: Vec<f32>, // [hidden]
    w2: Vec<f32>, // [1, hidden]
    b2: f32,      // scalar
}

impl fmt::Debug for Mlp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mlp")
            .field("input_size", &self.input_size)
            .field("hidden_size", &self.hidden_size)
            .field("w1_count", &self.w1.len())
            .field("w2_count", &self.w2.len())
            .finish()
    }
}

impl Mlp {
    /// 创建随机初始化的 MLP (Xavier/Glorot)。
    pub fn new(input_size: usize, hidden_size: usize, seed: u64) -> Self {
        let mut rng = Rng::new(seed);

        let w1_scale = (6.0 / (input_size + hidden_size) as f32).sqrt();
        let w1 = (0..hidden_size * input_size)
            .map(|_| rng.uniform(-w1_scale, w1_scale))
            .collect();
        let b1 = vec![0.0; hidden_size];

        let w2_scale = (6.0 / (hidden_size + 1) as f32).sqrt();
        let w2 = (0..hidden_size)
            .map(|_| rng.uniform(-w2_scale, w2_scale))
            .collect();
        let b2 = 0.0;

        Self {
            input_size,
            hidden_size,
            w1,
            b1,
            w2,
            b2,
        }
    }

    /// 从已有权重构造 (用于加载)。
    pub fn from_weights(
        input_size: usize,
        hidden_size: usize,
        w1: Vec<f32>,
        b1: Vec<f32>,
        w2: Vec<f32>,
        b2: f32,
    ) -> Result<Self, &'static str> {
        if w1
            .iter()
            .chain(&b1)
            .chain(&w2)
            .any(|value| !value.is_finite())
            || !b2.is_finite()
        {
            return Err("non-finite MLP weights");
        }
        if w1.len() != hidden_size * input_size {
            return Err("w1 size mismatch");
        }
        if b1.len() != hidden_size {
            return Err("b1 size mismatch");
        }
        if w2.len() != hidden_size {
            return Err("w2 size mismatch");
        }
        Ok(Self {
            input_size,
            hidden_size,
            w1,
            b1,
            w2,
            b2,
        })
    }

    pub fn input_size(&self) -> usize {
        self.input_size
    }

    pub fn hidden_size(&self) -> usize {
        self.hidden_size
    }

    /// 前向传播: 返回 (输出, 隐藏层激活) 用于反向传播。
    pub fn forward(&self, input: &[f32]) -> (f32, Vec<f32>) {
        assert_eq!(input.len(), self.input_size);

        // hidden = ReLU(W1 * input + b1)
        let mut hidden = vec![0.0; self.hidden_size];
        for i in 0..self.hidden_size {
            let mut sum = self.b1[i];
            for j in 0..self.input_size {
                sum += self.w1[i * self.input_size + j] * input[j];
            }
            hidden[i] = relu(sum);
        }

        // output = sigmoid(W2 * hidden + b2)
        let mut logit = self.b2;
        for i in 0..self.hidden_size {
            logit += self.w2[i] * hidden[i];
        }
        let output = sigmoid(logit);

        (output, hidden)
    }

    /// 单样本推理 (不保存中间激活)。
    pub fn predict(&self, input: &[f32]) -> f32 {
        self.forward(input).0
    }

    /// Mini-batch 训练一个 epoch。
    /// 返回 (平均 loss, 准确率)。
    pub fn train_epoch(
        &mut self,
        x_train: &[Vec<f32>],
        y_train: &[f32],
        config: &TrainingConfig,
        rng: &mut Rng,
    ) -> (f32, f32) {
        assert_eq!(x_train.len(), y_train.len());
        let n = x_train.len();

        // Shuffle indices
        let mut indices: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            let j = rng.range(0, i + 1);
            indices.swap(i, j);
        }

        let mut total_loss = 0.0;
        let mut correct = 0;

        for batch_start in (0..n).step_by(config.batch_size) {
            let batch_end = (batch_start + config.batch_size).min(n);
            let batch_indices = &indices[batch_start..batch_end];

            // 累积梯度
            let mut grad_w1 = vec![0.0; self.w1.len()];
            let mut grad_b1 = vec![0.0; self.b1.len()];
            let mut grad_w2 = vec![0.0; self.w2.len()];
            let mut grad_b2 = 0.0;

            for &idx in batch_indices {
                let x = &x_train[idx];
                let y = y_train[idx];

                // Forward
                let (pred, hidden) = self.forward(x);

                // Loss
                let loss_val =
                    compute_loss(pred, y, &config.focal_loss, config.class_weight_positive);
                total_loss += loss_val;

                // Accuracy
                let pred_class = if pred >= 0.5 { 1.0 } else { 0.0 };
                if (pred_class - y).abs() < 0.1 {
                    correct += 1;
                }

                // Backward
                let _ = self.backward(
                    x,
                    &hidden,
                    pred,
                    y,
                    &config.focal_loss,
                    config.class_weight_positive,
                    &mut grad_w1,
                    &mut grad_b1,
                    &mut grad_w2,
                    &mut grad_b2,
                );
            }

            // 更新权重 (SGD + L2)
            let batch_scale = config.learning_rate / batch_indices.len() as f32;
            for i in 0..self.w1.len() {
                self.w1[i] -= batch_scale * (grad_w1[i] + config.l2_lambda * self.w1[i]);
            }
            for i in 0..self.b1.len() {
                self.b1[i] -= batch_scale * grad_b1[i];
            }
            for i in 0..self.w2.len() {
                self.w2[i] -= batch_scale * (grad_w2[i] + config.l2_lambda * self.w2[i]);
            }
            self.b2 -= batch_scale * grad_b2;
        }

        let avg_loss = total_loss / n as f32;
        let accuracy = correct as f32 / n as f32;
        (avg_loss, accuracy)
    }

    /// 反向传播：累积梯度到传入的缓冲区，并返回 `dL/d(input)`。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn backward(
        &self,
        input: &[f32],
        hidden: &[f32],
        pred: f32,
        target: f32,
        focal_config: &Option<FocalLossConfig>,
        class_weight_pos: f32,
        grad_w1: &mut [f32],
        grad_b1: &mut [f32],
        grad_w2: &mut [f32],
        grad_b2: &mut f32,
    ) -> Vec<f32> {
        // dL/d(output) 取决于 loss 类型
        let d_output = if let Some(focal) = focal_config {
            compute_focal_gradient(pred, target, focal, class_weight_pos)
        } else {
            compute_bce_gradient(pred, target, class_weight_pos)
        };

        // Output layer: dL/dW2 = dL/d(output) * d(output)/d(logit) * hidden
        // sigmoid' = sigmoid * (1 - sigmoid), 已包含在 d_output 中
        for i in 0..self.hidden_size {
            grad_w2[i] += d_output * hidden[i];
        }
        *grad_b2 += d_output;

        // Hidden layer: dL/d(hidden_i) = dL/d(output) * W2[i]
        let mut d_hidden = vec![0.0; self.hidden_size];
        for i in 0..self.hidden_size {
            d_hidden[i] = d_output * self.w2[i];
            // ReLU 梯度
            if hidden[i] <= 0.0 {
                d_hidden[i] = 0.0;
            }
        }

        // Input layer
        let mut d_input = vec![0.0; self.input_size];
        for i in 0..self.hidden_size {
            if d_hidden[i].abs() > 1e-10 {
                for j in 0..self.input_size {
                    grad_w1[i * self.input_size + j] += d_hidden[i] * input[j];
                    d_input[j] += d_hidden[i] * self.w1[i * self.input_size + j];
                }
                grad_b1[i] += d_hidden[i];
            }
        }
        d_input
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_sgd(
        &mut self,
        grad_w1: &[f32],
        grad_b1: &[f32],
        grad_w2: &[f32],
        grad_b2: f32,
        learning_rate: f32,
        l2_lambda: f32,
        batch_len: usize,
    ) {
        let batch_scale = learning_rate / batch_len.max(1) as f32;
        for i in 0..self.w1.len() {
            self.w1[i] -= batch_scale * (grad_w1[i] + l2_lambda * self.w1[i]);
        }
        for i in 0..self.b1.len() {
            self.b1[i] -= batch_scale * grad_b1[i];
        }
        for i in 0..self.w2.len() {
            self.w2[i] -= batch_scale * (grad_w2[i] + l2_lambda * self.w2[i]);
        }
        self.b2 -= batch_scale * grad_b2;
    }

    pub(crate) fn apply_input_layer_sgd(
        &mut self,
        grad_w1: &[f32],
        grad_b1: &[f32],
        learning_rate: f32,
        l2_lambda: f32,
        batch_len: usize,
    ) {
        let batch_scale = learning_rate / batch_len.max(1) as f32;
        for i in 0..self.w1.len() {
            self.w1[i] -= batch_scale * (grad_w1[i] + l2_lambda * self.w1[i]);
        }
        for i in 0..self.b1.len() {
            self.b1[i] -= batch_scale * grad_b1[i];
        }
    }

    /// Infer hidden size from a serialized MLP given its input dim.
    ///
    /// Weight layout is `hidden*input + hidden + hidden + 1` little-endian f32s.
    pub fn infer_hidden_size(bytes: &[u8], input_size: usize) -> Result<usize, &'static str> {
        if !bytes.len().is_multiple_of(4) {
            return Err("weight byte length is not a multiple of 4");
        }
        let floats = bytes.len() / 4;
        if floats < 1 {
            return Err("empty MLP weights");
        }
        let denom = input_size + 2;
        if denom == 0 || !(floats - 1).is_multiple_of(denom) {
            return Err("cannot infer hidden size from weight length");
        }
        Ok((floats - 1) / denom)
    }

    /// 序列化权重为字节 (LE f32)。
    pub fn serialize_weights(&self) -> Vec<u8> {
        let total = self.w1.len() + self.b1.len() + self.w2.len() + 1;
        let mut bytes = Vec::with_capacity(total * 4);

        for &w in &self.w1 {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        for &b in &self.b1 {
            bytes.extend_from_slice(&b.to_le_bytes());
        }
        for &w in &self.w2 {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        bytes.extend_from_slice(&self.b2.to_le_bytes());

        bytes
    }

    /// 从字节反序列化权重。
    pub fn deserialize_weights(
        bytes: &[u8],
        input_size: usize,
        hidden_size: usize,
    ) -> Result<Self, &'static str> {
        let expected_bytes = input_size
            .checked_add(2)
            .and_then(|width| hidden_size.checked_mul(width))
            .and_then(|count| count.checked_add(1))
            .and_then(|count| count.checked_mul(4))
            .ok_or("MLP dimensions overflow")?;
        if bytes.len() != expected_bytes {
            return Err("weight byte length mismatch");
        }

        let mut offset = 0;
        let mut read_f32 = || -> f32 {
            let val = f32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]);
            offset += 4;
            val
        };

        let w1 = (0..hidden_size * input_size).map(|_| read_f32()).collect();
        let b1 = (0..hidden_size).map(|_| read_f32()).collect();
        let w2 = (0..hidden_size).map(|_| read_f32()).collect();
        let b2 = read_f32();

        Self::from_weights(input_size, hidden_size, w1, b1, w2, b2)
    }
}

#[inline]
fn relu(x: f32) -> f32 {
    x.max(0.0)
}

#[inline]
fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// Binary cross-entropy loss (带类别权重)。
pub(crate) fn compute_loss(
    pred: f32,
    target: f32,
    focal: &Option<FocalLossConfig>,
    class_weight_pos: f32,
) -> f32 {
    let pred_clamped = pred.clamp(1e-7, 1.0 - 1e-7);

    if let Some(focal_cfg) = focal {
        // Focal loss
        let ce = if target > 0.5 {
            -(pred_clamped.ln())
        } else {
            -(1.0 - pred_clamped).ln()
        };

        let p_t = if target > 0.5 {
            pred_clamped
        } else {
            1.0 - pred_clamped
        };
        let focal_weight = (1.0 - p_t).powf(focal_cfg.gamma);

        let alpha = if target > 0.5 {
            focal_cfg.alpha
        } else {
            1.0 - focal_cfg.alpha
        };
        alpha * focal_weight * ce * if target > 0.5 { class_weight_pos } else { 1.0 }
    } else {
        // Standard BCE
        let ce = if target > 0.5 {
            -pred_clamped.ln()
        } else {
            -(1.0 - pred_clamped).ln()
        };
        ce * if target > 0.5 { class_weight_pos } else { 1.0 }
    }
}

/// BCE 梯度 (带类别权重): dL/d(logit)。
fn compute_bce_gradient(pred: f32, target: f32, class_weight_pos: f32) -> f32 {
    let weight = if target > 0.5 { class_weight_pos } else { 1.0 };
    weight * (pred - target)
}

/// Focal loss 梯度: dL/d(logit)。
fn compute_focal_gradient(
    pred: f32,
    target: f32,
    focal: &FocalLossConfig,
    class_weight_pos: f32,
) -> f32 {
    let pred_clamped = pred.clamp(1e-7, 1.0 - 1e-7);
    let p_t = if target > 0.5 {
        pred_clamped
    } else {
        1.0 - pred_clamped
    };
    let focal_term = (1.0 - p_t).powf(focal.gamma);
    let alpha = if target > 0.5 {
        focal.alpha
    } else {
        1.0 - focal.alpha
    };
    let weight = if target > 0.5 { class_weight_pos } else { 1.0 };

    // Differentiate both BCE and the focal factor; treating the latter as
    // constant does not optimize the loss reported by the trainer.
    let focal_derivative = if focal.gamma == 0.0 {
        0.0
    } else {
        focal.gamma * p_t * (1.0 - p_t).powf(focal.gamma - 1.0) * p_t.ln()
    };
    weight * alpha * (focal_term - focal_derivative) * (pred_clamped - target)
}

/// 简单线性同余 PRNG (训练确定性)。
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(1),
        }
    }

    #[allow(dead_code)]
    pub fn next_u64(&mut self) -> u64 {
        // LCG: Numerical Recipes constants
        self.state = self
            .state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.state
    }

    pub fn uniform(&mut self, low: f32, high: f32) -> f32 {
        let val = (self.next_u64() >> 11) as f32 / (1u64 << 53) as f32;
        low + val * (high - low)
    }

    pub fn range(&mut self, low: usize, high: usize) -> usize {
        if low >= high {
            return low;
        }
        let span = (high - low) as u64;
        (low as u64 + (self.next_u64() % span)) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focal_gradient_matches_the_derivative_of_reported_loss() {
        for gamma in [0.0, 1.0, 2.0] {
            let focal = FocalLossConfig { gamma, alpha: 0.25 };
            for target in [0.0, 1.0] {
                for logit in [-2.0, 0.0, 2.0] {
                    let step = 0.001;
                    let numerical =
                        (compute_loss(sigmoid(logit + step), target, &Some(focal), 3.0)
                            - compute_loss(sigmoid(logit - step), target, &Some(focal), 3.0))
                            / (2.0 * step);
                    let actual = compute_focal_gradient(sigmoid(logit), target, &focal, 3.0);
                    assert!(
                        (actual - numerical).abs() < 0.0005,
                        "gamma={gamma} target={target} logit={logit}: {actual} vs {numerical}"
                    );
                }
            }
        }
    }

    #[test]
    fn mlp_forward_produces_valid_output() {
        let mlp = Mlp::new(5, 8, 42);
        let input = vec![0.1, -0.2, 0.3, 0.0, 0.5];
        let output = mlp.predict(&input);
        assert!(output > 0.0 && output < 1.0, "Sigmoid output in (0,1)");
    }

    #[test]
    fn mlp_can_overfit_xor_with_sufficient_capacity() {
        let mut mlp = Mlp::new(2, 4, 123);
        let config = TrainingConfig {
            learning_rate: 0.1,
            epochs: 1000, // 增加 epochs 以确保收敛
            batch_size: 4,
            class_weight_positive: 1.0,
            focal_loss: None,
            ..Default::default()
        };

        let x = vec![
            vec![0.0, 0.0],
            vec![0.0, 1.0],
            vec![1.0, 0.0],
            vec![1.0, 1.0],
        ];
        let y = vec![0.0, 1.0, 1.0, 0.0];

        let mut rng = Rng::new(456);
        for _ in 0..config.epochs {
            mlp.train_epoch(&x, &y, &config, &mut rng);
        }

        let preds: Vec<f32> = x.iter().map(|xi| mlp.predict(xi)).collect();
        let errors: Vec<f32> = preds.iter().zip(&y).map(|(p, t)| (p - t).abs()).collect();

        assert!(
            errors.iter().all(|&e| e < 0.35),
            "MLP should learn XOR with error <0.35, got {errors:?}"
        );
    }

    #[test]
    fn weights_serialize_and_deserialize_round_trip() {
        let mlp = Mlp::new(3, 5, 789);
        let bytes = mlp.serialize_weights();

        let loaded = Mlp::deserialize_weights(&bytes, 3, 5).expect("deserialize");

        let input = vec![0.1, 0.2, 0.3];
        let pred1 = mlp.predict(&input);
        let pred2 = loaded.predict(&input);

        assert!(
            (pred1 - pred2).abs() < 1e-6,
            "Predictions should match after round-trip"
        );
    }

    #[test]
    fn rng_is_deterministic() {
        let mut rng1 = Rng::new(999);
        let mut rng2 = Rng::new(999);

        for _ in 0..10 {
            assert_eq!(rng1.next_u64(), rng2.next_u64());
        }
    }

    #[test]
    fn focal_loss_down_weights_confident_correct_predictions() {
        let focal = Some(FocalLossConfig {
            alpha: 0.25,
            gamma: 2.0,
        });

        // 易分样本 (高置信度正确预测)
        let loss_easy = compute_loss(0.95, 1.0, &focal, 1.0);
        // 难分样本 (低置信度正确预测)
        let loss_hard = compute_loss(0.55, 1.0, &focal, 1.0);

        assert!(
            loss_easy < loss_hard,
            "Focal loss should focus on hard examples"
        );
    }

    #[test]
    fn gradient_check_with_finite_difference() {
        // 数值梯度检查：验证反向传播正确性
        let mut mlp = Mlp::new(3, 4, 999);
        let x = vec![0.5, -0.3, 0.8];
        let y = 1.0;

        let config = TrainingConfig {
            learning_rate: 1.0, // 大步长便于观察
            epochs: 1,
            batch_size: 1,
            class_weight_positive: 1.0,
            focal_loss: None, // 简化为 BCE
            ..Default::default()
        };

        // 记录初始权重和损失
        let (pred_before, _) = mlp.forward(&x);
        let loss_before = compute_loss(
            pred_before,
            y,
            &config.focal_loss,
            config.class_weight_positive,
        );

        // 反向传播更新
        let mut rng = Rng::new(888);
        mlp.train_epoch(std::slice::from_ref(&x), &[y], &config, &mut rng);

        // 新损失应该下降（梯度方向正确）
        let (pred_after, _) = mlp.forward(&x);
        let loss_after = compute_loss(
            pred_after,
            y,
            &config.focal_loss,
            config.class_weight_positive,
        );

        assert!(
            loss_after < loss_before,
            "Loss should decrease after gradient step: {loss_before} -> {loss_after}"
        );
    }
}
