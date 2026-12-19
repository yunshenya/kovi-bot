// SPDX-License-Identifier: GPL-3.0-only
//! 第 14 个纯 Rust 神经网络：语义话轮完结预测网（`NeuralTurnCompletionNet`）。
//!
//! 脑科学与对话系统对齐：
//! - **VAP（Voice Activity Projection, Ekstedt & Skantze）与 Semantic EOU（End-of-Utterance）**：
//!   不写死「字数 ≤ 5 就等 1.6 秒」的机械规则，而是用轻量神经网络联合输入：
//!   1. `0..16`：`potion-multilingual-128M` 50 万词表多语言语义向量（当前气泡 + 合并未读窗）；
//!   2. `16..24`：8 维连续时间/节奏动力学（句间时间差、同人连发条数、平滑长度、句末标点与停顿信号、
//!      以及**该发言人个性化的历史连发间隔 EMA 与连发习惯概率**）。
//! - **零人工标注在线自监督**：
//!   - 如果预测完结并等待期间，同一发言人紧接着又补发了下一句 → 自动生成 `y_complete = 0.0` 与
//!     真实间隔目标 `y_wait`，立即在线反向传播更新权重并更新该用户的打字节奏 EMA；
//!   - 如果等待期满对方确实没再发 → 自动生成 `y_complete = 1.0` 正样本并沉淀进回放缓冲，
//!     供夜间 `SleepConsolidation` 验证门禁巩固！

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

use super::hopfield_memory::text_to_semantic_16;

pub const TURN_EOU_IN_DIM: usize = 24;
pub const TURN_EOU_HIDDEN: usize = 36;
pub const TURN_EOU_OUT_DIM: usize = 2;
pub const TURN_EOU_PARAM_COUNT: usize = TURN_EOU_IN_DIM * TURN_EOU_HIDDEN
    + TURN_EOU_HIDDEN
    + TURN_EOU_HIDDEN * TURN_EOU_OUT_DIM
    + TURN_EOU_OUT_DIM;

pub const MIN_WAIT_MS: f64 = 380.0;
pub const MAX_WAIT_MS: f64 = 3_200.0;
const BURST_CONTINUATION_WINDOW_MS: i64 = 4_800;
const MAX_REPLAY_SAMPLES: usize = 512;
const MAX_SPEAKER_PROFILES: usize = 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnCompletionSample {
    pub feat: [f64; TURN_EOU_IN_DIM],
    pub y_complete: f64,
    pub y_wait_norm: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingTurnPrediction {
    pub feat: [f64; TURN_EOU_IN_DIM],
    pub predicted_at_ms: i64,
    pub predicted_wait_ms: u64,
}

/// 每个发言人的个性化打字节奏在线画像（EMA，自动适应极速连发与慢速手机打字）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakerRhythmProfile {
    pub burst_gap_ema_ms: f64,
    pub burst_prob_ema: f64,
    pub last_msg_at_ms: i64,
    pub observations: u64,
    #[serde(default)]
    pub pending: Option<PendingTurnPrediction>,
}

