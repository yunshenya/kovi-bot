// SPDX-License-Identifier: GPL-3.0-only
//! #28 前扣带回情绪惯性动力学与发后冲突自省网（`NeuralMoodInertiaAccNet`，纯 Rust）。
//!
//! 脑科学 & 论文对齐：
//! - **Emotional Inertia（Kuppens, Allen & Sheeber, 2010）**：
//!   真实人类的情绪不会像无状态聊天机器人那样上一秒被凶、下一秒立刻笑嘻嘻；
//!   情绪冲击存在神经可控的连续时间半衰期（情绪余震 `hurt_residue` / `valence_inertia` / `awkward_residue`），
//!   真诚缓和会加速神经衰减，而冷漠敷衍会让余震持续多轮；
//! - **ACC Conflict Monitoring & Post-Error Adjustment（Botvinick et al., 2001）**：
//!   前扣带回在发出一条消息后的瞬间自动做一次极轻量自省，检测“我的回复和对方隐含情绪/话题是否错位、
//!   是不是说岔了或有点冷场尴尬”，高冲突时拉高尴尬余震并产生自然“补一句/找补”的神经冲动；
//! - **严格房间隔离**：每个 `room_id` 拥有独立的情绪惯性状态，A 房间吵架绝不迁怒 B 房间。

#![allow(clippy::needless_range_loop)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const INERTIA_IN_DIM: usize = 12;
pub const INERTIA_HIDDEN: usize = 20;
pub const INERTIA_OUT_DIM: usize = 4; // [decay_rate_norm, impulse_gain, hurt_delta_prob, awkward_delta_prob]

pub const ACC_IN_DIM: usize = 10;
pub const ACC_HIDDEN: usize = 16;
pub const ACC_OUT_DIM: usize = 2; // [conflict_prob, repair_impulse_prob]

pub const MOOD_INERTIA_ACC_PARAM_COUNT: usize =
    (INERTIA_HIDDEN * INERTIA_IN_DIM + INERTIA_HIDDEN) // 260
    + (INERTIA_OUT_DIM * INERTIA_HIDDEN + INERTIA_OUT_DIM) // 84
    + (ACC_HIDDEN * ACC_IN_DIM + ACC_HIDDEN) // 176
    + (ACC_OUT_DIM * ACC_HIDDEN + ACC_OUT_DIM); // 34 -> total 554

const MAX_TRACKED_ROOMS: usize = 128;
const MAX_ONLINE_SAMPLES: usize = 96;

#[inline]
fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x.clamp(-24.0, 24.0)).exp())
}

#[inline]
fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

#[inline]
fn silu_deriv(x: f64) -> f64 {
    let s = sigmoid(x);
    s * (1.0 + x * (1.0 - s))
}

fn next_rand_signed(state: &mut u64) -> f64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let u = ((*state >> 11) as f64) / ((1u64 << 53) as f64);
    u * 2.0 - 1.0
}

/// 单个房间隔离的连续情绪惯性状态。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoomMoodInertia {
    /// 跨轮持续效价惯性 `[-1, 1]`（正=余暖，负=余冷/低落）
    pub valence_inertia: f64,
    /// 委屈/被冒犯余震 `0..1`（不会一秒清零，需随时间与温和互动逐步消退）
    pub hurt_residue: f64,
    /// 尴尬/说岔了后的别扭余震 `0..1`
    pub awkward_residue: f64,
    /// 最近一次更新时间戳
    pub last_update_ms: i64,
}

impl Default for RoomMoodInertia {
    fn default() -> Self {
        Self {
            valence_inertia: 0.0,
            hurt_residue: 0.0,
            awkward_residue: 0.0,
            last_update_ms: 0,
        }
    }
}

impl RoomMoodInertia {
    /// 若情绪余震明显，输出极简内省感受供语义生成自然体现（绝非命令式规则）。
    pub fn subtle_feeling_hint(&self) -> Option<String> {
        if self.hurt_residue >= 0.45 {
            Some(format!(
                "刚才还有点委屈/没完全缓过来（情绪余震 {:.0}%），语气自然稍微收敛一点，不必强行假装完全没事。",
                self.hurt_residue * 100.0
            ))
        } else if self.awkward_residue >= 0.50 {
            Some(format!(
                "刚聊得有一点点小尴尬/接岔（别扭感 {:.0}%），可以轻快自然带过或顺口圆一下。",
                self.awkward_residue * 100.0
            ))
        } else if self.valence_inertia >= 0.55 {
            Some("刚才聊得挺开心，心里还留着一点轻快余温。".into())
        } else {
            None
        }
    }
}

