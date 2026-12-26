// SPDX-License-Identifier: GPL-3.0-only
//! #32 与岭回归的同输入对照。线上只给建议，不回写权重和业务策略。
//! 评分按六个目标的训练尺度计算。标量效价保留符号，语调增益逆变换。
use super::global_workspace_net::*;
use serde::Serialize;
use std::sync::OnceLock;

type Row = [f64; GWT_OUT_DIM];
const D: usize = GWT_NUM_REGIONS * GWT_REGION_IN_DIM;
const ALPHAS: [f64; 5] = [0.01, 0.1, 1., 10., 100.];
const SEEDS: [u64; 5] = [2026_1218 + 337, 2026_1232, 42, 2026_0001, 2026_1901];

fn vector(x: &GlobalWorkspaceInput) -> [f64; D] {
    std::array::from_fn(|i| x.regions[i / GWT_REGION_IN_DIM][i % GWT_REGION_IN_DIM])
}

fn neural(y: &GlobalWorkspaceBroadcast) -> Row {
    [
        y.global_valence,
        y.global_arousal,
        y.global_energy,
        y.global_restraint,
        (y.prosody_granularity_gain - 0.55) / 0.70,
        y.initiative_suppression,
    ]
}

fn mean(data: &[GlobalWorkspaceSample]) -> Row {
    std::array::from_fn(|j| data.iter().map(|s| s.target[j]).sum::<f64>() / data.len() as f64)
}

fn mse(a: Row, b: Row) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f64>() / GWT_OUT_DIM as f64
}