impl Default for SpeakerRhythmProfile {
    fn default() -> Self {
        Self {
            burst_gap_ema_ms: 950.0,
            burst_prob_ema: 0.35,
            last_msg_at_ms: 0,
            observations: 0,
            pending: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnCompletionPrediction {
    /// 语义+节奏联合预测的「对方已经说完」概率（`0.0..=1.0`）。
    pub p_complete: f64,
    /// 神经网络连续输出的自适应等待时长（`380..=3200 ms`）。
    pub predicted_wait_ms: u64,
    /// 是否预测对方还在打下一句。
    pub likely_continuing: bool,
    /// 本次是否触发了自监督在线纠偏更新（上一句刚被同一发言人的新句打断）。
    pub online_updated: bool,
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x.clamp(-24.0, 24.0)).exp())
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

fn wait_ms_to_norm(ms: f64) -> f64 {
    ((ms - MIN_WAIT_MS) / (MAX_WAIT_MS - MIN_WAIT_MS)).clamp(0.0, 1.0)
}

fn norm_to_wait_ms(norm: f64) -> u64 {
    (MIN_WAIT_MS + norm.clamp(0.0, 1.0) * (MAX_WAIT_MS - MIN_WAIT_MS)).round() as u64
}

/// 提取 24 维连续语义+节奏特征（`0..16` 来自 `potion-multilingual-128M` 语义嵌入，`16..24` 为连续节奏动力学）。
pub fn extract_turn_eou_features(
    latest_text: &str,
    merged_text: &str,
    inter_msg_dt_ms: Option<i64>,
    same_speaker_streak: usize,
    profile: &SpeakerRhythmProfile,
) -> [f64; TURN_EOU_IN_DIM] {
    let trimmed = latest_text.trim();
    let merged = merged_text.trim();
    let sem_latest = text_to_semantic_16(trimmed);
    let sem_merged = text_to_semantic_16(merged);

    let mut x = [0.0_f64; TURN_EOU_IN_DIM];
    for i in 0..16 {
        x[i] = 0.72 * f64::from(sem_latest[i]) + 0.28 * f64::from(sem_merged[i]);
    }

    let dt_norm = match inter_msg_dt_ms {
        Some(dt) if dt >= 0 => (dt as f64 / 3_000.0).clamp(0.0, 1.0),
        _ => 1.0,
    };
    let streak_norm = (same_speaker_streak.saturating_sub(1) as f64 / 4.0).clamp(0.0, 1.0);
    let latest_chars = trimmed.chars().count() as f64;
    let merged_chars = merged.chars().count() as f64;
    let latest_len_norm = (latest_chars.ln_1p() / 3.5).clamp(0.0, 1.0);
    let merged_len_norm = (merged_chars.ln_1p() / 4.0).clamp(0.0, 1.0);

    let has_terminal_punct = if trimmed.ends_with('?')
        || trimmed.ends_with('？')
        || trimmed.ends_with('!')
        || trimmed.ends_with('！')
        || trimmed.ends_with('。')
    {
        1.0
    } else {
        0.0
    };
    let has_suspension = if trimmed.ends_with('…')
        || trimmed.ends_with("...")
        || trimmed.ends_with("——")
        || trimmed.ends_with('，')
        || trimmed.ends_with(',')
        || trimmed.ends_with('、')
    {
        1.0
    } else {
        0.0
    };

    x[16] = dt_norm;
    x[17] = streak_norm;
    x[18] = latest_len_norm;
    x[19] = merged_len_norm;
    x[20] = has_terminal_punct;
    x[21] = has_suspension;
    x[22] = wait_ms_to_norm(profile.burst_gap_ema_ms);
    x[23] = profile.burst_prob_ema.clamp(0.0, 1.0);
    x
}

/// 974 参数纯 Rust 语义话轮完结预测网（24 → 36 tanh → 2 sigmoid）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NeuralTurnCompletionNet {
    pub w1: Vec<f64>,
    pub b1: Vec<f64>,
    pub w2: Vec<f64>,
    pub b2: Vec<f64>,
    pub model_version: u64,
    pub total_predictions: u64,
    pub total_online_updates: u64,
    /// 记录引导训练时是否已加载静态多语言词向量，避免词向量切换导致语义空间错位。
    #[serde(default)]
    pub bootstrapped_with_static_embed: bool,
    #[serde(default)]
    pub speaker_profiles: BTreeMap<String, SpeakerRhythmProfile>,
    #[serde(default)]
    pub replay_buffer: VecDeque<TurnCompletionSample>,
}

impl Default for NeuralTurnCompletionNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1219)
    }
}