/// 前扣带回发后自省输出。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccConflictReadout {
    pub conflict_prob: f64,
    pub repair_impulse_prob: f64,
    pub hurt_residue: f64,
    pub awkward_residue: f64,
    pub valence_inertia: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InertiaTrainSample {
    pub x: [f64; INERTIA_IN_DIM],
    pub target: [f64; INERTIA_OUT_DIM],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccTrainSample {
    pub x: [f64; ACC_IN_DIM],
    pub target: [f64; ACC_OUT_DIM],
}

/// 构造 12 维情绪惯性动力学输入特征。
#[allow(clippy::too_many_arguments)]
pub fn build_inertia_features(
    dt_mins: f64,
    incoming_valence: f64,
    incoming_friction: f64,
    familiarity: f64,
    cur_hurt: f64,
    cur_awkward: f64,
    cur_valence_inertia: f64,
    energy: f64,
    arousal: f64,
    repair_warmth_signal: f64,
    tom_subtext: f64,
    is_group: bool,
) -> [f64; INERTIA_IN_DIM] {
    [
        (1.0 + dt_mins.max(0.0)).ln() / 5.0,
        incoming_valence.clamp(-1.0, 1.0),
        incoming_friction.clamp(0.0, 1.0),
        familiarity.clamp(0.0, 1.0),
        cur_hurt.clamp(0.0, 1.0),
        cur_awkward.clamp(0.0, 1.0),
        cur_valence_inertia.clamp(-1.0, 1.0),
        energy.clamp(0.0, 1.0),
        arousal.clamp(0.0, 1.0),
        repair_warmth_signal.clamp(0.0, 1.0),
        tom_subtext.clamp(0.0, 1.0),
        if is_group { 1.0 } else { 0.0 },
    ]
}

/// 构造 10 维前扣带回发后冲突自省输入特征。
#[allow(clippy::too_many_arguments)]
pub fn build_acc_conflict_features(
    reply_chars: usize,
    user_chars: usize,
    valence_mismatch: f64,
    tom_subtext: f64,
    hurt_residue: f64,
    awkward_residue: f64,
    naturalness_score: f64,
    semantic_alignment: f64,
    energy: f64,
    is_group: bool,
) -> [f64; ACC_IN_DIM] {
    let rc = (1.0 + reply_chars as f64).ln() / 80.0_f64.ln();
    let uc = (1.0 + user_chars as f64).ln() / 80.0_f64.ln();
    [
        rc.clamp(0.0, 1.5),
        uc.clamp(0.0, 1.5),
        valence_mismatch.clamp(0.0, 1.0),
        tom_subtext.clamp(0.0, 1.0),
        hurt_residue.clamp(0.0, 1.0),
        awkward_residue.clamp(0.0, 1.0),
        naturalness_score.clamp(0.0, 1.0),
        semantic_alignment.clamp(0.0, 1.0),
        energy.clamp(0.0, 1.0),
        if is_group { 1.0 } else { 0.0 },
    ]
}

/// `#28 NeuralMoodInertiaAccNet`（554 参数纯 Rust 情绪惯性 + ACC 冲突监测网）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NeuralMoodInertiaAccNet {
    // 子头 A：情绪惯性微分动力学网络
    pub wi1: Vec<f64>,
    pub bi1: Vec<f64>,
    pub wi2: Vec<f64>,
    pub bi2: Vec<f64>,
    // 子头 B：ACC 发后冲突监测与自省找补网络
    pub wa1: Vec<f64>,
    pub ba1: Vec<f64>,
    pub wa2: Vec<f64>,
    pub ba2: Vec<f64>,
    pub model_version: u64,
    pub total_inertia_steps: u64,
    pub total_acc_audits: u64,
    pub total_repair_impulses: u64,
    pub total_online_updates: u64,
    #[serde(default)]
    pub room_inertia: BTreeMap<String, RoomMoodInertia>,
    #[serde(default)]
    pub last_acc_readout: Option<AccConflictReadout>,
    #[serde(default)]
    pub online_inertia_samples: Vec<InertiaTrainSample>,
    #[serde(default)]
    pub online_acc_samples: Vec<AccTrainSample>,
}