fn dot(a: &[f64; D], b: &[f64; D]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

struct Ridge {
    center: [f64; D],
    bias: Row,
    weights: [Row; D],
    alpha: f64,
}

impl Ridge {
    // 题目少于特征，解小规模对偶方程。输入与输出同时中心化，截距不惩罚。
    fn fit(data: &[GlobalWorkspaceSample], alpha: f64) -> Self {
        let n = data.len();
        let mut x: Vec<_> = data.iter().map(|s| vector(&s.input)).collect();
        let center = std::array::from_fn(|i| x.iter().map(|r| r[i]).sum::<f64>() / n as f64);
        for row in &mut x {
            for (v, c) in row.iter_mut().zip(center) {
                *v -= c;
            }
        }
        let bias = mean(data);
        let mut b: Vec<Row> = data
            .iter()
            .map(|s| std::array::from_fn(|j| s.target[j] - bias[j]))
            .collect();
        let mut l = vec![vec![0.; n]; n];
        for i in 0..n {
            for j in 0..=i {
                let v = dot(&x[i], &x[j]) - (0..j).map(|k| l[i][k] * l[j][k]).sum::<f64>();
                l[i][j] = if i == j {
                    (v + alpha).sqrt()
                } else {
                    v / l[j][j]
                };
            }
            b[i] = std::array::from_fn(|j| {
                (b[i][j] - (0..i).map(|k| l[i][k] * b[k][j]).sum::<f64>()) / l[i][i]
            });
        }
        for i in (0..n).rev() {
            b[i] = std::array::from_fn(|j| {
                (b[i][j] - (i + 1..n).map(|k| l[k][i] * b[k][j]).sum::<f64>()) / l[i][i]
            });
        }
        let weights = std::array::from_fn(|j| {
            std::array::from_fn(|k| (0..n).map(|i| x[i][j] * b[i][k]).sum())
        });
        Self {
            center,
            bias,
            weights,
            alpha,
        }
    }

    fn predict(&self, input: &GlobalWorkspaceInput) -> Row {
        let x = vector(input);
        std::array::from_fn(|k| {
            self.bias[k]
                + (0..D)
                    .map(|j| (x[j] - self.center[j]) * self.weights[j][k])
                    .sum::<f64>()
        })
    }

    fn tuned(data: &[GlobalWorkspaceSample]) -> Self {
        let loss = |alpha: &f64| {
            data.iter()
                .enumerate()
                .map(|(i, row)| {
                    let mut inner = data.to_vec();
                    inner.remove(i);
                    mse(Self::fit(&inner, *alpha).predict(&row.input), row.target)
                })
                .sum::<f64>()
        };
        let best = ALPHAS
            .into_iter()
            .min_by(|a, b| loss(a).total_cmp(&loss(b)))
            .unwrap();
        Self::fit(data, best)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Advice {
    pub at_ms: i64,
    pub model_version: u64,
    pub neural: Row,
    pub ridge: Row,
    pub ridge_alpha: f64,
    pub affects_action: bool,
}

/// 两套建议使用完全相同的观测。只保留脱敏数值，不保存原文和输入。
pub fn compare(
    input: &GlobalWorkspaceInput,
    output: &GlobalWorkspaceBroadcast,
    version: u64,
    at_ms: i64,
) -> Advice {
    static BASELINE: OnceLock<Ridge> = OnceLock::new();
    let ridge = BASELINE.get_or_init(|| Ridge::tuned(&bootstrap_global_workspace_dataset()));
    Advice {
        at_ms,
        model_version: version,
        neural: neural(output),
        ridge: ridge.predict(input),
        ridge_alpha: ridge.alpha,
        affects_action: false,
    }
}

#[derive(Serialize)]
pub struct Comparison {
    pub dataset: &'static str,
    pub scenes: usize,
    pub seeds: [u64; 5],
    pub mean_mse: f64,
    pub nearest_mse: f64,
    pub ridge_mse: f64,
    pub ridge_alphas: Vec<f64>,
    pub neural_mse: [f64; 5],
    pub fold_errors: Vec<[f64; 8]>,
}

fn baseline_fold(train: &[GlobalWorkspaceSample], test: &GlobalWorkspaceSample) -> ([f64; 3], f64) {
    let dist = |s: &GlobalWorkspaceSample| {
        vector(&s.input)
            .into_iter()
            .zip(vector(&test.input))
            .map(|(x, y)| (x - y).powi(2))
            .sum::<f64>()
    };
    let nearest = train
        .iter()
        .min_by(|a, b| dist(a).total_cmp(&dist(b)))
        .unwrap();
    let ridge = Ridge::tuned(train);
    (
        [
            mse(mean(train), test.target),
            mse(nearest.target, test.target),
            mse(ridge.predict(&test.input), test.target),
        ],
        ridge.alpha,
    )
}

/// 外层留一整个情景。内层仅对剩余情景选择正则项，神经网使用与初始化完全相同的训练器。
pub fn benchmark() -> Comparison {
    let rows = bootstrap_global_workspace_dataset();
    let mut fold_errors = Vec::new();
    let mut ridge_alphas = Vec::new();
    for i in 0..rows.len() {
        let mut train = rows.clone();
        let test = train.remove(i);
        let (baselines, alpha) = baseline_fold(&train, &test);
        ridge_alphas.push(alpha);
        let mut errors = [0.; 8];
        errors[..3].copy_from_slice(&baselines);
        for (j, seed) in SEEDS.iter().enumerate() {
            let net = NeuralGlobalWorkspaceTransformer::fit_bootstrap(*seed, &train);
            errors[j + 3] = mse(neural(&net.predict_only(&test.input)), test.target);
        }
        fold_errors.push(errors);
    }
    let avg = |j: usize| fold_errors.iter().map(|r| r[j]).sum::<f64>() / rows.len() as f64;
    Comparison {
        dataset: "synthetic_loo_not_independent_acceptance",
        scenes: rows.len(),
        seeds: SEEDS,
        mean_mse: avg(0),
        nearest_mse: avg(1),
        ridge_mse: avg(2),
        ridge_alphas,
        neural_mse: std::array::from_fn(|j| avg(j + 3)),
        fold_errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_ridge_matches_independent_reference_without_using_outer_labels() {
        let rows = bootstrap_global_workspace_dataset();
        let mut total = 0.;
        for i in 0..rows.len() {
            let mut train = rows.clone();
            let mut test = train.remove(i);
            let (errors, alpha) = baseline_fold(&train, &test);
            total += errors[2];
            test.target = [1.; 6];
            assert_eq!(baseline_fold(&train, &test).1, alpha);
        }
        // 独立的中心化 NumPy 双精度线性方程求解结果，舍入到六位小数。
        assert!((total / rows.len() as f64 - 0.022095).abs() < 0.00000051);
    }
}