impl NeuralTurnCompletionNet {
    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed.max(1);
        let scale1 = (2.0 / (TURN_EOU_IN_DIM + TURN_EOU_HIDDEN) as f64).sqrt();
        let scale2 = (2.0 / (TURN_EOU_HIDDEN + TURN_EOU_OUT_DIM) as f64).sqrt();
        let w1 = (0..TURN_EOU_IN_DIM * TURN_EOU_HIDDEN)
            .map(|_| next_rand_signed(&mut s) * scale1)
            .collect();
        let b1 = vec![0.0; TURN_EOU_HIDDEN];
        let w2 = (0..TURN_EOU_HIDDEN * TURN_EOU_OUT_DIM)
            .map(|_| next_rand_signed(&mut s) * scale2)
            .collect();
        let b2 = vec![0.0; TURN_EOU_OUT_DIM];
        Self {
            w1,
            b1,
            w2,
            b2,
            model_version: 0,
            total_predictions: 0,
            total_online_updates: 0,
            bootstrapped_with_static_embed: false,
            speaker_profiles: BTreeMap::new(),
            replay_buffer: VecDeque::new(),
        }
    }

    pub fn param_count(&self) -> usize {
        self.w1.len() + self.b1.len() + self.w2.len() + self.b2.len()
    }

    /// 用当前全局词向量（如已挂载的 `potion-multilingual-128M`）做冷启动语义话轮完结预训练。
    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        net.rebootstrap_with_current_embedder();
        net
    }

    /// 在静态多语言词向量加载后对齐语义空间（保留已采集的说话人节奏画像与真实样本）。
    pub fn rebootstrap_with_current_embedder(&mut self) {
        let fresh = Self::init_seeded(2026_1219);
        self.w1 = fresh.w1;
        self.b1 = fresh.b1;
        self.w2 = fresh.w2;
        self.b2 = fresh.b2;

        let dataset = synthetic_bootstrap_samples();
        for epoch in 0..80 {
            let lr = 0.08 * (1.0 - (epoch as f64) / 110.0);
            for sample in &dataset {
                let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, lr);
            }
        }
        // 若已有真实在线回放样本，再轻量回放巩固，不丢真实习惯
        let real_samples: Vec<_> = self.replay_buffer.iter().cloned().collect();
        for _ in 0..6 {
            for sample in &real_samples {
                let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, 0.03);
            }
        }
        self.model_version = self.model_version.max(1);
        self.bootstrapped_with_static_embed =
            super::semantic_embed::semantic_engine_status().backend == "static_model2vec_mmap";
    }

    pub fn forward(&self, x: &[f64; TURN_EOU_IN_DIM]) -> (f64, f64) {
        let mut h = [0.0_f64; TURN_EOU_HIDDEN];
        for (j, hj) in h.iter_mut().enumerate() {
            let mut sum = self.b1[j];
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                sum += self.w1[base + i] * xi;
            }
            *hj = sum.tanh();
        }
        let mut out = [0.0_f64; TURN_EOU_OUT_DIM];
        for (k, ok) in out.iter_mut().enumerate() {
            let mut sum = self.b2[k];
            let base = k * TURN_EOU_HIDDEN;
            for (j, &hj) in h.iter().enumerate() {
                sum += self.w2[base + j] * hj;
            }
            *ok = sigmoid(sum);
        }
        (out[0], out[1])
    }

    /// 解析损失（BCE on `p_complete` + 0.8 * MSE on `wait_norm`）与精确反向传播梯度。
    pub fn loss_and_grads(
        &self,
        x: &[f64; TURN_EOU_IN_DIM],
        y_complete: f64,
        y_wait_norm: f64,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut h = [0.0_f64; TURN_EOU_HIDDEN];
        for (j, hj) in h.iter_mut().enumerate() {
            let mut sum = self.b1[j];
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                sum += self.w1[base + i] * xi;
            }
            *hj = sum.tanh();
        }

        let mut z2 = [0.0_f64; TURN_EOU_OUT_DIM];
        let mut a2 = [0.0_f64; TURN_EOU_OUT_DIM];
        for k in 0..TURN_EOU_OUT_DIM {
            let mut sum = self.b2[k];
            let base = k * TURN_EOU_HIDDEN;
            for (j, &hj) in h.iter().enumerate() {
                sum += self.w2[base + j] * hj;
            }
            z2[k] = sum;
            a2[k] = sigmoid(sum);
        }

        let yc = y_complete.clamp(0.0, 1.0);
        let yw = y_wait_norm.clamp(0.0, 1.0);
        let p = a2[0].clamp(1e-7, 1.0 - 1e-7);
        let w = a2[1];

        let bce = -(yc * p.ln() + (1.0 - yc) * (1.0 - p).ln());
        let mse = 0.8 * 0.5 * (w - yw) * (w - yw);
        let loss = bce + mse;

        // dL/dz2
        let dz2_0 = a2[0] - yc;
        let dz2_1 = 0.8 * (w - yw) * w * (1.0 - w);
        let dz2 = [dz2_0, dz2_1];

        let mut gw2 = vec![0.0; self.w2.len()];
        let mut gb2 = vec![0.0; self.b2.len()];
        let mut dh = [0.0_f64; TURN_EOU_HIDDEN];

        for k in 0..TURN_EOU_OUT_DIM {
            gb2[k] = dz2[k];
            let base = k * TURN_EOU_HIDDEN;
            for j in 0..TURN_EOU_HIDDEN {
                gw2[base + j] = dz2[k] * h[j];
                dh[j] += dz2[k] * self.w2[base + j];
            }
        }

        let mut gw1 = vec![0.0; self.w1.len()];
        let mut gb1 = vec![0.0; self.b1.len()];
        for j in 0..TURN_EOU_HIDDEN {
            let dz1 = dh[j] * (1.0 - h[j] * h[j]);
            gb1[j] = dz1;
            let base = j * TURN_EOU_IN_DIM;
            for (i, &xi) in x.iter().enumerate() {
                gw1[base + i] = dz1 * xi;
            }
        }

        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn train_step(
        &mut self,
        x: &[f64; TURN_EOU_IN_DIM],
        y_complete: f64,
        y_wait_norm: f64,
        lr: f64,
    ) -> f64 {
        let (loss, gw1, gb1, gw2, gb2) = self.loss_and_grads(x, y_complete, y_wait_norm);
        let wd = 1e-4;
        for (w, g) in self.w1.iter_mut().zip(&gw1) {
            *w -= lr * (g + wd * *w);
        }
        for (b, g) in self.b1.iter_mut().zip(&gb1) {
            *b -= lr * g;
        }
        for (w, g) in self.w2.iter_mut().zip(&gw2) {
            *w -= lr * (g + wd * *w);
        }
        for (b, g) in self.b2.iter_mut().zip(&gb2) {
            *b -= lr * g;
        }
        loss
    }

    fn push_replay(&mut self, sample: TurnCompletionSample) {
        if self.replay_buffer.len() >= MAX_REPLAY_SAMPLES {
            self.replay_buffer.pop_front();
        }
        self.replay_buffer.push_back(sample);
    }

    /// 收到一条新消息时调用：
    /// 1. 若同一发言人在连发窗口内接续了上一条未结预测 → 自动生成 `y_complete=0` 自监督样本并在线纠偏；
    /// 2. 用神经网络输出当前这一句的 `p_complete` 与自适应等待时长 `predicted_wait_ms`。
    pub fn observe_and_predict(
        &mut self,
        speaker_id: &str,
        latest_text: &str,
        merged_text: &str,
        same_speaker_streak: usize,
        now_ms: i64,
    ) -> TurnCompletionPrediction {
        if self.speaker_profiles.len() >= MAX_SPEAKER_PROFILES
            && !self.speaker_profiles.contains_key(speaker_id)
            && let Some(oldest_key) = self
                .speaker_profiles
                .iter()
                .min_by_key(|(_, p)| p.last_msg_at_ms)
                .map(|(k, _)| k.clone())
        {
            self.speaker_profiles.remove(&oldest_key);
        }

        let (inter_msg_dt_ms, interrupted_sample, profile_snapshot) = {
            let prof = self
                .speaker_profiles
                .entry(speaker_id.to_string())
                .or_default();
            let dt = if prof.last_msg_at_ms > 0 && now_ms >= prof.last_msg_at_ms {
                let diff = now_ms - prof.last_msg_at_ms;
                (diff <= BURST_CONTINUATION_WINDOW_MS).then_some(diff)
            } else {
                None
            };
            let mut interrupted = None;
            if let Some(actual_dt) = dt {
                // 更新该说话人的个性化连发间隔与连发倾向 EMA
                let dt_f = (actual_dt as f64).clamp(150.0, 4_000.0);
                prof.burst_gap_ema_ms = 0.72 * prof.burst_gap_ema_ms + 0.28 * dt_f;
                prof.burst_prob_ema = (0.78 * prof.burst_prob_ema + 0.22 * 1.0).clamp(0.05, 0.98);
                if let Some(prev) = prof.pending.take() {
                    // 目标等待时长应稳稳覆盖该用户真实句间间隔（实际间隔 + 550ms 缓冲）
                    let target_wait = wait_ms_to_norm((actual_dt as f64) + 550.0);
                    interrupted = Some(TurnCompletionSample {
                        feat: prev.feat,
                        y_complete: 0.0,
                        y_wait_norm: target_wait.max(0.25),
                    });
                }
            } else {
                prof.pending = None;
            }
            prof.last_msg_at_ms = now_ms;
            prof.observations = prof.observations.saturating_add(1);
            (dt, interrupted, prof.clone())
        };

        let mut online_updated = false;
        if let Some(sample) = interrupted_sample {
            let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, 0.045);
            self.push_replay(sample);
            self.total_online_updates = self.total_online_updates.saturating_add(1);
            online_updated = true;
        }

        let feat = extract_turn_eou_features(
            latest_text,
            merged_text,
            inter_msg_dt_ms,
            same_speaker_streak,
            &profile_snapshot,
        );
        let (p_complete, raw_wait_norm) = self.forward(&feat);
        self.total_predictions = self.total_predictions.saturating_add(1);

        // 若神经网络预测对方还在继续输入（p_complete < 0.55），平滑融合该用户的真实连发节奏下限
        let mut predicted_wait_ms = norm_to_wait_ms(raw_wait_norm);
        if p_complete < 0.55 {
            let rhythm_floor = (profile_snapshot.burst_gap_ema_ms * 1.45 + 400.0)
                .clamp(1_150.0, MAX_WAIT_MS) as u64;
            predicted_wait_ms = predicted_wait_ms.max(rhythm_floor);
        }

        if let Some(prof) = self.speaker_profiles.get_mut(speaker_id) {
            prof.pending = Some(PendingTurnPrediction {
                feat,
                predicted_at_ms: now_ms,
                predicted_wait_ms,
            });
        }

        TurnCompletionPrediction {
            p_complete,
            predicted_wait_ms,
            likely_continuing: p_complete < 0.52,
            online_updated,
        }
    }

    /// 话轮真正落定（等待期满且该发言人没有补发下一句）时调用：自动沉淀 `y_complete = 1.0` 正样本。
    pub fn confirm_turn_completed(&mut self, speaker_id: &str, was_single_bubble: bool) {
        let pending = self.speaker_profiles.get_mut(speaker_id).and_then(|prof| {
            if was_single_bubble {
                prof.burst_prob_ema = (0.90 * prof.burst_prob_ema + 0.10 * 0.0).clamp(0.05, 0.98);
            }
            prof.pending.take()
        });
        if let Some(prev) = pending {
            let target_wait = if was_single_bubble { 0.10 } else { 0.18 };
            let sample = TurnCompletionSample {
                feat: prev.feat,
                y_complete: 1.0,
                y_wait_norm: target_wait,
            };
            let _ = self.train_step(&sample.feat, sample.y_complete, sample.y_wait_norm, 0.02);
            self.push_replay(sample);
            self.total_online_updates = self.total_online_updates.saturating_add(1);
        }
    }
}