impl Default for NeuralMoodInertiaAccNet {
    fn default() -> Self {
        Self::bootstrapped(2026_1228)
    }
}

impl NeuralMoodInertiaAccNet {
    pub fn param_count(&self) -> usize {
        self.wi1.len()
            + self.bi1.len()
            + self.wi2.len()
            + self.bi2.len()
            + self.wa1.len()
            + self.ba1.len()
            + self.wa2.len()
            + self.ba2.len()
    }

    pub fn init_seeded(seed: u64) -> Self {
        let mut s = seed ^ 0x4143_4332_3800_0001;
        let init_mat = |rows: usize, cols: usize, st: &mut u64| -> Vec<f64> {
            let scale = (2.0 / (rows + cols) as f64).sqrt() * 0.7;
            (0..rows * cols)
                .map(|_| next_rand_signed(st) * scale)
                .collect()
        };
        Self {
            wi1: init_mat(INERTIA_HIDDEN, INERTIA_IN_DIM, &mut s),
            bi1: vec![0.0; INERTIA_HIDDEN],
            wi2: init_mat(INERTIA_OUT_DIM, INERTIA_HIDDEN, &mut s),
            bi2: vec![-0.5, -0.3, -1.0, -1.0],
            wa1: init_mat(ACC_HIDDEN, ACC_IN_DIM, &mut s),
            ba1: vec![0.0; ACC_HIDDEN],
            wa2: init_mat(ACC_OUT_DIM, ACC_HIDDEN, &mut s),
            ba2: vec![-1.2, -1.5],
            model_version: 0,
            total_inertia_steps: 0,
            total_acc_audits: 0,
            total_repair_impulses: 0,
            total_online_updates: 0,
            room_inertia: BTreeMap::new(),
            last_acc_readout: None,
            online_inertia_samples: Vec::new(),
            online_acc_samples: Vec::new(),
        }
    }

    pub fn bootstrapped(seed: u64) -> Self {
        let mut net = Self::init_seeded(seed);
        let (idata, adata) = bootstrap_mood_acc_datasets();
        for epoch in 0..600 {
            let lr = if epoch < 300 { 0.45 } else { 0.22 };
            let _ = net.train_inertia_epoch(&idata, lr, 2e-4);
            let _ = net.train_acc_epoch(&adata, lr, 2e-4);
        }
        net.model_version = 1;
        net
    }

    pub fn forward_inertia_probs(&self, x: &[f64; INERTIA_IN_DIM]) -> [f64; INERTIA_OUT_DIM] {
        let mut h = [0.0_f64; INERTIA_HIDDEN];
        for r in 0..INERTIA_HIDDEN {
            let mut acc = self.bi1[r];
            let row = r * INERTIA_IN_DIM;
            for c in 0..INERTIA_IN_DIM {
                acc += self.wi1[row + c] * x[c];
            }
            h[r] = silu(acc);
        }
        let mut out = [0.0_f64; INERTIA_OUT_DIM];
        for o in 0..INERTIA_OUT_DIM {
            let mut acc = self.bi2[o];
            let row = o * INERTIA_HIDDEN;
            for r in 0..INERTIA_HIDDEN {
                acc += self.wi2[row + r] * h[r];
            }
            out[o] = sigmoid(acc);
        }
        out
    }

    pub fn forward_acc_probs(&self, x: &[f64; ACC_IN_DIM]) -> [f64; ACC_OUT_DIM] {
        let mut h = [0.0_f64; ACC_HIDDEN];
        for r in 0..ACC_HIDDEN {
            let mut acc = self.ba1[r];
            let row = r * ACC_IN_DIM;
            for c in 0..ACC_IN_DIM {
                acc += self.wa1[row + c] * x[c];
            }
            h[r] = silu(acc);
        }
        let mut out = [0.0_f64; ACC_OUT_DIM];
        for o in 0..ACC_OUT_DIM {
            let mut acc = self.ba2[o];
            let row = o * ACC_HIDDEN;
            for r in 0..ACC_HIDDEN {
                acc += self.wa2[row + r] * h[r];
            }
            out[o] = sigmoid(acc);
        }
        out
    }

    /// 按真实经过时间与输入冲击推进某房间的情绪惯性 ODE（严格单房隔离）。
    #[allow(clippy::too_many_arguments)]
    pub fn step_room_inertia(
        &mut self,
        room_id: &str,
        now_ms: i64,
        incoming_valence: f64,
        incoming_friction: f64,
        familiarity: f64,
        energy: f64,
        arousal: f64,
        repair_warmth_signal: f64,
        tom_subtext: f64,
        is_group: bool,
    ) -> RoomMoodInertia {
        if !self.room_inertia.contains_key(room_id) && self.room_inertia.len() >= MAX_TRACKED_ROOMS
            && let Some(oldest) = self
                .room_inertia
                .iter()
                .min_by_key(|(_, st)| st.last_update_ms)
                .map(|(k, _)| k.clone())
        {
            self.room_inertia.remove(&oldest);
        }
        let cur = self.room_inertia.get(room_id).copied().unwrap_or_default();
        let dt_mins = if cur.last_update_ms > 0 && now_ms > cur.last_update_ms {
            ((now_ms - cur.last_update_ms) as f64 / 60_000.0).clamp(0.02, 720.0)
        } else {
            1.0
        };
        let x = build_inertia_features(
            dt_mins,
            incoming_valence,
            incoming_friction,
            familiarity,
            cur.hurt_residue,
            cur.awkward_residue,
            cur.valence_inertia,
            energy,
            arousal,
            repair_warmth_signal,
            tom_subtext,
            is_group,
        );
        let p = self.forward_inertia_probs(&x);
        // 连续时间指数松弛：衰减率 lambda ∈ [0.015, 0.22]/min（半衰期约 3~46 分钟，随神经预测自适应）
        let lambda = 0.015 + p[0] * 0.205;
        let retain = (-lambda * dt_mins).exp();
        let gain = 0.15 + p[1] * 0.55;

        let next_valence = (cur.valence_inertia * retain + incoming_valence.clamp(-1.0, 1.0) * gain)
            .clamp(-1.0, 1.0);
        // 温和道歉/安抚可加速委屈余震消散，否则自然保留较慢半衰期
        let hurt_soothe = if repair_warmth_signal > 0.55 {
            0.70
        } else {
            0.94
        };
        let next_hurt = (cur.hurt_residue * retain * hurt_soothe
            + p[2] * incoming_friction.clamp(0.0, 1.0) * 0.85)
            .clamp(0.0, 1.0);
        let next_awk = (cur.awkward_residue * retain * 0.88 + p[3] * 0.45).clamp(0.0, 1.0);

        let updated = RoomMoodInertia {
            valence_inertia: next_valence,
            hurt_residue: next_hurt,
            awkward_residue: next_awk,
            last_update_ms: now_ms,
        };
        self.room_inertia.insert(room_id.to_string(), updated);
        self.total_inertia_steps = self.total_inertia_steps.saturating_add(1);
        updated
    }

    /// 发后 ACC 快速自省：评估刚发出的回复与上下文是否错位/尴尬，并更新房间尴尬余震。
    #[allow(clippy::too_many_arguments)]
    pub fn audit_post_send(
        &mut self,
        room_id: &str,
        reply_chars: usize,
        user_chars: usize,
        valence_mismatch: f64,
        tom_subtext: f64,
        naturalness_score: f64,
        semantic_alignment: f64,
        energy: f64,
        is_group: bool,
    ) -> AccConflictReadout {
        let cur = self.room_inertia.get(room_id).copied().unwrap_or_default();
        let x = build_acc_conflict_features(
            reply_chars,
            user_chars,
            valence_mismatch,
            tom_subtext,
            cur.hurt_residue,
            cur.awkward_residue,
            naturalness_score,
            semantic_alignment,
            energy,
            is_group,
        );
        let p = self.forward_acc_probs(&x);
        let conflict = p[0];
        let repair = p[1];

        let mut updated = cur;
        if conflict >= 0.55 {
            updated.awkward_residue = (updated.awkward_residue + (conflict - 0.45) * 0.55).clamp(0.0, 1.0);
            self.room_inertia.insert(room_id.to_string(), updated);
        }
        self.total_acc_audits = self.total_acc_audits.saturating_add(1);
        if repair >= 0.65 {
            self.total_repair_impulses = self.total_repair_impulses.saturating_add(1);
        }
        let readout = AccConflictReadout {
            conflict_prob: conflict,
            repair_impulse_prob: repair,
            hurt_residue: updated.hurt_residue,
            awkward_residue: updated.awkward_residue,
            valence_inertia: updated.valence_inertia,
        };
        self.last_acc_readout = Some(readout);
        readout
    }