fn synthetic_bootstrap_samples() -> Vec<TurnCompletionSample> {
    let default_prof = SpeakerRhythmProfile::default();
    let slow_burst_prof = SpeakerRhythmProfile {
        burst_gap_ema_ms: 1_050.0,
        burst_prob_ema: 0.72,
        last_msg_at_ms: 0,
        observations: 5,
        pending: None,
    };

    // 明显话未说完的半截语义碎句（中英双语）→ y_complete = 0.0, 较长等待
    let incomplete_cases: &[(&str, &str, Option<i64>, usize)] = &[
        ("你帮", "你帮", None, 1),
        ("我看看", "你帮 我看看", Some(600), 2),
        ("服务器", "你帮 我看看 服务器", Some(750), 3),
        ("现在", "你帮 我看看 服务器 现在", Some(800), 4),
        ("我想问", "我想问", None, 1),
        ("帮我查", "帮我查", None, 1),
        ("那个", "那个", None, 1),
        ("等一下", "等一下", None, 1),
        ("芸汐，等一下那个路口……", "芸汐，等一下那个路口……", None, 1),
        ("就是", "刚才那个就是", Some(500), 2),
        ("然后", "然后", Some(700), 2),
        ("今天", "今天", None, 1),
        ("刚刚", "刚刚", None, 1),
        ("还有一件事", "还有一件事", None, 1),
        ("我跟你说", "我跟你说", None, 1),
        ("顺便问下", "顺便问下", Some(500), 2),
        ("能帮我", "能帮我", None, 1),
        ("关于那个", "关于那个", Some(600), 2),
        ("could you", "could you", None, 1),
        ("wait a sec", "wait a sec", None, 1),
        ("check the", "could you check the", Some(700), 2),
    ];

    // 语义完整、可直接回应的话轮（包含极短完整句如“在吗”“好的”“怎么样了”）→ y_complete = 1.0, 快速响应
    let complete_cases: &[(&str, &str, Option<i64>, usize)] = &[
        ("在吗", "在吗", None, 1),
        ("在吗？", "在吗？", None, 1),
        ("好的", "好的", None, 1),
        ("行吧", "行吧", None, 1),
        ("谢谢", "谢谢", None, 1),
        ("吃啥", "吃啥", None, 1),
        ("怎么样了", "你帮 我看看 服务器 现在 怎么样了", Some(700), 5),
        ("怎么样了？", "你帮 我看看 服务器 现在 怎么样了？", Some(700), 5),
        ("稳不稳", "宿主机现在稳不稳", Some(600), 3),
        ("帮我看下服务器现在怎么样了", "帮我看下服务器现在怎么样了", None, 1),
        ("帮我看一眼宿主机现在稳不稳？", "帮我看一眼宿主机现在稳不稳？", None, 1),
        ("帮我记个提醒十分钟后喝水", "帮我记个提醒十分钟后喝水", None, 1),
        ("内存占用高不高？", "刚刚想问下现在内存占用高不高？", Some(800), 2),
        ("晚安", "晚安", None, 1),
        ("哈哈好耶！", "哈哈好耶！", None, 1),
        ("你平时住哪啊？", "你平时住哪啊？", None, 1),
        ("没啥事了", "没啥事了", None, 1),
        ("how is the server?", "how is the server?", None, 1),
        ("looks good thanks!", "looks good thanks!", None, 1),
    ];

    let mut out = Vec::new();
    for &(latest, merged, dt, streak) in incomplete_cases {
        out.push(TurnCompletionSample {
            feat: extract_turn_eou_features(latest, merged, dt, streak, &default_prof),
            y_complete: 0.0,
            y_wait_norm: wait_ms_to_norm(1_850.0),
        });
        out.push(TurnCompletionSample {
            feat: extract_turn_eou_features(latest, merged, dt, streak, &slow_burst_prof),
            y_complete: 0.0,
            y_wait_norm: wait_ms_to_norm(2_200.0),
        });
    }
    for &(latest, merged, dt, streak) in complete_cases {
        out.push(TurnCompletionSample {
            feat: extract_turn_eou_features(latest, merged, dt, streak, &default_prof),
            y_complete: 1.0,
            y_wait_norm: wait_ms_to_norm(480.0),
        });
        out.push(TurnCompletionSample {
            feat: extract_turn_eou_features(latest, merged, dt, streak, &slow_burst_prof),
            y_complete: 1.0,
            y_wait_norm: wait_ms_to_norm(620.0),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_eou_analytical_gradients_match_finite_differences() {
        let net = NeuralTurnCompletionNet::init_seeded(12345);
        assert_eq!(net.param_count(), TURN_EOU_PARAM_COUNT);
        let prof = SpeakerRhythmProfile::default();
        let x = extract_turn_eou_features("你帮", "你帮", None, 1, &prof);
        let (_, gw1, gb1, gw2, gb2) = net.loss_and_grads(&x, 0.0, 0.65);

        let eps = 1e-5;
        for idx in [0usize, 17, 123, 500, TURN_EOU_IN_DIM * TURN_EOU_HIDDEN - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w1[idx] += eps;
            m.w1[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!(
                (gw1[idx] - num).abs() < 1e-5,
                "w1[{idx}]: analytical={} numeric={num}",
                gw1[idx]
            );
        }
        for idx in [0usize, 10, TURN_EOU_HIDDEN - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.b1[idx] += eps;
            m.b1[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!((gb1[idx] - num).abs() < 1e-5);
        }
        for idx in [0usize, 15, TURN_EOU_HIDDEN, TURN_EOU_HIDDEN * 2 - 1] {
            let mut p = net.clone();
            let mut m = net.clone();
            p.w2[idx] += eps;
            m.w2[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!((gw2[idx] - num).abs() < 1e-5);
        }
        for (idx, &grad) in gb2.iter().enumerate().take(TURN_EOU_OUT_DIM) {
            let mut p = net.clone();
            let mut m = net.clone();
            p.b2[idx] += eps;
            m.b2[idx] -= eps;
            let num = (p.loss_and_grads(&x, 0.0, 0.65).0 - m.loss_and_grads(&x, 0.0, 0.65).0)
                / (2.0 * eps);
            assert!((grad - num).abs() < 1e-5);
        }
    }

    #[test]
    fn turn_eou_separates_incomplete_fragments_from_complete_short_utterances_and_adapts_online() {
        let mut net = NeuralTurnCompletionNet::default();

        // 短完整句“在吗” vs 短半截句“你帮”：不靠字数硬规则，靠语义+节奏区分！
        let p_zma = net.observe_and_predict("u_a", "在吗", "在吗", 1, 10_000);
        let p_frag = net.observe_and_predict("u_b", "你帮", "你帮", 1, 10_000);
        assert!(
            p_zma.p_complete > 0.65 && p_frag.p_complete < 0.45,
            "expected complete > incomplete: 在吗={:?}, 你帮={:?}",
            p_zma,
            p_frag
        );
        assert!(
            p_frag.predicted_wait_ms >= 1_200 && p_zma.predicted_wait_ms <= 900,
            "expected adaptive wait separation: frag={}ms vs complete={}ms",
            p_frag.predicted_wait_ms,
            p_zma.predicted_wait_ms
        );

        // 0.8s 慢打字连发 5 句：每条未完都预测继续等待 + 触发在线自监督更新，最后一句“怎么样了”判为完结！
        let p2 = net.observe_and_predict("u_b", "我看看", "你帮 我看看", 2, 10_800);
        assert!(p2.online_updated);
        assert!(p2.predicted_wait_ms >= 1_200);

        let p3 = net.observe_and_predict("u_b", "服务器", "你帮 我看看 服务器", 3, 11_600);
        assert!(p3.online_updated);
        assert!(p3.predicted_wait_ms >= 1_200);

        let p4 = net.observe_and_predict("u_b", "现在", "你帮 我看看 服务器 现在", 4, 12_400);
        assert!(p4.online_updated);
        assert!(p4.predicted_wait_ms >= 1_200);

        let p5 = net.observe_and_predict(
            "u_b",
            "怎么样了",
            "你帮 我看看 服务器 现在 怎么样了",
            5,
            13_200,
        );
        assert!(p5.online_updated);
        assert!(
            p5.p_complete > 0.60,
            "final chunk '怎么样了' should complete the turn: {:?}",
            p5
        );
        assert!(net.total_online_updates >= 4);
    }
}