    pub fn record_online_acc_feedback(&mut self, x: [f64; ACC_IN_DIM], target: [f64; ACC_OUT_DIM]) {
        let sample = AccTrainSample { x, target };
        let _ = self.train_acc_epoch(std::slice::from_ref(&sample), 0.015, 2e-4);
        if self.online_acc_samples.len() >= MAX_ONLINE_SAMPLES {
            self.online_acc_samples.remove(0);
        }
        self.online_acc_samples.push(sample);
        self.total_online_updates = self.total_online_updates.saturating_add(1);
    }

    pub fn purge_room(&mut self, room_id: &str) -> bool {
        self.room_inertia.remove(room_id).is_some()
    }

    pub fn inertia_loss_and_grads(
        &self,
        sample: &InertiaTrainSample,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut pre = [0.0_f64; INERTIA_HIDDEN];
        let mut h = [0.0_f64; INERTIA_HIDDEN];
        for r in 0..INERTIA_HIDDEN {
            let mut acc = self.bi1[r];
            let row = r * INERTIA_IN_DIM;
            for c in 0..INERTIA_IN_DIM {
                acc += self.wi1[row + c] * sample.x[c];
            }
            pre[r] = acc;
            h[r] = silu(acc);
        }
        let mut loss = 0.0;
        let mut dz = [0.0_f64; INERTIA_OUT_DIM];
        for o in 0..INERTIA_OUT_DIM {
            let mut z = self.bi2[o];
            let row = o * INERTIA_HIDDEN;
            for r in 0..INERTIA_HIDDEN {
                z += self.wi2[row + r] * h[r];
            }
            let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
            let y = sample.target[o].clamp(0.0, 1.0);
            loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (INERTIA_OUT_DIM as f64);
            dz[o] = (p - y) / (INERTIA_OUT_DIM as f64);
        }
        let mut gw2 = vec![0.0; INERTIA_OUT_DIM * INERTIA_HIDDEN];
        let mut gb2 = vec![0.0; INERTIA_OUT_DIM];
        let mut dh = [0.0_f64; INERTIA_HIDDEN];
        for o in 0..INERTIA_OUT_DIM {
            gb2[o] = dz[o];
            let row = o * INERTIA_HIDDEN;
            for r in 0..INERTIA_HIDDEN {
                gw2[row + r] = dz[o] * h[r];
                dh[r] += dz[o] * self.wi2[row + r];
            }
        }
        let mut gw1 = vec![0.0; INERTIA_HIDDEN * INERTIA_IN_DIM];
        let mut gb1 = vec![0.0; INERTIA_HIDDEN];
        for r in 0..INERTIA_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            gb1[r] = dpre;
            let row = r * INERTIA_IN_DIM;
            for c in 0..INERTIA_IN_DIM {
                gw1[row + c] = dpre * sample.x[c];
            }
        }
        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn acc_loss_and_grads(
        &self,
        sample: &AccTrainSample,
    ) -> (f64, Vec<f64>, Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut pre = [0.0_f64; ACC_HIDDEN];
        let mut h = [0.0_f64; ACC_HIDDEN];
        for r in 0..ACC_HIDDEN {
            let mut acc = self.ba1[r];
            let row = r * ACC_IN_DIM;
            for c in 0..ACC_IN_DIM {
                acc += self.wa1[row + c] * sample.x[c];
            }
            pre[r] = acc;
            h[r] = silu(acc);
        }
        let mut loss = 0.0;
        let mut dz = [0.0_f64; ACC_OUT_DIM];
        for o in 0..ACC_OUT_DIM {
            let mut z = self.ba2[o];
            let row = o * ACC_HIDDEN;
            for r in 0..ACC_HIDDEN {
                z += self.wa2[row + r] * h[r];
            }
            let p = sigmoid(z).clamp(1e-7, 1.0 - 1e-7);
            let y = sample.target[o].clamp(0.0, 1.0);
            loss += -(y * p.ln() + (1.0 - y) * (1.0 - p).ln()) / (ACC_OUT_DIM as f64);
            dz[o] = (p - y) / (ACC_OUT_DIM as f64);
        }
        let mut gw2 = vec![0.0; ACC_OUT_DIM * ACC_HIDDEN];
        let mut gb2 = vec![0.0; ACC_OUT_DIM];
        let mut dh = [0.0_f64; ACC_HIDDEN];
        for o in 0..ACC_OUT_DIM {
            gb2[o] = dz[o];
            let row = o * ACC_HIDDEN;
            for r in 0..ACC_HIDDEN {
                gw2[row + r] = dz[o] * h[r];
                dh[r] += dz[o] * self.wa2[row + r];
            }
        }
        let mut gw1 = vec![0.0; ACC_HIDDEN * ACC_IN_DIM];
        let mut gb1 = vec![0.0; ACC_HIDDEN];
        for r in 0..ACC_HIDDEN {
            let dpre = dh[r] * silu_deriv(pre[r]);
            gb1[r] = dpre;
            let row = r * ACC_IN_DIM;
            for c in 0..ACC_IN_DIM {
                gw1[row + c] = dpre * sample.x[c];
            }
        }
        (loss, gw1, gb1, gw2, gb2)
    }

    pub fn eval_acc_loss(&self, samples: &[AccTrainSample]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        samples
            .iter()
            .map(|s| self.acc_loss_and_grads(s).0)
            .sum::<f64>()
            / (samples.len() as f64)
    }

    pub fn train_inertia_epoch(
        &mut self,
        samples: &[InertiaTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let (mut aw1, mut ab1, mut aw2, mut ab2) = (
            vec![0.0; self.wi1.len()],
            vec![0.0; self.bi1.len()],
            vec![0.0; self.wi2.len()],
            vec![0.0; self.bi2.len()],
        );
        for s in samples {
            let (l, g1, gb1, g2, gb2) = self.inertia_loss_and_grads(s);
            total += l;
            for (a, b) in aw1.iter_mut().zip(&g1) { *a += *b; }
            for (a, b) in ab1.iter_mut().zip(&gb1) { *a += *b; }
            for (a, b) in aw2.iter_mut().zip(&g2) { *a += *b; }
            for (a, b) in ab2.iter_mut().zip(&gb2) { *a += *b; }
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi = *wi * (1.0 - lr * wd) - lr * (gi * inv_n).clamp(-3.0, 3.0);
            }
        };
        apply(&mut self.wi1, &aw1, weight_decay);
        apply(&mut self.bi1, &ab1, 0.0);
        apply(&mut self.wi2, &aw2, weight_decay);
        apply(&mut self.bi2, &ab2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }

    pub fn train_acc_epoch(
        &mut self,
        samples: &[AccTrainSample],
        lr: f64,
        weight_decay: f64,
    ) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        let (mut aw1, mut ab1, mut aw2, mut ab2) = (
            vec![0.0; self.wa1.len()],
            vec![0.0; self.ba1.len()],
            vec![0.0; self.wa2.len()],
            vec![0.0; self.ba2.len()],
        );
        for s in samples {
            let (l, g1, gb1, g2, gb2) = self.acc_loss_and_grads(s);
            total += l;
            for (a, b) in aw1.iter_mut().zip(&g1) { *a += *b; }
            for (a, b) in ab1.iter_mut().zip(&gb1) { *a += *b; }
            for (a, b) in aw2.iter_mut().zip(&g2) { *a += *b; }
            for (a, b) in ab2.iter_mut().zip(&gb2) { *a += *b; }
        }
        let inv_n = 1.0 / (samples.len() as f64);
        let apply = |w: &mut [f64], g: &[f64], wd: f64| {
            for (wi, &gi) in w.iter_mut().zip(g) {
                *wi = *wi * (1.0 - lr * wd) - lr * (gi * inv_n).clamp(-3.0, 3.0);
            }
        };
        apply(&mut self.wa1, &aw1, weight_decay);
        apply(&mut self.ba1, &ab1, 0.0);
        apply(&mut self.wa2, &aw2, weight_decay);
        apply(&mut self.ba2, &ab2, 0.0);
        self.model_version = self.model_version.saturating_add(1);
        total * inv_n
    }
}

pub fn bootstrap_mood_acc_datasets() -> (Vec<InertiaTrainSample>, Vec<AccTrainSample>) {
    let inertia = vec![
        // 1. 被熟人突然凶/高摩擦冲击 → 衰减慢(余震久)、冲击增益高、hurt 大幅拉高
        InertiaTrainSample {
            x: build_inertia_features(1.0, -0.75, 0.85, 0.82, 0.05, 0.05, 0.1, 0.65, 0.55, 0.0, 0.1, false),
            target: [0.15, 0.82, 0.90, 0.35],
        },
        // 2. 刚被惹到 1 分钟后对方假装无事寒暄 → 委屈余震衰减仍慢（不秒原谅！）
        InertiaTrainSample {
            x: build_inertia_features(1.0, 0.10, 0.05, 0.80, 0.68, 0.15, -0.45, 0.60, 0.45, 0.05, 0.1, false),
            target: [0.18, 0.25, 0.10, 0.12],
        },
        // 3. 对方真诚温和道歉/安抚 → 衰减显著加快，温和回暖
        InertiaTrainSample {
            x: build_inertia_features(3.0, 0.65, 0.0, 0.82, 0.55, 0.10, -0.30, 0.65, 0.45, 0.90, 0.05, false),
            target: [0.82, 0.65, 0.04, 0.05],
        },
        // 4. 开心默契日常聊天 → 中等衰减（留有余温）、低委屈/尴尬
        InertiaTrainSample {
            x: build_inertia_features(2.0, 0.70, 0.0, 0.85, 0.0, 0.0, 0.35, 0.80, 0.60, 0.30, 0.05, false),
            target: [0.35, 0.60, 0.03, 0.04],
        },
        // 5. 深夜低精力被冷漠敷衍 → 偏敏感、衰减较慢
        InertiaTrainSample {
            x: build_inertia_features(2.0, -0.40, 0.55, 0.75, 0.20, 0.20, -0.15, 0.20, 0.30, 0.0, 0.45, false),
            target: [0.22, 0.72, 0.68, 0.48],
        },
        // 6. 隔了很久（3 小时）自然释怀 → 衰减快、几乎无新委屈
        InertiaTrainSample {
            x: build_inertia_features(180.0, 0.25, 0.0, 0.75, 0.40, 0.15, -0.20, 0.70, 0.45, 0.20, 0.05, false),
            target: [0.85, 0.50, 0.04, 0.04],
        },
        // 7. 大群轻微冷场/尴尬 → awkward 略升，但不过度受伤
        InertiaTrainSample {
            x: build_inertia_features(2.0, -0.15, 0.25, 0.50, 0.05, 0.25, 0.0, 0.65, 0.45, 0.0, 0.15, true),
            target: [0.55, 0.35, 0.15, 0.65],
        },
    ];

    let acc = vec![
        // 1. 正常贴切回复：高对齐、高自然度、无情绪反差 → 无冲突、无找补
        AccTrainSample {
            x: build_acc_conflict_features(18, 20, 0.05, 0.10, 0.05, 0.05, 0.88, 0.85, 0.75, false),
            target: [0.05, 0.03],
        },
        // 2. 严重错位：对方在嘴硬掩饰低落，自己却回了一长段高情绪答非所问 → 强冲突 + 找补冲动
        AccTrainSample {
            x: build_acc_conflict_features(68, 6, 0.85, 0.82, 0.10, 0.20, 0.45, 0.18, 0.70, false),
            target: [0.92, 0.88],
        },
        // 3. 语义明显答非所问 + 自然度偏低 → 高冲突 + 高找补
        AccTrainSample {
            x: build_acc_conflict_features(42, 24, 0.55, 0.35, 0.15, 0.35, 0.32, 0.12, 0.55, false),
            target: [0.88, 0.82],
        },
        // 4. 委屈状态下发了一句偏冷但贴题的短句 → 冲突低（真实表达，无需找补）
        AccTrainSample {
            x: build_acc_conflict_features(9, 14, 0.18, 0.15, 0.60, 0.10, 0.80, 0.75, 0.55, false),
            target: [0.14, 0.08],
        },
        // 5. 群聊正常接话 → 低冲突、不刷屏找补
        AccTrainSample {
            x: build_acc_conflict_features(15, 18, 0.10, 0.10, 0.05, 0.10, 0.82, 0.76, 0.70, true),
            target: [0.08, 0.04],
        },
        // 6. 略微冷场小偏差（中冲突、低找补，避免过度刷屏）
        AccTrainSample {
            x: build_acc_conflict_features(32, 10, 0.42, 0.40, 0.10, 0.30, 0.62, 0.42, 0.45, false),
            target: [0.48, 0.24],
        },
    ];
    (inertia, acc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mood_inertia_acc_analytical_gradients_match_finite_differences() {
        let net = NeuralMoodInertiaAccNet::init_seeded(1228);
        assert_eq!(net.param_count(), MOOD_INERTIA_ACC_PARAM_COUNT);
        let (idata, adata) = bootstrap_mood_acc_datasets();
        let eps = 1e-5;

        let (_, gwi1, _, gwi2, _) = net.inertia_loss_and_grads(&idata[0]);
        for idx in [0usize, 37, gwi1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.wi1[idx] += eps;
            m.wi1[idx] -= eps;
            let num = (p.inertia_loss_and_grads(&idata[0]).0
                - m.inertia_loss_and_grads(&idata[0]).0)
                / (2.0 * eps);
            assert!((gwi1[idx] - num).abs() < 1e-5, "wi1[{idx}]");
        }
        for idx in [0usize, 15, gwi2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.wi2[idx] += eps;
            m.wi2[idx] -= eps;
            let num = (p.inertia_loss_and_grads(&idata[0]).0
                - m.inertia_loss_and_grads(&idata[0]).0)
                / (2.0 * eps);
            assert!((gwi2[idx] - num).abs() < 1e-5, "wi2[{idx}]");
        }

        let (_, gwa1, _, gwa2, _) = net.acc_loss_and_grads(&adata[1]);
        for idx in [0usize, 29, gwa1.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.wa1[idx] += eps;
            m.wa1[idx] -= eps;
            let num =
                (p.acc_loss_and_grads(&adata[1]).0 - m.acc_loss_and_grads(&adata[1]).0) / (2.0 * eps);
            assert!((gwa1[idx] - num).abs() < 1e-5, "wa1[{idx}]");
        }
        for idx in [0usize, 7, gwa2.len() - 1] {
            let (mut p, mut m) = (net.clone(), net.clone());
            p.wa2[idx] += eps;
            m.wa2[idx] -= eps;
            let num =
                (p.acc_loss_and_grads(&adata[1]).0 - m.acc_loss_and_grads(&adata[1]).0) / (2.0 * eps);
            assert!((gwa2[idx] - num).abs() < 1e-5, "wa2[{idx}]");
        }
    }

    #[test]
    fn mood_inertia_persists_after_hurt_and_acc_detects_misaligned_reply() {
        let mut net = NeuralMoodInertiaAccNet::bootstrapped(2026_1228);
        let t0 = 1_700_000_000_000i64;
        // 1. 受到高摩擦伤害冲击
        let s1 = net.step_room_inertia("room:a", t0, -0.75, 0.85, 0.82, 0.65, 0.55, 0.0, 0.1, false);
        assert!(s1.hurt_residue > 0.55, "s1={s1:?}");
        // 2. 1 分钟后对方随口闲聊：情绪余震依然保持明显（绝不一秒变脸）
        let s2 = net.step_room_inertia(
            "room:a",
            t0 + 60_000,
            0.10,
            0.0,
            0.82,
            0.65,
            0.45,
            0.0,
            0.1,
            false,
        );
        assert!(s2.hurt_residue > 0.42, "hurt should linger across turns: s2={s2:?}");
        // 3. 隔离验证：room:b 完全不受影响
        assert!(!net.room_inertia.contains_key("room:b"));

        // 4. ACC 发后冲突检测：贴题自然 vs 严重错位
        let ok_audit = net.audit_post_send("room:b", 18, 20, 0.05, 0.10, 0.88, 0.85, 0.75, false);
        let bad_audit = net.audit_post_send("room:b", 68, 6, 0.85, 0.82, 0.45, 0.18, 0.70, false);
        assert!(ok_audit.conflict_prob < 0.25 && ok_audit.repair_impulse_prob < 0.20);
        assert!(bad_audit.conflict_prob > 0.70 && bad_audit.repair_impulse_prob > 0.65);
    }
}
