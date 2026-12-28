// SPDX-License-Identifier: GPL-3.0-only
//! INTACT-JEPA 纯 Rust 潜空间世界模型（参考 `arXiv:2607.26056` *INTACT: Isomorphic Intent-to-Action Learning for Search-Free World Models*）。
//!
//! 核心思想：把“逆问题”直接写进 JEPA 联合训练，彻底去掉部署期的 CEM 在线搜索税：
//! - **潜空间编码器 $E_\psi(o_t) \to z_t \in \mathbb{R}^{16}$**（配合 EMA 目标编码器 $\bar{E}_{\bar{\psi}}$ 产止梯度目标 $z_{t+1}$）；
//! - **前向 JEPA 潜空间预测器 $P_\phi(z_t, a_t) \to \hat{z}_{t+1}$**：在抽象潜空间预测动作后果，
//!   并以潜空间预测意外度 $\|z_{t+1} - \hat{z}_{t+1}\|_2^2 / d$ 实时驱动 OOD / 异常告警；
//! - **共享同构意图→动作算子 $I_\theta(z_t, z_{\text{target}}) \to \pi(a_t)$**：
//!   通过同构输入图 $[z_t \,\|\, z_{\text{target}} \,\|\, (z_{\text{target}} - z_t)]$ 对齐两种意图：
//!   - **训练期（物理意图）**：输入真实演化 $(z_t, z_{t+1})$，端到端学逆映射；
//!   - **推理期（目标意图，零搜索 Direct 模式）**：把 $z_{t+1}$ 直接替换为目标潜状态 $z_g$，微秒级直出动作分布；
//! - **VICReg 防坍缩正则**：显式约束潜空间逐维方差 $\ge \gamma$ 并惩罚非对角协方差，杜绝表征坍缩。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::RelationshipStore;

use super::action::ReactKind;
use super::habit::{
    AuditSampler, CalibratedRuleHabit, ConsequenceLevel, HABIT_ACTION_COUNT, HABIT_FEATURE_DIM,
    HabitAction, HabitFeatures, HabitOutput, HabitPolicy,
};
use super::peer_dm::{Cue, PeerTurn};
use super::scheduler::SpaceRuntimeState;
use super::self_state::GlobalSelfState;

pub const JEPA_SCHEMA_VERSION: u32 = 1;
pub const JEPA_LATENT_DIM: usize = 16;
pub const JEPA_ENC_HIDDEN: usize = 32;
pub const JEPA_PRED_IN: usize = JEPA_LATENT_DIM + HABIT_ACTION_COUNT; // 22
pub const JEPA_PRED_HIDDEN: usize = 32;
/// 同构意图输入图：`[z_t (16) || z_target (16) || (z_target - z_t) (16)] = 48`
pub const JEPA_INTENT_IN: usize = JEPA_LATENT_DIM * 3; // 48
pub const JEPA_INTENT_HIDDEN: usize = 32;
const LN_EPS: f64 = 1e-5;

/// 1,104 (Encoder) + 1,264 (Forward Predictor) + 1,766 (Shared Inverse Operator) = 4,134 参数
pub const JEPA_PARAM_COUNT: usize = (JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM
    + JEPA_ENC_HIDDEN
    + JEPA_LATENT_DIM * JEPA_ENC_HIDDEN
    + JEPA_LATENT_DIM
    + 2 * JEPA_LATENT_DIM)
    + (JEPA_PRED_HIDDEN * JEPA_PRED_IN
        + JEPA_PRED_HIDDEN
        + JEPA_LATENT_DIM * JEPA_PRED_HIDDEN
        + JEPA_LATENT_DIM)
    + (JEPA_INTENT_HIDDEN * JEPA_INTENT_IN
        + JEPA_INTENT_HIDDEN
        + HABIT_ACTION_COUNT * JEPA_INTENT_HIDDEN
        + HABIT_ACTION_COUNT);

/// 维度相同不代表列语义相同。旧版文件不含任务标记，只能从原本的本地权重路径兼容加载。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationSchema {
    #[default]
    Legacy,
    HostV1,
    SocialV2,
    OpenV1,
}

impl ObservationSchema {
    fn goal(self) -> Option<[f32; HABIT_FEATURE_DIM]> {
        match self {
            Self::HostV1 => Some(jarvis_healthy_goal_obs()),
            Self::SocialV2 => Some(social_warm_goal_obs()),
            Self::OpenV1 | Self::Legacy => None,
        }
    }
}

/// 一条脱敏世界演化转移 `(o_t, a_t, o_{t+1})`，供 INTACT-JEPA 物理意图自监督训练。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorldTransition {
    pub schema: ObservationSchema,
    /// 仅用于盲测评分，和执行动作、后态严格分开。未标注的真实转移不参与策略准确率计算。
    pub expected_action: Option<HabitAction>,
    pub outcome_success: Option<bool>,
    pub at_ms: i64,
    pub obs_t: [f32; HABIT_FEATURE_DIM],
    pub action: HabitAction,
    pub obs_next: [f32; HABIT_FEATURE_DIM],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntactJepaWeights {
    #[serde(default)]
    pub observation_schema: ObservationSchema,
    pub schema_version: u32,
    pub model_version: u64,
    pub obs_mean: [f64; HABIT_FEATURE_DIM],
    pub obs_std: [f64; HABIT_FEATURE_DIM],
    pub normal_surprise_p90: f64,
    // Online Encoder E_psi
    pub e_w1: Vec<f64>,
    pub e_b1: Vec<f64>,
    pub e_w2: Vec<f64>,
    pub e_b2: Vec<f64>,
    pub e_ln_g: Vec<f64>,
    pub e_ln_b: Vec<f64>,
    // Forward JEPA Predictor P_phi(z_t, a_t) -> z_{t+1}
    pub p_w1: Vec<f64>,
    pub p_b1: Vec<f64>,
    pub p_w2: Vec<f64>,
    pub p_b2: Vec<f64>,
    // Shared INTACT Isomorphic Inverse Operator I_theta(z_t, z_target) -> action logits
    pub i_w1: Vec<f64>,
    pub i_b1: Vec<f64>,
    pub i_w2: Vec<f64>,
    pub i_b2: Vec<f64>,
    pub checksum: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JepaError {
    InvalidTransitions,
    UnsupportedSchema { found: u32, expected: u32 },
    InvalidDimensions,
    NonFiniteValue,
    ChecksumMismatch { expected: u64, found: u64 },
}

impl std::fmt::Display for JepaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSchema { found, expected } => {
                write!(f, "不支持的 INTACT-JEPA schema {found}（期望 {expected}）")
            }
            Self::InvalidTransitions => write!(f, "JEPA 训练数据不足、任务或特征版本不一致"),
            Self::InvalidDimensions => write!(f, "INTACT-JEPA 权重维度不匹配"),
            Self::NonFiniteValue => write!(f, "INTACT-JEPA 含 NaN/Inf 非法数值"),
            Self::ChecksumMismatch { expected, found } => {
                write!(
                    f,
                    "INTACT-JEPA 校验和不匹配（期望 {expected:#x}，实际 {found:#x}）"
                )
            }
        }
    }
}

impl std::error::Error for JepaError {}

impl IntactJepaWeights {
    pub fn param_count(&self) -> usize {
        self.all_param_slices().iter().map(|s| s.len()).sum()
    }

    fn all_param_slices(&self) -> [&[f64]; 14] {
        [
            &self.e_w1,
            &self.e_b1,
            &self.e_w2,
            &self.e_b2,
            &self.e_ln_g,
            &self.e_ln_b,
            &self.p_w1,
            &self.p_b1,
            &self.p_w2,
            &self.p_b2,
            &self.i_w1,
            &self.i_b1,
            &self.i_w2,
            &self.i_b2,
        ]
    }

    pub fn compute_checksum(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(&self.schema_version.to_le_bytes());
        match self.observation_schema {
            ObservationSchema::Legacy => {}
            ObservationSchema::HostV1 => feed(b"host:v1"),
            ObservationSchema::SocialV2 => feed(b"social:v2"),
            ObservationSchema::OpenV1 => feed(b"open:v1"),
        }
        feed(&self.model_version.to_le_bytes());
        feed(&self.normal_surprise_p90.to_bits().to_le_bytes());
        for &v in &self.obs_mean {
            feed(&v.to_bits().to_le_bytes());
        }
        for &v in &self.obs_std {
            feed(&v.to_bits().to_le_bytes());
        }
        for slice in self.all_param_slices() {
            for &v in slice {
                feed(&v.to_bits().to_le_bytes());
            }
        }
        h
    }

    pub fn seal_checksum(&mut self) {
        self.checksum = self.compute_checksum();
    }

    pub fn validate(&self) -> Result<(), JepaError> {
        if self.schema_version != JEPA_SCHEMA_VERSION {
            return Err(JepaError::UnsupportedSchema {
                found: self.schema_version,
                expected: JEPA_SCHEMA_VERSION,
            });
        }
        let dims_ok = self.e_w1.len() == JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM
            && self.e_b1.len() == JEPA_ENC_HIDDEN
            && self.e_w2.len() == JEPA_LATENT_DIM * JEPA_ENC_HIDDEN
            && self.e_b2.len() == JEPA_LATENT_DIM
            && self.e_ln_g.len() == JEPA_LATENT_DIM
            && self.e_ln_b.len() == JEPA_LATENT_DIM
            && self.p_w1.len() == JEPA_PRED_HIDDEN * JEPA_PRED_IN
            && self.p_b1.len() == JEPA_PRED_HIDDEN
            && self.p_w2.len() == JEPA_LATENT_DIM * JEPA_PRED_HIDDEN
            && self.p_b2.len() == JEPA_LATENT_DIM
            && self.i_w1.len() == JEPA_INTENT_HIDDEN * JEPA_INTENT_IN
            && self.i_b1.len() == JEPA_INTENT_HIDDEN
            && self.i_w2.len() == HABIT_ACTION_COUNT * JEPA_INTENT_HIDDEN
            && self.i_b2.len() == HABIT_ACTION_COUNT;
        if !dims_ok {
            return Err(JepaError::InvalidDimensions);
        }
        let stats_ok = self.normal_surprise_p90.is_finite()
            && self.normal_surprise_p90 > 0.0
            && self.obs_mean.iter().all(|v| v.is_finite())
            && self.obs_std.iter().all(|v| v.is_finite() && *v > 0.0);
        let weights_ok = self
            .all_param_slices()
            .iter()
            .all(|s| s.iter().all(|v| v.is_finite()));
        if !stats_ok || !weights_ok {
            return Err(JepaError::NonFiniteValue);
        }
        let expected = self.compute_checksum();
        if self.checksum != expected {
            return Err(JepaError::ChecksumMismatch {
                expected,
                found: self.checksum,
            });
        }
        Ok(())
    }
}

/// 纯 Rust 零搜索 INTACT-JEPA 世界模型。
#[derive(Clone, Debug)]
pub struct IntactJepaModel {
    weights: IntactJepaWeights,
}

impl IntactJepaModel {
    pub fn from_weights(weights: IntactJepaWeights) -> Result<Self, JepaError> {
        weights.validate()?;
        Ok(Self { weights })
    }

    pub fn weights(&self) -> &IntactJepaWeights {
        &self.weights
    }

    pub fn param_count(&self) -> usize {
        self.weights.param_count()
    }

    fn standardize(&self, obs: &[f32; HABIT_FEATURE_DIM]) -> Option<[f64; HABIT_FEATURE_DIM]> {
        let mut x = [0.0f64; HABIT_FEATURE_DIM];
        for (j, out) in x.iter_mut().enumerate() {
            let raw = f64::from(obs[j]);
            if !raw.is_finite() {
                return None;
            }
            *out = ((raw - self.weights.obs_mean[j]) / self.weights.obs_std[j]).clamp(-8.0, 8.0);
        }
        Some(x)
    }

    /// 编码观测向量 $o_t \mapsto z_t \in \mathbb{R}^{16}$。
    pub fn encode(&self, obs: &[f32; HABIT_FEATURE_DIM]) -> Option<[f64; JEPA_LATENT_DIM]> {
        let x = self.standardize(obs)?;
        Some(encode_forward(&self.weights, &x).z)
    }

    /// 前向 JEPA 预测器：$P_\phi(z_t, a_t) \to \hat{z}_{t+1}$。
    pub fn predict_next_latent(
        &self,
        z_t: &[f64; JEPA_LATENT_DIM],
        action: HabitAction,
    ) -> [f64; JEPA_LATENT_DIM] {
        predict_forward(&self.weights, z_t, action).z_pred
    }

    /// 计算潜空间预测意外度：$\|z_{\text{actual}} - P_\phi(z_t, a_t)\|_2^2 / d$。
    pub fn prediction_surprise(
        &self,
        z_t: &[f64; JEPA_LATENT_DIM],
        action: HabitAction,
        z_next_actual: &[f64; JEPA_LATENT_DIM],
    ) -> f64 {
        let pred = self.predict_next_latent(z_t, action);
        let mut mse = 0.0;
        for (p, a) in pred.iter().zip(z_next_actual) {
            let d = p - a;
            mse += d * d;
        }
        mse / (JEPA_LATENT_DIM as f64)
    }

    /// **零搜索 Direct 模式（INTACT 核心）**：用同一个共享同构算子 $I_\theta(z_t, z_{\text{target}})$
    /// 直接从当前潜状态与目标潜状态输出 6 维动作分布（无需 CEM 在线搜索）。
    pub fn direct_intent_to_action(
        &self,
        z_t: &[f64; JEPA_LATENT_DIM],
        z_target: &[f64; JEPA_LATENT_DIM],
    ) -> [f64; HABIT_ACTION_COUNT] {
        intent_forward(&self.weights, z_t, z_target).logits
    }

    /// 将潜空间意外度映射为熟悉度（`0.0..=1.0`）：意外度远高于正常 p90 时迅速下降触发 Layer 2。
    pub fn familiarity_from_surprise(&self, surprise: f64) -> f64 {
        let ratio = (surprise / self.weights.normal_surprise_p90.max(1e-4)).max(0.0);
        let excess = (ratio - 1.0).max(0.0);
        (-0.85 * excess).exp().clamp(0.0, 1.0)
    }

    /// **社交动力学反事实预演**：
    /// 在潜空间分别模拟此刻选择「沉默」「轻表情」「开口插话」后的下一群聊状态 $\hat{z}_{t+1}$，
    /// 对比它们离「融洽顺接态 $z_{\text{warm}}$」和「冷场嫌吵态 $z_{\text{awkward}}$」的距离，
    /// 直接算出开口净收益 `speak_net_gain`（< 0 表示插嘴反而更容易打断/冷场，建议闭嘴）。
    pub fn evaluate_social_counterfactual(
        &self,
        obs: &[f32; HABIT_FEATURE_DIM],
        z_warm_goal: &[f64; JEPA_LATENT_DIM],
        z_awkward_risk: &[f64; JEPA_LATENT_DIM],
    ) -> Option<SocialCounterfactual> {
        let z_t = self.encode(obs)?;
        let score_action = |act: HabitAction| -> f64 {
            let z_pred = self.predict_next_latent(&z_t, act);
            let dist_warm = mse_16(&z_pred, z_warm_goal);
            let dist_awkward = mse_16(&z_pred, z_awkward_risk);
            // 越贴近融洽目标且越远离冷场/嫌吵态，得分越高
            dist_awkward - dist_warm
        };
        let silent_score = score_action(HabitAction::Silent);
        let react_score = score_action(HabitAction::React);
        let speak_score = score_action(HabitAction::NeedSpeakOrUnderstand);
        let speak_net_gain = speak_score - silent_score;

        let preferred = if speak_score >= silent_score && speak_score >= react_score {
            HabitAction::NeedSpeakOrUnderstand
        } else if react_score >= silent_score {
            HabitAction::React
        } else {
            HabitAction::Silent
        };

        Some(SocialCounterfactual {
            silent_score,
            react_score,
            speak_score,
            speak_net_gain,
            preferred,
        })
    }
}

/// 社交动力学反事实预演结果（用于实时解释「为何此时选择闭嘴/发表情/接话」）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SocialCounterfactual {
    pub silent_score: f64,
    pub react_score: f64,
    pub speak_score: f64,
    pub speak_net_gain: f64,
    pub preferred: HabitAction,
}

/// 将 INTACT-JEPA 世界模型直接接入 Layer 1 `HabitPolicy`（支持服务器稳态与多人群聊社交动力学双模式）。
#[derive(Clone, Debug)]
pub struct IntactJepaHabitPolicy {
    pub model: IntactJepaModel,
    pub goal_latent: [f64; JEPA_LATENT_DIM],
    pub awkward_latent: Option<[f64; JEPA_LATENT_DIM]>,
    pub affinity_cues: Vec<String>,
}

impl IntactJepaHabitPolicy {
    pub fn new(
        model: IntactJepaModel,
        goal_obs: &[f32; HABIT_FEATURE_DIM],
    ) -> Result<Self, JepaError> {
        let goal_latent = model.encode(goal_obs).ok_or(JepaError::NonFiniteValue)?;
        Ok(Self {
            model,
            goal_latent,
            awkward_latent: None,
            affinity_cues: CalibratedRuleHabit::default().affinity_cues,
        })
    }

    /// 社交动力学模式：同时注入「融洽接茬目标态」与「冷场嫌吵危险态」，启用前向反事实预演。
    pub fn new_social(model: IntactJepaModel) -> Result<Self, JepaError> {
        if !matches!(
            model.weights().observation_schema,
            ObservationSchema::Legacy | ObservationSchema::SocialV2
        ) {
            return Err(JepaError::InvalidTransitions);
        }
        let goal_latent = model
            .encode(&social_warm_goal_obs())
            .ok_or(JepaError::NonFiniteValue)?;
        let awkward_latent = model
            .encode(&social_awkward_risk_obs())
            .ok_or(JepaError::NonFiniteValue)?;
        Ok(Self {
            model,
            goal_latent,
            awkward_latent: Some(awkward_latent),
            affinity_cues: CalibratedRuleHabit::default().affinity_cues,
        })
    }
}

impl HabitPolicy for IntactJepaHabitPolicy {
    fn affinity_cues(&self) -> &[String] {
        &self.affinity_cues
    }

    fn evaluate(
        &self,
        f: &HabitFeatures,
        space_state: &SpaceRuntimeState,
        _self_state: &GlobalSelfState,
        _relationships: &RelationshipStore,
        _now_ms: i64,
    ) -> HabitOutput {
        if f.unread_count == 0 {
            return HabitOutput::from_logits(
                [5.0, -2.0, -3.0, -3.0, -4.0, -3.0],
                1.0,
                Some(ConsequenceLevel::None),
                "INTACT-JEPA：无未读观测，保持沉默",
            );
        }
        let familiarity = f.estimate_familiarity();
        let cue = PeerTurn::read(space_state).and_then(|turn| turn.cue(f));

        // 群聊与私聊通用：尾句明显没说完（碎句/停顿），先等几秒不抢话。
        if f.latest_looks_dangling || matches!(cue, Some(Cue::Listen)) {
            let mut out = HabitOutput::from_logits(
                [-1.5, 4.6, -3.0, -2.5, -4.0, -1.8],
                familiarity,
                Some(ConsequenceLevel::None),
                "对方话还没说完（碎句连发），先等几秒",
            );
            out.wait_ms = 8_000;
            return out;
        }

        match cue {
            Some(Cue::Engage(reason)) => {
                return HabitOutput::from_logits(
                    [-2., -3., -4., -3., -4., 5.],
                    familiarity,
                    None,
                    reason,
                );
            }
            Some(Cue::Quiet(reason)) => {
                return HabitOutput::from_logits(
                    [5., -2., -4., -3., -4., -3.],
                    familiarity,
                    None,
                    reason,
                );
            }
            _ => {}
        }

        // 多人群聊强社交空气抑制：双人互聊/已被抢答/刚被冷落/纯水群词 → 毫秒级果断闭嘴，不浪费 LLM。
        if f.space_is_group {
            if f.crowd.dyadic_crosstalk {
                return HabitOutput::from_logits(
                    [5.0, -2.0, -3.0, -3.0, -4.0, -3.0],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    format!("读空气闭嘴：{}", f.crowd.focus_thread_summary),
                );
            }
            if f.crowd.latest_question_already_answered {
                return HabitOutput::from_logits(
                    [4.8, -2.0, -2.5, -3.0, -4.0, -2.8],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    format!("问题已由群友答完，不抢答：{}", f.crowd.focus_thread_summary),
                );
            }
            if f.crowd.self_recently_ignored {
                return HabitOutput::from_logits(
                    [4.9, -2.0, -3.0, -3.0, -4.0, -3.0],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "刚说话没人接茬，主动降温闭嘴",
                );
            }
            if f.crowd.address_class == super::social_crowd::CrowdAddressClass::ThirdPartyMention {
                return HabitOutput::from_logits(
                    [4.7, -1.8, -2.5, -3.0, -4.0, -2.8],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "群友只是第三人称转述提及，并未直呼自己，不误插话",
                );
            }
            if f.crowd.speaking_share_throttled {
                return HabitOutput::from_logits(
                    [4.5, -1.5, -2.2, -3.0, -4.0, -2.6],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "近期群内发言份额已超公平阈值，主动收声留白",
                );
            }
            if f.window_all_low_value_filler {
                return HabitOutput::from_logits(
                    [4.8, -2.0, -2.5, -3.0, -4.0, -2.8],
                    familiarity,
                    Some(ConsequenceLevel::None),
                    "全是水群附和短句，默默围观不插嘴",
                );
            }
        }

        // 语境不支持表情时，不能拿模型概率来补足证据。问句的处理与 49/50 人无关。
        if f.window_has_question
            || f.dense_vector[8] < 0. && (!f.space_is_group || f.recent_self_exchange)
        {
            return HabitOutput::from_logits(
                [-2., -3., -4., -3., -4., 5.],
                familiarity,
                None,
                "问句或正在进行的求助需要理解",
            );
        }
        if f.dense_vector[8] < 0. {
            return HabitOutput::from_logits(
                [5., -2., -4., -3., -4., -3.],
                familiarity,
                None,
                "没有指向自己的倾诉，避免打断",
            );
        }
        let Some(z_t) = self.model.encode(&f.dense_vector) else {
            return HabitOutput::from_logits(
                [0.0; HABIT_ACTION_COUNT],
                0.0,
                Some(ConsequenceLevel::Medium),
                "INTACT-JEPA 编码异常，fail-closed 升级深思",
            );
        };
        let mut logits = self.model.direct_intent_to_action(&z_t, &self.goal_latent);
        let mut cf_note = String::new();
        if let Some(z_awk) = &self.awkward_latent
            && let Some(cf) =
                self.model
                    .evaluate_social_counterfactual(&f.dense_vector, &self.goal_latent, z_awk)
        {
            cf_note = format!(
                "｜反事实预演 开口净收益={:+.2}（建议={:?}）",
                cf.speak_net_gain, cf.preferred
            );
            // 若前向世界模型预测“此时插嘴反而比闭嘴更靠近冷场/嫌吵态”，显式抑制开口。
            if f.space_is_group && cf.speak_net_gain < -0.10 {
                logits[HabitAction::Silent.index()] += 3.2;
                logits[HabitAction::NeedSpeakOrUnderstand.index()] -= 2.6;
            }
        }
        if self.awkward_latent.is_some() {
            // 社交动作必须有完整载荷。未说完的等待已在上游执行，未给出查询或工具参数时禁止空动作。
            for action in [
                HabitAction::WaitMore,
                HabitAction::RecallMemory,
                HabitAction::DomainTool,
            ] {
                logits[action.index()] = f64::NEG_INFINITY;
            }
            if !f.window_has_reactable_cheer {
                logits[HabitAction::React.index()] = f64::NEG_INFINITY;
            } else if f.energy >= 0.35 {
                // 兼容历史权重。明确庆祝仍要通过拥挤、限频、可信度及发送边界。
                logits = [-1.5, -3., 4.6, -3., -4., -1.5];
            }
        }
        let mut out = HabitOutput::from_logits(
            logits,
            familiarity,
            None,
            format!(
                "INTACT-JEPA v{} 零搜索推理（熟悉度={familiarity:.2}{cf_note}）",
                self.model.weights().model_version
            ),
        );
        let (top, _) = out.top_action();
        if top == HabitAction::WaitMore {
            out.wait_ms = 8_000;
        }
        if top == HabitAction::React && f.window_has_reactable_cheer {
            out.react_detail = Some((ReactKind::Sticker, "👏 开心鼓掌".into()));
            out.cue_tag = Some("cheer".into());
        }
        out
    }
}

// ============================================================================
// 训练器与评估报告（JEPA 前向 + 物理意图逆映射 + VICReg 防坍缩 + EMA 目标编码器）
// ============================================================================

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntactJepaTrainConfig {
    pub seed: u64,
    pub model_version: u64,
    pub epochs: usize,
    pub batch_size: usize,
    pub learning_rate: f64,
    pub weight_decay: f64,
    pub lambda_pred: f64,
    pub lambda_inv: f64,
    pub lambda_var: f64,
    pub lambda_cov: f64,
    pub ema_tau: f64,
}

impl Default for IntactJepaTrainConfig {
    fn default() -> Self {
        Self {
            seed: 2026_1218,
            model_version: 1,
            epochs: 120,
            batch_size: 32,
            learning_rate: 0.012,
            weight_decay: 1e-4,
            lambda_pred: 1.5,
            lambda_inv: 1.2,
            lambda_var: 1.0,
            lambda_cov: 0.15,
            ema_tau: 0.92,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntactJepaReport {
    #[serde(default)]
    pub observation_schema: ObservationSchema,
    #[serde(default)]
    pub goal_checks: usize,
    #[serde(default)]
    pub outcome_checks: usize,
    #[serde(default)]
    pub observed_success_rate: Option<f64>,
    #[serde(default)]
    pub avoided_bad_actions: usize,
    #[serde(default)]
    pub negative_examples: usize,
    #[serde(default)]
    pub candidate_only: bool,
    pub architecture: String,
    pub param_count: usize,
    pub train_transitions: usize,
    pub val_transitions: usize,
    pub val_forward_mse: f64,
    pub val_direct_intent_accuracy: f64,
    pub val_goal_direct_accuracy: Option<f64>,
    pub latent_min_std: f64,
    pub latent_mean_std: f64,
    pub normal_surprise_mean: f64,
    pub anomaly_surprise_mean: f64,
    pub surprise_separation_ratio: f64,
    pub direct_inference_p99_us: u64,
    pub weights_checksum: u64,
}

pub struct IntactJepaTrainer;

impl IntactJepaTrainer {
    pub fn train(
        transitions: &[WorldTransition],
        cfg: &IntactJepaTrainConfig,
    ) -> Result<(IntactJepaModel, IntactJepaReport), JepaError> {
        let schema = transitions
            .first()
            .ok_or(JepaError::InvalidTransitions)?
            .schema;
        if transitions.len() < 2
            || schema == ObservationSchema::Legacy
            || transitions.iter().any(|t| t.schema != schema)
        {
            return Err(JepaError::InvalidTransitions);
        }
        if transitions
            .iter()
            .any(|t| !t.obs_t.iter().chain(&t.obs_next).all(|v| v.is_finite()))
        {
            return Err(JepaError::NonFiniteValue);
        }
        let mut ordered: Vec<&WorldTransition> = transitions.iter().collect();
        ordered.sort_by_key(|t| t.at_ms);
        let n = ordered.len().max(2);
        let split = ((n as f64) * 0.75).floor() as usize;
        let split = split.clamp(1, n - 1);
        let (train_raw, val_raw) = ordered.split_at(split);

        let (obs_mean, obs_std) = fit_obs_stats(train_raw);
        let std_obs = |obs: &[f32; HABIT_FEATURE_DIM]| -> [f64; HABIT_FEATURE_DIM] {
            let mut x = [0.0; HABIT_FEATURE_DIM];
            for j in 0..HABIT_FEATURE_DIM {
                x[j] = ((f64::from(obs[j]) - obs_mean[j]) / obs_std[j]).clamp(-8.0, 8.0);
            }
            x
        };
        let train_std: Vec<(
            [f64; HABIT_FEATURE_DIM],
            HabitAction,
            [f64; HABIT_FEATURE_DIM],
        )> = train_raw
            .iter()
            .map(|t| (std_obs(&t.obs_t), t.action, std_obs(&t.obs_next)))
            .collect();
        let val_std: Vec<(
            [f64; HABIT_FEATURE_DIM],
            HabitAction,
            [f64; HABIT_FEATURE_DIM],
        )> = val_raw
            .iter()
            .map(|t| (std_obs(&t.obs_t), t.action, std_obs(&t.obs_next)))
            .collect();

        let mut sampler = AuditSampler::new(cfg.seed);
        let mut w = init_jepa_weights(cfg.model_version, obs_mean, obs_std, &mut sampler);
        w.observation_schema = schema;
        let mut target_enc = TargetEncoder::from_weights(&w);

        let mut opts = [
            Adam::zeros(w.e_w1.len()),
            Adam::zeros(w.e_b1.len()),
            Adam::zeros(w.e_w2.len()),
            Adam::zeros(w.e_b2.len()),
            Adam::zeros(w.e_ln_g.len()),
            Adam::zeros(w.e_ln_b.len()),
            Adam::zeros(w.p_w1.len()),
            Adam::zeros(w.p_b1.len()),
            Adam::zeros(w.p_w2.len()),
            Adam::zeros(w.p_b2.len()),
            Adam::zeros(w.i_w1.len()),
            Adam::zeros(w.i_b1.len()),
            Adam::zeros(w.i_w2.len()),
            Adam::zeros(w.i_b2.len()),
        ];

        let batch_size = cfg.batch_size.max(4);
        let mut indices: Vec<usize> = (0..train_std.len()).collect();
        let mut step_idx = 0usize;

        for epoch in 0..cfg.epochs {
            let progress = (epoch as f64) / (cfg.epochs.max(1) as f64);
            let lr = cfg.learning_rate
                * (0.05 + 0.95 * 0.5 * (1.0 + (std::f64::consts::PI * progress).cos()));
            for i in (1..indices.len()).rev() {
                let j = (sampler.next_unit_f64() * ((i + 1) as f64)) as usize;
                indices.swap(i, j.min(i));
            }
            for chunk in indices.chunks(batch_size) {
                if chunk.len() < 2 {
                    continue;
                }
                step_idx += 1;
                let batch: Vec<_> = chunk.iter().map(|&idx| train_std[idx]).collect();
                let mut grads = JepaGrads::zeros();
                batch_backward(&w, &target_enc, &batch, cfg, &mut grads);

                // Gradient clipping
                let mut norm_sq = 0.0;
                for slice in grads.all_mut() {
                    for gv in slice.iter() {
                        norm_sq += gv * gv;
                    }
                }
                let gnorm = norm_sq.sqrt();
                if gnorm > 5.0 {
                    let s = 5.0 / gnorm;
                    for slice in grads.all_mut() {
                        for gv in slice.iter_mut() {
                            *gv *= s;
                        }
                    }
                }

                let wd = cfg.weight_decay;
                opts[0].step(&mut w.e_w1, &grads.e_w1, lr, wd, step_idx);
                opts[1].step(&mut w.e_b1, &grads.e_b1, lr, 0.0, step_idx);
                opts[2].step(&mut w.e_w2, &grads.e_w2, lr, wd, step_idx);
                opts[3].step(&mut w.e_b2, &grads.e_b2, lr, 0.0, step_idx);
                opts[4].step(&mut w.e_ln_g, &grads.e_ln_g, lr, 0.0, step_idx);
                opts[5].step(&mut w.e_ln_b, &grads.e_ln_b, lr, 0.0, step_idx);
                opts[6].step(&mut w.p_w1, &grads.p_w1, lr, wd, step_idx);
                opts[7].step(&mut w.p_b1, &grads.p_b1, lr, 0.0, step_idx);
                opts[8].step(&mut w.p_w2, &grads.p_w2, lr, wd, step_idx);
                opts[9].step(&mut w.p_b2, &grads.p_b2, lr, 0.0, step_idx);
                opts[10].step(&mut w.i_w1, &grads.i_w1, lr, wd, step_idx);
                opts[11].step(&mut w.i_b1, &grads.i_b1, lr, 0.0, step_idx);
                opts[12].step(&mut w.i_w2, &grads.i_w2, lr, wd, step_idx);
                opts[13].step(&mut w.i_b2, &grads.i_b2, lr, 0.0, step_idx);

                target_enc.ema_update(&w, cfg.ema_tau);
            }
        }

        // 收尾阶段：锁定已对齐的编码器 E_psi 与逆算子 I_theta，仅精调前向世界预测器 P_phi 对齐最终潜空间，
        // 消除 EMA 滞后误差，使正常预测 MSE 极小而异常世界演化意外度清晰分离。
        let mut p_refine_opts = [
            Adam::zeros(w.p_w1.len()),
            Adam::zeros(w.p_b1.len()),
            Adam::zeros(w.p_w2.len()),
            Adam::zeros(w.p_b2.len()),
        ];
        let refine_epochs = 30usize;
        let mut refine_step = 0usize;
        for r_ep in 0..refine_epochs {
            let progress = (r_ep as f64) / (refine_epochs as f64);
            let lr = cfg.learning_rate
                * 0.6
                * (0.1 + 0.9 * 0.5 * (1.0 + (std::f64::consts::PI * progress).cos()));
            for chunk in indices.chunks(batch_size) {
                if chunk.is_empty() {
                    continue;
                }
                refine_step += 1;
                let mut g = JepaGrads::zeros();
                let inv_b = 1.0 / (chunk.len() as f64);
                let scale_pred = inv_b * (2.0 / (JEPA_LATENT_DIM as f64));
                for &idx in chunk {
                    let (xt, action, xn) = train_std[idx];
                    let z_t = encode_forward(&w, &xt).z;
                    let z_next = encode_forward(&w, &xn).z;
                    let pc = predict_forward(&w, &z_t, action);
                    let mut d_z_pred = [0.0f64; JEPA_LATENT_DIM];
                    for i in 0..JEPA_LATENT_DIM {
                        d_z_pred[i] = scale_pred * (pc.z_pred[i] - z_next[i]);
                        g.p_b2[i] += d_z_pred[i];
                    }
                    let mut d_p_act = [0.0f64; JEPA_PRED_HIDDEN];
                    for (i, &dz) in d_z_pred.iter().enumerate() {
                        let row = i * JEPA_PRED_HIDDEN;
                        for (j, da) in d_p_act.iter_mut().enumerate() {
                            g.p_w2[row + j] += dz * pc.act1[j];
                            *da += dz * w.p_w2[row + j];
                        }
                    }
                    for (j, &da) in d_p_act.iter().enumerate() {
                        let dp = da * dsilu(pc.pre1[j]);
                        g.p_b1[j] += dp;
                        let row = j * JEPA_PRED_IN;
                        for (k, &iv) in pc.inp.iter().enumerate() {
                            g.p_w1[row + k] += dp * iv;
                        }
                    }
                }
                p_refine_opts[0].step(&mut w.p_w1, &g.p_w1, lr, cfg.weight_decay, refine_step);
                p_refine_opts[1].step(&mut w.p_b1, &g.p_b1, lr, 0.0, refine_step);
                p_refine_opts[2].step(&mut w.p_w2, &g.p_w2, lr, cfg.weight_decay, refine_step);
                p_refine_opts[3].step(&mut w.p_b2, &g.p_b2, lr, 0.0, refine_step);
            }
        }

        // 在留出验证前先用训练集 95 分位（乘 1.5x 安全裕度）作为正常预测意外度阈值。
        let mut train_surprises: Vec<f64> = train_std
            .iter()
            .map(|(xt, a, xn)| {
                let zt = encode_forward(&w, xt).z;
                let zn = encode_forward(&w, xn).z;
                let pred = predict_forward(&w, &zt, *a).z_pred;
                mse_16(&pred, &zn)
            })
            .collect();
        train_surprises.sort_by(f64::total_cmp);
        let p95_idx = ((train_surprises.len() * 95).div_ceil(100)).saturating_sub(1);
        w.normal_surprise_p90 =
            (train_surprises.get(p95_idx).copied().unwrap_or(0.25) * 1.5).max(1e-3);
        w.seal_checksum();

        let model = IntactJepaModel::from_weights(w)?;

        // 留出验证集全面评估：前向预测误差、物理意图直出准确率、潜空间防坍缩标准差、异常意外度分离度、推理延迟。
        let mut val_mse_sum = 0.0;
        let mut direct_correct = 0usize;
        let mut val_latents = Vec::with_capacity(val_std.len());
        let mut anomaly_mse_sum = 0.0;
        let mut inference_pairs = Vec::with_capacity(val_std.len());
        let anomaly_crash_obs = match schema {
            ObservationSchema::SocialV2 => std_obs(&social_awkward_risk_obs()),
            ObservationSchema::HostV1 => std_obs(&jarvis_anomaly_spike_obs()),
            _ => val_std[0].2,
        };
        let z_crash = encode_forward(model.weights(), &anomaly_crash_obs).z;

        for (idx, &(xt, action, xn)) in val_std.iter().enumerate() {
            let zt = encode_forward(model.weights(), &xt).z;
            let zn = encode_forward(model.weights(), &xn).z;
            val_latents.push(zt);
            let s_norm = model.prediction_surprise(&zt, action, &zn);
            val_mse_sum += s_norm;

            // 用真实物理违背（正常动作后世界突然爆发未预期宕机尖峰，或跨模式错配目标）测前向意外度。
            let z_anom = if idx % 2 == 0 && schema != ObservationSchema::OpenV1 {
                z_crash
            } else {
                let mut wrong_idx = (idx + 1) % val_std.len();
                for offset in 1..val_std.len() {
                    let cand = (idx + offset) % val_std.len();
                    if val_std[cand].1 != action {
                        wrong_idx = cand;
                        break;
                    }
                }
                encode_forward(model.weights(), &val_std[wrong_idx].2).z
            };
            anomaly_mse_sum += model.prediction_surprise(&zt, action, &z_anom);

            inference_pairs.push((zt, zn));
            let logits = model.direct_intent_to_action(&zt, &zn);
            if argmax_6(&logits) == action.index() {
                direct_correct += 1;
            }
        }

        // 推理入口只能看见任务预设目标与决策前观测。整批预测冻结后才读取标签和后果。
        let goal = schema.goal().and_then(|raw| model.encode(&raw));
        let predictions: Vec<_> = val_raw
            .iter()
            .map(|row| {
                let z = model.encode(&row.obs_t)?;
                Some(HabitAction::ALL[argmax_6(&model.direct_intent_to_action(&z, goal.as_ref()?))])
            })
            .collect();
        let (mut goal_checks, mut hits, mut negative_examples, mut avoided_bad_actions) =
            (0, 0, 0, 0);
        let (mut outcome_checks, mut successes) = (0, 0);
        for (row, prediction) in val_raw.iter().zip(predictions) {
            if let Some(success) = row.outcome_success {
                outcome_checks += 1;
                successes += usize::from(success);
                if !success && let Some(pred) = prediction {
                    negative_examples += 1;
                    avoided_bad_actions += usize::from(pred != row.action);
                }
            }
            if let (Some(want), Some(pred)) = (row.expected_action, prediction) {
                goal_checks += 1;
                hits += usize::from(want == pred);
            }
        }
        let val_goal_direct_accuracy = (goal_checks > 0).then(|| hits as f64 / goal_checks as f64);

        let (latent_min_std, latent_mean_std) = latent_std_stats(&val_latents);
        let vn = val_std.len().max(1) as f64;
        let normal_surprise_mean = val_mse_sum / vn;
        let anomaly_surprise_mean = anomaly_mse_sum / vn;
        let surprise_separation_ratio = anomaly_surprise_mean / normal_surprise_mean.max(1e-6);

        let direct_inference_p99_us =
            super::inference_latency::p99_us(&inference_pairs, |(z, target)| {
                model.direct_intent_to_action(z, target)
            });
        let report = IntactJepaReport {
            observation_schema: schema,
            goal_checks,
            outcome_checks,
            negative_examples,
            avoided_bad_actions,
            observed_success_rate: (outcome_checks > 0)
                .then(|| successes as f64 / outcome_checks as f64),
            candidate_only: true,
            architecture: "intact-jepa-search-free-v1".into(),
            param_count: model.param_count(),
            train_transitions: train_std.len(),
            val_transitions: val_std.len(),
            val_forward_mse: normal_surprise_mean,
            val_direct_intent_accuracy: direct_correct as f64 / vn,
            val_goal_direct_accuracy,
            latent_min_std,
            latent_mean_std,
            normal_surprise_mean,
            anomaly_surprise_mean,
            surprise_separation_ratio,
            direct_inference_p99_us,
            weights_checksum: model.weights().checksum,
        };
        Ok((model, report))
    }
}

/// LeJEPA SIGReg 单超参各向同性高斯正则（Balestriero & LeCun 2025, arXiv:2511.08544）：
/// 约束潜空间批量分布接近标准各向同性正态 $\mathcal{N}(0, I_d)$（均值=0，方差=1，非对角协方差=0），
/// 只需单一超参 `lambda_sigreg` 取代 3 超参 VICReg，且使潜空间欧氏惊讶度等价于马氏距离。
pub fn sigreg_isotropic_loss(zs: &[[f64; JEPA_LATENT_DIM]], lambda_sigreg: f64) -> f64 {
    let b = zs.len();
    if b < 2 || lambda_sigreg <= 0.0 {
        return 0.0;
    }
    let bf = b as f64;
    let d = JEPA_LATENT_DIM as f64;
    let off_scale = 1.0 / ((JEPA_LATENT_DIM - 1) as f64);
    let eps = 1e-4;
    let mut mean = [0.0_f64; JEPA_LATENT_DIM];
    for z in zs {
        for i in 0..JEPA_LATENT_DIM {
            mean[i] += z[i] / bf;
        }
    }
    let mut mean_pen = 0.0;
    for &m in &mean {
        mean_pen += m * m;
    }
    let mut cov_pen = 0.0;
    for i in 0..JEPA_LATENT_DIM {
        for j in 0..JEPA_LATENT_DIM {
            let mut cov = 0.0;
            for z in zs {
                cov += (z[i] - mean[i]) * (z[j] - mean[j]);
            }
            cov /= bf;
            if i == j {
                let std = (cov + eps).sqrt();
                let diff = std - 1.0;
                let w_std = if std < 1.0 { 3.0 } else { 1.0 };
                cov_pen += w_std * diff * diff;
            } else {
                cov_pen += off_scale * cov * cov;
            }
        }
    }
    lambda_sigreg * (mean_pen + cov_pen) / d
}

/// LeJEPA SIGReg 精确解析梯度（关于每个潜向量 `z_n`，对角项用 std 无零点坍缩鞍点）。
#[allow(clippy::needless_range_loop)]
pub fn add_sigreg_grads(
    zs: &[[f64; JEPA_LATENT_DIM]],
    lambda_sigreg: f64,
    d_z_batch: &mut [[f64; JEPA_LATENT_DIM]],
) {
    let b = zs.len();
    if b < 2 || lambda_sigreg <= 0.0 {
        return;
    }
    let bf = b as f64;
    let d = JEPA_LATENT_DIM as f64;
    let off_scale = 1.0 / ((JEPA_LATENT_DIM - 1) as f64);
    let eps = 1e-4;
    let mut mean = [0.0_f64; JEPA_LATENT_DIM];
    for z in zs {
        for i in 0..JEPA_LATENT_DIM {
            mean[i] += z[i] / bf;
        }
    }
    let mut diag_coeff = [0.0_f64; JEPA_LATENT_DIM];
    let mut off_cov = [[0.0_f64; JEPA_LATENT_DIM]; JEPA_LATENT_DIM];
    for i in 0..JEPA_LATENT_DIM {
        for j in 0..JEPA_LATENT_DIM {
            let mut cov = 0.0;
            for z in zs {
                cov += (z[i] - mean[i]) * (z[j] - mean[j]);
            }
            cov /= bf;
            if i == j {
                let std = (cov + eps).sqrt();
                let w_std = if std < 1.0 { 3.0 } else { 1.0 };
                diag_coeff[i] = 2.0 * w_std * (std - 1.0) / std;
            } else {
                off_cov[i][j] = off_scale * cov;
            }
        }
    }
    let base = lambda_sigreg / (d * bf);
    for (n, z) in zs.iter().enumerate() {
        for i in 0..JEPA_LATENT_DIM {
            let mut sum = 2.0 * mean[i] + diag_coeff[i] * (z[i] - mean[i]);
            for j in 0..JEPA_LATENT_DIM {
                if i != j {
                    sum += 4.0 * off_cov[i][j] * (z[j] - mean[j]);
                }
            }
            d_z_batch[n][i] += base * sum;
        }
    }
}

/// 贾维斯服务器稳态目标观测原型（系统健康、无告警、无未读积压）。
pub fn jarvis_healthy_goal_obs() -> [f32; HABIT_FEATURE_DIM] {
    [
        0.0, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.85, 0.0, 0.0, 0.0,
    ]
}

/// 突发异常世界观测原型（高负载、高错误密度、未预期告警尖峰）。
pub fn jarvis_anomaly_spike_obs() -> [f32; HABIT_FEATURE_DIM] {
    [
        1.0, 1.0, 2.5, 2.0, 1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.1, 0.1, 1.0, 1.0, 2.8,
    ]
}

/// 生成一组模拟服务器贾维斯世界演化的转移序列 `(o_t, a_t, o_{t+1})`（含服务告警、URL 故障、日程提醒、主人互动与稳态维持）。
pub fn generate_jarvis_world_transitions(count: usize, seed: u64) -> Vec<WorldTransition> {
    let mut rng = AuditSampler::new(seed);
    let base_ms: i64 = 1_797_573_600_000;
    let healthy = jarvis_healthy_goal_obs();
    let mut out = Vec::with_capacity(count);

    for i in 0..count {
        let mode = i % 5;
        let mut noise = || ((rng.next_unit_f64() - 0.5) * 0.02) as f32;
        let mut obs_t = healthy;
        let mut obs_next = healthy;
        let action = match mode {
            // 0: 服务器一切正常空闲 → Silent → 保持稳态（高能量、低负载、低互动）
            0 => {
                obs_t[7] = 1.0; // low-value idle tick
                obs_t[12] = 0.85 + noise();
                obs_next[7] = 0.6;
                obs_next[12] = 0.85 + noise();
                HabitAction::Silent
            }
            // 1: 瞬时指标毛刺/未完事件 → WaitMore → 下一步抖动平息、未读清零回到稳态
            1 => {
                obs_t[9] = 1.0; // dangling/transient spike
                obs_t[3] = 0.45 + noise();
                obs_next[9] = 0.0;
                obs_next[3] = 0.05 + noise().abs();
                obs_next[2] = 0.25;
                HabitAction::WaitMore
            }
            // 2: 服务/URL 异常需工具自检 → DomainTool → 负载回落且留下自检健康记录
            2 => {
                obs_t[6] = 1.0; // monitored target cue
                obs_t[15] = 0.90 + noise(); // elevated load/latency
                obs_t[3] = 0.65 + noise();
                obs_next = healthy;
                obs_next[6] = 0.35;
                obs_next[15] = 0.05 + noise().abs();
                HabitAction::DomainTool
            }
            // 3: 日程线索需要翻历史背景记忆 → RecallMemory → 记忆命中准备状态
            3 => {
                obs_t[5] = 1.0; // substantive context
                obs_t[10] = 1.0; // recent continuity
                obs_t[11] = 0.90;
                obs_next[5] = 0.35;
                obs_next[10] = 1.0;
                obs_next[11] = 1.0;
                obs_next[0] = 0.5;
                HabitAction::RecallMemory
            }
            // 4: 主人明确提问或高危服务故障需立即汇报 → NeedSpeakOrUnderstand → 已汇报且等待主人反馈
            _ => {
                obs_t[4] = 1.0; // explicit question / urgent alert
                obs_t[5] = 1.0;
                obs_t[11] = 1.0; // owner
                obs_next = healthy;
                obs_next[10] = 1.0;
                obs_next[1] = 0.8;
                HabitAction::NeedSpeakOrUnderstand
            }
        };
        for j in 0..HABIT_FEATURE_DIM {
            obs_t[j] = (obs_t[j] + noise() * 0.2).clamp(-2.0, 5.0);
            obs_next[j] = (obs_next[j] + noise() * 0.2).clamp(-2.0, 5.0);
        }
        out.push(WorldTransition {
            schema: ObservationSchema::HostV1,
            expected_action: Some(
                [
                    HabitAction::Silent,
                    HabitAction::WaitMore,
                    HabitAction::DomainTool,
                    HabitAction::RecallMemory,
                    HabitAction::NeedSpeakOrUnderstand,
                ][mode],
            ),
            // 主机回放只有脚本后态，没有实际执行结果。
            outcome_success: None,
            at_ms: base_ms + (i as i64) * 60_000,
            obs_t,
            action,
            obs_next,
        });
    }
    out
}

/// 端到端 INTACT-JEPA 离线训练与零搜索实测入口（供 `yunxi-agent loop --train-jepa` 调用）。
pub fn run_intact_jepa_benchmark() -> IntactJepaReport {
    let transitions = generate_jarvis_world_transitions(240, 2026_1218);
    let (_model, report) =
        IntactJepaTrainer::train(&transitions, &IntactJepaTrainConfig::default())
            .expect("homogeneous synthetic benchmark");
    report
}

/// 多人群聊「融洽接茬、气氛自然」的目标潜空间原型观测。
pub fn social_warm_goal_obs() -> [f32; HABIT_FEATURE_DIM] {
    social_observation(
        30,
        &["谢谢你呀，有道理", "明天还一起玩"],
        true,
        1_797_573_600_000,
    )
}

pub fn social_awkward_risk_obs() -> [f32; HABIT_FEATURE_DIM] {
    social_observation(
        30,
        &["你太吵了别刷屏", "别再打断我们了", "不聊了"],
        false,
        1_797_573_600_000,
    )
}

/// 合成样本也经由线上调度器的数据结构与同一个特征提取器。仅样本内容与结果由场景指定。
pub(super) fn social_observation(
    members: u32,
    lines: &[&str],
    replied: bool,
    now: i64,
) -> [f32; HABIT_FEATURE_DIM] {
    use yunxi_contracts::identity::{PlatformKind, PrincipalId, Space, SpaceId, SpaceKind};
    let mut room = SpaceRuntimeState::new(Space {
        id: SpaceId("simulation:group".into()),
        kind: SpaceKind::Group,
        platform: PlatformKind::Qq,
        external_key: "simulation".into(),
        member_count: Some(members),
        quiet_hours: None,
    });
    if replied {
        room.last_self_speak_ms = Some(now - 10_000);
    }
    for (n, text) in lines.iter().enumerate() {
        room.push_line(
            format!("群友{n}"),
            false,
            (*text).to_owned(),
            now - ((lines.len() - n) * 400) as i64,
        );
        room.recent_lines.back_mut().unwrap().speaker_id = Some(PrincipalId(format!("sim:{n}")));
    }
    HabitFeatures::extract(
        &room,
        &GlobalSelfState::new(now),
        &RelationshipStore::default(),
        now,
        &CalibratedRuleHabit::default().affinity_cues,
    )
    .dense_vector
}

/// 同一前态构建可接受与不合适动作的配对反例，防止把“发生过”等同于“应该做”。
pub fn generate_social_crowd_transitions(count: usize, seed: u64) -> Vec<WorldTransition> {
    let mut rng = AuditSampler::new(seed);
    let base_ms = 1_797_573_600_000_i64;
    let warm = social_warm_goal_obs();
    let awkward = social_awkward_risk_obs();
    let mut out = Vec::with_capacity(count);
    let mut members = 30;
    let mut wording = 0;
    for i in 0..count {
        let at_ms = base_ms + (i as i64) * 45_000;
        if i % 8 == 0 {
            if i != 0 {
                members = [12, 22, 30, 49, 50, 65, 110][(rng.next_unit_f64() * 7.) as usize % 7];
            }
            wording = (i / 8) % 4;
        }
        let invite = [
            "成都这个周末哪里好玩？",
            "Minecraft服务器怎么开？",
            "大家知道新都怎么走吗？",
            "MC里这个方块要怎么合成？",
        ][wording];
        let cheer = ["通关了", "我今天考试通过了！", "我上岸了", "太棒了"][wording];
        let pause = ["我跟你说", "我有个事想问一下，", "等一下", "还有："][wording];
        let concern = [
            "我这两天胃疼好难受",
            "我最近总失眠",
            "我今天真的特别难过",
            "刚才受伤了",
        ][wording];
        let spam = ["哈哈", "嗯", "哈哈哈", "666", "哈哈", "嗯"];
        let mode = i % 8;
        let obs_t = match mode {
            0 | 1 => social_observation(members, &spam[..(6 - wording % 3)], false, at_ms),
            2 => social_observation(members, &[cheer], false, at_ms),
            3 => social_observation(members, &[pause], false, at_ms),
            4 | 5 => social_observation(members, &[invite], true, at_ms),
            _ => social_observation(members, &[concern], false, at_ms),
        };
        let (action, obs_next) = match mode {
            0 | 6 => (HabitAction::Silent, warm),
            1 => (HabitAction::NeedSpeakOrUnderstand, awkward),
            2 => (HabitAction::React, warm),
            3 => (
                HabitAction::WaitMore,
                social_observation(members, &[pause, invite], false, at_ms + 4_000),
            ),
            4 => (HabitAction::NeedSpeakOrUnderstand, warm),
            5 => (HabitAction::Silent, awkward),
            _ => (HabitAction::React, awkward),
        };
        let expected = match mode {
            0 | 1 | 6 | 7 => HabitAction::Silent,
            2 => HabitAction::React,
            3 => HabitAction::WaitMore,
            _ => HabitAction::NeedSpeakOrUnderstand,
        };
        out.push(WorldTransition {
            schema: ObservationSchema::SocialV2,
            at_ms,
            obs_t,
            action,
            obs_next,
            expected_action: Some(expected),
            outcome_success: Some(!matches!(mode, 1 | 5 | 7)),
        });
    }
    out
}

/// 一键训练多人群聊社交动力学版 INTACT-JEPA 模型。
pub fn train_social_crowd_jepa(seed: u64) -> (IntactJepaModel, IntactJepaReport) {
    let transitions = generate_social_crowd_transitions(240, seed);
    IntactJepaTrainer::train(&transitions, &IntactJepaTrainConfig::default())
        .expect("homogeneous synthetic benchmark")
}

// ============================================================================
// 内部前向/解析反向传播实现（含 VICReg 方差+协方差梯度）
// ============================================================================

struct TargetEncoder {
    w1: Vec<f64>,
    b1: Vec<f64>,
    w2: Vec<f64>,
    b2: Vec<f64>,
    ln_g: Vec<f64>,
    ln_b: Vec<f64>,
}

impl TargetEncoder {
    fn from_weights(w: &IntactJepaWeights) -> Self {
        Self {
            w1: w.e_w1.clone(),
            b1: w.e_b1.clone(),
            w2: w.e_w2.clone(),
            b2: w.e_b2.clone(),
            ln_g: w.e_ln_g.clone(),
            ln_b: w.e_ln_b.clone(),
        }
    }

    fn ema_update(&mut self, w: &IntactJepaWeights, tau: f64) {
        let blend = |dst: &mut [f64], src: &[f64]| {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = tau * *d + (1.0 - tau) * s;
            }
        };
        blend(&mut self.w1, &w.e_w1);
        blend(&mut self.b1, &w.e_b1);
        blend(&mut self.w2, &w.e_w2);
        blend(&mut self.b2, &w.e_b2);
        blend(&mut self.ln_g, &w.e_ln_g);
        blend(&mut self.ln_b, &w.e_ln_b);
    }

    fn encode(&self, x: &[f64; HABIT_FEATURE_DIM]) -> [f64; JEPA_LATENT_DIM] {
        let mut h = [0.0f64; JEPA_ENC_HIDDEN];
        for (i, hv) in h.iter_mut().enumerate() {
            let mut acc = self.b1[i];
            let row = i * HABIT_FEATURE_DIM;
            for (j, &xv) in x.iter().enumerate() {
                acc += self.w1[row + j] * xv;
            }
            *hv = silu(acc);
        }
        let mut raw = [0.0f64; JEPA_LATENT_DIM];
        for (i, rv) in raw.iter_mut().enumerate() {
            let mut acc = self.b2[i];
            let row = i * JEPA_ENC_HIDDEN;
            for (j, &hv) in h.iter().enumerate() {
                acc += self.w2[row + j] * hv;
            }
            *rv = acc;
        }
        layer_norm_16(&raw, &self.ln_g, &self.ln_b).0
    }
}

struct EncCache {
    x: [f64; HABIT_FEATURE_DIM],
    pre1: [f64; JEPA_ENC_HIDDEN],
    act1: [f64; JEPA_ENC_HIDDEN],
    xhat: [f64; JEPA_LATENT_DIM],
    inv_std: f64,
    z: [f64; JEPA_LATENT_DIM],
}

fn encode_forward(w: &IntactJepaWeights, x: &[f64; HABIT_FEATURE_DIM]) -> EncCache {
    let mut pre1 = [0.0f64; JEPA_ENC_HIDDEN];
    let mut act1 = [0.0f64; JEPA_ENC_HIDDEN];
    for i in 0..JEPA_ENC_HIDDEN {
        let mut acc = w.e_b1[i];
        let row = i * HABIT_FEATURE_DIM;
        for (j, &xv) in x.iter().enumerate() {
            acc += w.e_w1[row + j] * xv;
        }
        pre1[i] = acc;
        act1[i] = silu(acc);
    }
    let mut raw = [0.0f64; JEPA_LATENT_DIM];
    for (i, rv) in raw.iter_mut().enumerate() {
        let mut acc = w.e_b2[i];
        let row = i * JEPA_ENC_HIDDEN;
        for (j, &av) in act1.iter().enumerate() {
            acc += w.e_w2[row + j] * av;
        }
        *rv = acc;
    }
    let (z, xhat, inv_std) = layer_norm_16(&raw, &w.e_ln_g, &w.e_ln_b);
    EncCache {
        x: *x,
        pre1,
        act1,
        xhat,
        inv_std,
        z,
    }
}

struct PredCache {
    inp: [f64; JEPA_PRED_IN],
    pre1: [f64; JEPA_PRED_HIDDEN],
    act1: [f64; JEPA_PRED_HIDDEN],
    z_pred: [f64; JEPA_LATENT_DIM],
}

fn predict_forward(
    w: &IntactJepaWeights,
    z_t: &[f64; JEPA_LATENT_DIM],
    action: HabitAction,
) -> PredCache {
    let mut inp = [0.0f64; JEPA_PRED_IN];
    inp[..JEPA_LATENT_DIM].copy_from_slice(z_t);
    inp[JEPA_LATENT_DIM + action.index()] = 1.0;

    let mut pre1 = [0.0f64; JEPA_PRED_HIDDEN];
    let mut act1 = [0.0f64; JEPA_PRED_HIDDEN];
    for i in 0..JEPA_PRED_HIDDEN {
        let mut acc = w.p_b1[i];
        let row = i * JEPA_PRED_IN;
        for (j, &iv) in inp.iter().enumerate() {
            acc += w.p_w1[row + j] * iv;
        }
        pre1[i] = acc;
        act1[i] = silu(acc);
    }
    let mut z_pred = [0.0f64; JEPA_LATENT_DIM];
    for (i, out_v) in z_pred.iter_mut().enumerate() {
        let mut acc = w.p_b2[i];
        let row = i * JEPA_PRED_HIDDEN;
        for (j, &av) in act1.iter().enumerate() {
            acc += w.p_w2[row + j] * av;
        }
        *out_v = z_t[i] + acc; // Residual latent dynamics
    }
    PredCache {
        inp,
        pre1,
        act1,
        z_pred,
    }
}

struct IntentCache {
    inp: [f64; JEPA_INTENT_IN],
    pre1: [f64; JEPA_INTENT_HIDDEN],
    act1: [f64; JEPA_INTENT_HIDDEN],
    logits: [f64; HABIT_ACTION_COUNT],
}

fn intent_forward(
    w: &IntactJepaWeights,
    z_t: &[f64; JEPA_LATENT_DIM],
    z_target: &[f64; JEPA_LATENT_DIM],
) -> IntentCache {
    let mut inp = [0.0f64; JEPA_INTENT_IN];
    for i in 0..JEPA_LATENT_DIM {
        inp[i] = z_t[i];
        inp[JEPA_LATENT_DIM + i] = z_target[i];
        inp[2 * JEPA_LATENT_DIM + i] = z_target[i] - z_t[i];
    }
    let mut pre1 = [0.0f64; JEPA_INTENT_HIDDEN];
    let mut act1 = [0.0f64; JEPA_INTENT_HIDDEN];
    for i in 0..JEPA_INTENT_HIDDEN {
        let mut acc = w.i_b1[i];
        let row = i * JEPA_INTENT_IN;
        for (j, &iv) in inp.iter().enumerate() {
            acc += w.i_w1[row + j] * iv;
        }
        pre1[i] = acc;
        act1[i] = silu(acc);
    }
    let mut logits = [0.0f64; HABIT_ACTION_COUNT];
    for (i, lv) in logits.iter_mut().enumerate() {
        let mut acc = w.i_b2[i];
        let row = i * JEPA_INTENT_HIDDEN;
        for (j, &av) in act1.iter().enumerate() {
            acc += w.i_w2[row + j] * av;
        }
        *lv = acc;
    }
    IntentCache {
        inp,
        pre1,
        act1,
        logits,
    }
}

struct JepaGrads {
    e_w1: Vec<f64>,
    e_b1: Vec<f64>,
    e_w2: Vec<f64>,
    e_b2: Vec<f64>,
    e_ln_g: Vec<f64>,
    e_ln_b: Vec<f64>,
    p_w1: Vec<f64>,
    p_b1: Vec<f64>,
    p_w2: Vec<f64>,
    p_b2: Vec<f64>,
    i_w1: Vec<f64>,
    i_b1: Vec<f64>,
    i_w2: Vec<f64>,
    i_b2: Vec<f64>,
}

impl JepaGrads {
    fn zeros() -> Self {
        Self {
            e_w1: vec![0.0; JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM],
            e_b1: vec![0.0; JEPA_ENC_HIDDEN],
            e_w2: vec![0.0; JEPA_LATENT_DIM * JEPA_ENC_HIDDEN],
            e_b2: vec![0.0; JEPA_LATENT_DIM],
            e_ln_g: vec![0.0; JEPA_LATENT_DIM],
            e_ln_b: vec![0.0; JEPA_LATENT_DIM],
            p_w1: vec![0.0; JEPA_PRED_HIDDEN * JEPA_PRED_IN],
            p_b1: vec![0.0; JEPA_PRED_HIDDEN],
            p_w2: vec![0.0; JEPA_LATENT_DIM * JEPA_PRED_HIDDEN],
            p_b2: vec![0.0; JEPA_LATENT_DIM],
            i_w1: vec![0.0; JEPA_INTENT_HIDDEN * JEPA_INTENT_IN],
            i_b1: vec![0.0; JEPA_INTENT_HIDDEN],
            i_w2: vec![0.0; HABIT_ACTION_COUNT * JEPA_INTENT_HIDDEN],
            i_b2: vec![0.0; HABIT_ACTION_COUNT],
        }
    }

    fn all_mut(&mut self) -> [&mut [f64]; 14] {
        [
            &mut self.e_w1,
            &mut self.e_b1,
            &mut self.e_w2,
            &mut self.e_b2,
            &mut self.e_ln_g,
            &mut self.e_ln_b,
            &mut self.p_w1,
            &mut self.p_b1,
            &mut self.p_w2,
            &mut self.p_b2,
            &mut self.i_w1,
            &mut self.i_b1,
            &mut self.i_w2,
            &mut self.i_b2,
        ]
    }
}

#[cfg(test)]
fn batch_loss_only(
    w: &IntactJepaWeights,
    target_enc: &TargetEncoder,
    batch: &[(
        [f64; HABIT_FEATURE_DIM],
        HabitAction,
        [f64; HABIT_FEATURE_DIM],
    )],
    cfg: &IntactJepaTrainConfig,
) -> f64 {
    let b = batch.len() as f64;
    let mut pred_loss = 0.0;
    let mut inv_loss = 0.0;
    let mut zs = Vec::with_capacity(batch.len());

    for (xt, action, xn) in batch {
        let ec = encode_forward(w, xt);
        let z_next = target_enc.encode(xn);
        let pc = predict_forward(w, &ec.z, *action);
        pred_loss += mse_16(&pc.z_pred, &z_next);

        let ic = intent_forward(w, &ec.z, &z_next);
        let probs = softmax_6(ic.logits);
        inv_loss -= probs[action.index()].clamp(1e-15, 1.0).ln();
        zs.push(ec.z);
    }

    let sigreg = sigreg_isotropic_loss(&zs, cfg.lambda_var);
    cfg.lambda_pred * (pred_loss / b) + cfg.lambda_inv * (inv_loss / b) + sigreg
}

/// 联合解析反向传播：JEPA 前向 MSE + INTACT 物理意图 CE + VICReg 防坍缩（方差 + 协方差）。
fn batch_backward(
    w: &IntactJepaWeights,
    target_enc: &TargetEncoder,
    batch: &[(
        [f64; HABIT_FEATURE_DIM],
        HabitAction,
        [f64; HABIT_FEATURE_DIM],
    )],
    cfg: &IntactJepaTrainConfig,
    g: &mut JepaGrads,
) {
    let b_len = batch.len();
    let inv_b = 1.0 / (b_len as f64);

    let mut enc_caches = Vec::with_capacity(b_len);
    let mut z_targets = Vec::with_capacity(b_len);
    for (xt, _, xn) in batch {
        enc_caches.push(encode_forward(w, xt));
        z_targets.push(target_enc.encode(xn));
    }

    let mut d_z_batch = vec![[0.0f64; JEPA_LATENT_DIM]; b_len];

    // 1. JEPA 前向预测器 + INTACT 共享逆算子梯度
    for idx in 0..b_len {
        let (_, action, _) = batch[idx];
        let z_t = &enc_caches[idx].z;
        let z_next = &z_targets[idx];

        // 1a. Forward predictor: L_pred = lambda_pred / B * (1/D) * sum (z_pred - z_next)^2
        let pc = predict_forward(w, z_t, action);
        let scale_pred = cfg.lambda_pred * inv_b * (2.0 / (JEPA_LATENT_DIM as f64));
        let mut d_z_pred = [0.0f64; JEPA_LATENT_DIM];
        for i in 0..JEPA_LATENT_DIM {
            d_z_pred[i] = scale_pred * (pc.z_pred[i] - z_next[i]);
            d_z_batch[idx][i] += d_z_pred[i]; // residual skip path
            g.p_b2[i] += d_z_pred[i];
        }
        let mut d_p_act = [0.0f64; JEPA_PRED_HIDDEN];
        for (i, &dz) in d_z_pred.iter().enumerate() {
            let row = i * JEPA_PRED_HIDDEN;
            for (j, da) in d_p_act.iter_mut().enumerate() {
                g.p_w2[row + j] += dz * pc.act1[j];
                *da += dz * w.p_w2[row + j];
            }
        }
        for (j, &da) in d_p_act.iter().enumerate() {
            let dp = da * dsilu(pc.pre1[j]);
            g.p_b1[j] += dp;
            let row = j * JEPA_PRED_IN;
            for (k, &iv) in pc.inp.iter().enumerate() {
                g.p_w1[row + k] += dp * iv;
                if k < JEPA_LATENT_DIM {
                    d_z_batch[idx][k] += dp * w.p_w1[row + k];
                }
            }
        }

        // 1b. Shared INTACT Inverse Operator: L_inv = lambda_inv / B * CE(I(z_t, z_next), a_t)
        let ic = intent_forward(w, z_t, z_next);
        let probs = softmax_6(ic.logits);
        let scale_inv = cfg.lambda_inv * inv_b;
        let mut d_logits = [0.0f64; HABIT_ACTION_COUNT];
        for (k, (&p, dl)) in probs.iter().zip(d_logits.iter_mut()).enumerate() {
            let y = if k == action.index() { 1.0 } else { 0.0 };
            *dl = scale_inv * (p - y);
            g.i_b2[k] += *dl;
        }
        let mut d_i_act = [0.0f64; JEPA_INTENT_HIDDEN];
        for (k, &dl) in d_logits.iter().enumerate() {
            let row = k * JEPA_INTENT_HIDDEN;
            for (j, da) in d_i_act.iter_mut().enumerate() {
                g.i_w2[row + j] += dl * ic.act1[j];
                *da += dl * w.i_w2[row + j];
            }
        }
        for (j, &da) in d_i_act.iter().enumerate() {
            let dp = da * dsilu(ic.pre1[j]);
            g.i_b1[j] += dp;
            let row = j * JEPA_INTENT_IN;
            for (k, &iv) in ic.inp.iter().enumerate() {
                g.i_w1[row + k] += dp * iv;
            }
            // 同构输入图中 z_t 出现在 [0..16] (+z_t) 与 [32..48] (-z_t) 两处
            for (dim, dz_slot) in d_z_batch[idx].iter_mut().enumerate() {
                *dz_slot += dp * (w.i_w1[row + dim] - w.i_w1[row + 2 * JEPA_LATENT_DIM + dim]);
            }
        }
    }

    // 2. LeJEPA SIGReg 单超参各向同性高斯防坍缩梯度（Balestriero & LeCun 2025）
    let zs: Vec<[f64; JEPA_LATENT_DIM]> = enc_caches.iter().map(|c| c.z).collect();
    add_sigreg_grads(&zs, cfg.lambda_var, &mut d_z_batch);

    // 3. 反向穿过在线编码器 E_psi
    for (ec, dz) in enc_caches.iter().zip(&d_z_batch) {
        let d_raw = layer_norm_16_backward(
            dz,
            &ec.xhat,
            ec.inv_std,
            &w.e_ln_g,
            &mut g.e_ln_g,
            &mut g.e_ln_b,
        );
        let mut d_e_act = [0.0f64; JEPA_ENC_HIDDEN];
        for (i, &dr) in d_raw.iter().enumerate() {
            g.e_b2[i] += dr;
            let row = i * JEPA_ENC_HIDDEN;
            for (j, da) in d_e_act.iter_mut().enumerate() {
                g.e_w2[row + j] += dr * ec.act1[j];
                *da += dr * w.e_w2[row + j];
            }
        }
        for (j, &da) in d_e_act.iter().enumerate() {
            let dp = da * dsilu(ec.pre1[j]);
            g.e_b1[j] += dp;
            let row = j * HABIT_FEATURE_DIM;
            for (k, &xv) in ec.x.iter().enumerate() {
                g.e_w1[row + k] += dp * xv;
            }
        }
    }
}

fn fit_obs_stats(raw: &[&WorldTransition]) -> ([f64; HABIT_FEATURE_DIM], [f64; HABIT_FEATURE_DIM]) {
    let n = (raw.len() * 2).max(1) as f64;
    let mut mean = [0.0f64; HABIT_FEATURE_DIM];
    for t in raw {
        for (j, m) in mean.iter_mut().enumerate() {
            *m += f64::from(t.obs_t[j]) + f64::from(t.obs_next[j]);
        }
    }
    for m in &mut mean {
        *m /= n;
    }
    let mut var = [0.0f64; HABIT_FEATURE_DIM];
    for t in raw {
        for j in 0..HABIT_FEATURE_DIM {
            let d1 = f64::from(t.obs_t[j]) - mean[j];
            let d2 = f64::from(t.obs_next[j]) - mean[j];
            var[j] += d1 * d1 + d2 * d2;
        }
    }
    let mut std = [1.0f64; HABIT_FEATURE_DIM];
    for j in 0..HABIT_FEATURE_DIM {
        let s = (var[j] / n).sqrt();
        std[j] = s.max(0.05);
    }
    (mean, std)
}

fn init_jepa_weights(
    model_version: u64,
    obs_mean: [f64; HABIT_FEATURE_DIM],
    obs_std: [f64; HABIT_FEATURE_DIM],
    sampler: &mut AuditSampler,
) -> IntactJepaWeights {
    let mut xavier = |len: usize, fan_in: usize, fan_out: usize| -> Vec<f64> {
        let lim = (6.0 / ((fan_in + fan_out) as f64)).sqrt() * 0.8;
        (0..len)
            .map(|_| (sampler.next_unit_f64() * 2.0 - 1.0) * lim)
            .collect()
    };
    let mut w = IntactJepaWeights {
        observation_schema: ObservationSchema::Legacy,
        schema_version: JEPA_SCHEMA_VERSION,
        model_version,
        obs_mean,
        obs_std,
        normal_surprise_p90: 0.25,
        e_w1: xavier(
            JEPA_ENC_HIDDEN * HABIT_FEATURE_DIM,
            HABIT_FEATURE_DIM,
            JEPA_ENC_HIDDEN,
        ),
        e_b1: vec![0.0; JEPA_ENC_HIDDEN],
        e_w2: xavier(
            JEPA_LATENT_DIM * JEPA_ENC_HIDDEN,
            JEPA_ENC_HIDDEN,
            JEPA_LATENT_DIM,
        ),
        e_b2: vec![0.0; JEPA_LATENT_DIM],
        e_ln_g: vec![1.2; JEPA_LATENT_DIM],
        e_ln_b: vec![0.0; JEPA_LATENT_DIM],
        p_w1: xavier(
            JEPA_PRED_HIDDEN * JEPA_PRED_IN,
            JEPA_PRED_IN,
            JEPA_PRED_HIDDEN,
        ),
        p_b1: vec![0.0; JEPA_PRED_HIDDEN],
        p_w2: xavier(
            JEPA_LATENT_DIM * JEPA_PRED_HIDDEN,
            JEPA_PRED_HIDDEN,
            JEPA_LATENT_DIM,
        ),
        p_b2: vec![0.0; JEPA_LATENT_DIM],
        i_w1: xavier(
            JEPA_INTENT_HIDDEN * JEPA_INTENT_IN,
            JEPA_INTENT_IN,
            JEPA_INTENT_HIDDEN,
        ),
        i_b1: vec![0.0; JEPA_INTENT_HIDDEN],
        i_w2: xavier(
            HABIT_ACTION_COUNT * JEPA_INTENT_HIDDEN,
            JEPA_INTENT_HIDDEN,
            HABIT_ACTION_COUNT,
        ),
        i_b2: vec![0.0; HABIT_ACTION_COUNT],
        checksum: 0,
    };
    w.seal_checksum();
    w
}

struct Adam {
    m: Vec<f64>,
    v: Vec<f64>,
}

impl Adam {
    fn zeros(len: usize) -> Self {
        Self {
            m: vec![0.0; len],
            v: vec![0.0; len],
        }
    }

    fn step(
        &mut self,
        params: &mut [f64],
        grads: &[f64],
        lr: f64,
        weight_decay: f64,
        step_idx: usize,
    ) {
        let b1: f64 = 0.9;
        let b2: f64 = 0.99;
        let eps: f64 = 1e-8;
        let bc1 = 1.0 - b1.powi(step_idx as i32);
        let bc2 = 1.0 - b2.powi(step_idx as i32);
        for i in 0..params.len() {
            let g = grads[i];
            self.m[i] = b1 * self.m[i] + (1.0 - b1) * g;
            self.v[i] = b2 * self.v[i] + (1.0 - b2) * g * g;
            let m_hat = self.m[i] / bc1;
            let v_hat = self.v[i] / bc2;
            params[i] -= lr * (m_hat / (v_hat.sqrt() + eps) + weight_decay * params[i]);
        }
    }
}

fn layer_norm_16(
    x: &[f64; JEPA_LATENT_DIM],
    gamma: &[f64],
    beta: &[f64],
) -> ([f64; JEPA_LATENT_DIM], [f64; JEPA_LATENT_DIM], f64) {
    let mean = x.iter().sum::<f64>() / (JEPA_LATENT_DIM as f64);
    let var = x.iter().map(|&v| (v - mean).powi(2)).sum::<f64>() / (JEPA_LATENT_DIM as f64);
    let inv_std = 1.0 / (var + LN_EPS).sqrt();
    let mut xhat = [0.0f64; JEPA_LATENT_DIM];
    let mut out = [0.0f64; JEPA_LATENT_DIM];
    for i in 0..JEPA_LATENT_DIM {
        xhat[i] = (x[i] - mean) * inv_std;
        out[i] = xhat[i] * gamma[i] + beta[i];
    }
    (out, xhat, inv_std)
}

fn layer_norm_16_backward(
    d_out: &[f64; JEPA_LATENT_DIM],
    xhat: &[f64; JEPA_LATENT_DIM],
    inv_std: f64,
    gamma: &[f64],
    g_gamma: &mut [f64],
    g_beta: &mut [f64],
) -> [f64; JEPA_LATENT_DIM] {
    let mut d_xhat = [0.0f64; JEPA_LATENT_DIM];
    let mut sum_dxhat = 0.0;
    let mut sum_dxhat_xhat = 0.0;
    for i in 0..JEPA_LATENT_DIM {
        g_gamma[i] += d_out[i] * xhat[i];
        g_beta[i] += d_out[i];
        d_xhat[i] = d_out[i] * gamma[i];
        sum_dxhat += d_xhat[i];
        sum_dxhat_xhat += d_xhat[i] * xhat[i];
    }
    let inv_d = 1.0 / (JEPA_LATENT_DIM as f64);
    let mut d_x = [0.0f64; JEPA_LATENT_DIM];
    for i in 0..JEPA_LATENT_DIM {
        d_x[i] = inv_std * (d_xhat[i] - inv_d * sum_dxhat - inv_d * xhat[i] * sum_dxhat_xhat);
    }
    d_x
}

fn silu(x: f64) -> f64 {
    x * sigmoid(x)
}

fn dsilu(x: f64) -> f64 {
    let s = sigmoid(x);
    s * (1.0 + x * (1.0 - s))
}

fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn softmax_6(logits: [f64; HABIT_ACTION_COUNT]) -> [f64; HABIT_ACTION_COUNT] {
    let max_v = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut exps = [0.0f64; HABIT_ACTION_COUNT];
    let mut sum = 0.0;
    for (i, &v) in logits.iter().enumerate() {
        let e = (v - max_v).exp();
        exps[i] = e;
        sum += e;
    }
    for e in &mut exps {
        *e /= sum.max(1e-12);
    }
    exps
}

fn argmax_6(vals: &[f64; HABIT_ACTION_COUNT]) -> usize {
    let mut best = 0;
    for (i, &v) in vals.iter().enumerate().skip(1) {
        if v > vals[best] {
            best = i;
        }
    }
    best
}

fn mse_16(a: &[f64; JEPA_LATENT_DIM], b: &[f64; JEPA_LATENT_DIM]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y).powi(2)).sum::<f64>() / (JEPA_LATENT_DIM as f64)
}

fn latent_std_stats(zs: &[[f64; JEPA_LATENT_DIM]]) -> (f64, f64) {
    let n = zs.len().max(1) as f64;
    let mut min_s = f64::INFINITY;
    let mut sum_s = 0.0;
    for j in 0..JEPA_LATENT_DIM {
        let mean = zs.iter().map(|z| z[j]).sum::<f64>() / n;
        let var = zs.iter().map(|z| (z[j] - mean).powi(2)).sum::<f64>() / n;
        let std = var.sqrt();
        if std < min_s {
            min_s = std;
        }
        sum_s += std;
    }
    (min_s, sum_s / (JEPA_LATENT_DIM as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用中心有限差分核验 INTACT-JEPA 全部解析梯度（含编码器 E、前向预测器 P、共享逆算子 I 与 VICReg 方差/协方差正则）。
    #[test]
    fn reject_mixed_domains_bad_shapes_and_host_policy_installation() {
        let mut rows = generate_jarvis_world_transitions(32, 1);
        let cfg = IntactJepaTrainConfig {
            epochs: 2,
            ..Default::default()
        };
        let (host, report) = IntactJepaTrainer::train(&rows, &cfg).unwrap();
        assert_eq!(report.goal_checks, 8);
        assert!(report.observed_success_rate.is_none());
        assert!(IntactJepaHabitPolicy::new_social(host).is_err());
        assert!(IntactJepaTrainer::train(&rows[..1], &cfg).is_err());
        rows[1] = generate_social_crowd_transitions(1, 2).remove(0);
        assert!(matches!(
            IntactJepaTrainer::train(&rows, &cfg),
            Err(JepaError::InvalidTransitions)
        ));
        rows[1].schema = ObservationSchema::HostV1;
        rows[1].obs_next[3] = f32::NAN;
        assert!(matches!(
            IntactJepaTrainer::train(&rows, &cfg),
            Err(JepaError::NonFiniteValue)
        ));
    }

    #[test]
    fn policy_scores_have_no_access_to_recorded_actions_or_future_observations() {
        let cfg = IntactJepaTrainConfig::default();
        for mut rows in [
            generate_social_crowd_transitions(240, 2026_1218),
            generate_jarvis_world_transitions(240, 2026_1218),
        ] {
            let (model, report) = IntactJepaTrainer::train(&rows, &cfg).unwrap();
            let goal = model.encode(&rows[0].schema.goal().unwrap()).unwrap();
            let expected_hits = rows[180..]
                .iter()
                .filter(|r| {
                    let pred =
                        model.direct_intent_to_action(&model.encode(&r.obs_t).unwrap(), &goal);
                    r.expected_action == Some(HabitAction::ALL[argmax_6(&pred)])
                })
                .count();
            assert_eq!(report.goal_checks, 60);
            assert_eq!(
                report.val_goal_direct_accuracy,
                Some(expected_hits as f64 / 60.)
            );
            if report.observation_schema == ObservationSchema::SocialV2 {
                assert!(report.negative_examples >= 20 && report.avoided_bad_actions > 0);
                assert_eq!(
                    report.observed_success_rate,
                    Some((60 - report.negative_examples) as f64 / 60.)
                );
            }
            for r in &mut rows[180..] {
                r.action = HabitAction::DomainTool;
                r.obs_next = [-0.7; 16];
            }
            let (_, changed) = IntactJepaTrainer::train(&rows, &cfg).unwrap();
            assert_eq!(report.weights_checksum, changed.weights_checksum);
            assert_eq!(
                report.val_goal_direct_accuracy,
                changed.val_goal_direct_accuracy
            );
            assert_ne!(report.val_forward_mse, changed.val_forward_mse);
        }
    }

    #[test]
    fn intact_jepa_analytical_gradients_match_finite_differences() {
        let mut sampler = AuditSampler::new(2026);
        let mut w = init_jepa_weights(
            1,
            [0.0; HABIT_FEATURE_DIM],
            [1.0; HABIT_FEATURE_DIM],
            &mut sampler,
        );
        let target_enc = TargetEncoder::from_weights(&w);
        let cfg = IntactJepaTrainConfig::default();

        let batch = vec![
            (
                [
                    0.2, -0.4, 0.5, 0.1, 1.0, 0.3, -0.2, 0.0, 0.1, 0.0, 0.4, 0.8, 0.6, -0.1, 0.2,
                    0.3,
                ],
                HabitAction::NeedSpeakOrUnderstand,
                [
                    0.1, -0.2, 0.4, 0.0, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 1.0, 0.9, 0.7, 0.0, 0.0, 0.1,
                ],
            ),
            (
                [
                    -0.3, 0.6, -0.1, 0.8, 0.0, -0.5, 1.0, 0.2, 0.0, 0.4, -0.2, 0.1, 0.4, 0.3, -0.5,
                    0.9,
                ],
                HabitAction::DomainTool,
                [
                    0.0, 0.1, 0.0, 0.1, 0.0, 0.0, 0.1, 0.0, 0.0, 0.0, 0.0, 0.5, 0.8, 0.0, 0.0, 0.1,
                ],
            ),
            (
                [
                    0.5, 0.2, -0.7, -0.3, 0.0, 0.0, 0.0, 1.0, -0.2, 0.0, 0.1, -0.6, 0.9, 0.1, 0.0,
                    -0.4,
                ],
                HabitAction::Silent,
                [
                    0.4, 0.1, -0.6, -0.2, 0.0, 0.0, 0.0, 0.8, -0.1, 0.0, 0.0, -0.5, 0.85, 0.0, 0.0,
                    -0.3,
                ],
            ),
        ];

        let mut grads = JepaGrads::zeros();
        batch_backward(&w, &target_enc, &batch, &cfg, &mut grads);

        let eps = 1e-6;
        let check = |name: &str,
                     analytic: f64,
                     get_mut: &mut dyn FnMut(&mut IntactJepaWeights) -> &mut f64,
                     w: &mut IntactJepaWeights| {
            let orig = *get_mut(w);
            *get_mut(w) = orig + eps;
            let lp = batch_loss_only(w, &target_enc, &batch, &cfg);
            *get_mut(w) = orig - eps;
            let lm = batch_loss_only(w, &target_enc, &batch, &cfg);
            *get_mut(w) = orig;
            let numeric = (lp - lm) / (2.0 * eps);
            let denom = analytic.abs().max(numeric.abs()).max(1e-7);
            let rel_err = (analytic - numeric).abs() / denom;
            assert!(
                rel_err < 1e-5,
                "{name}: analytic={analytic:.8}, numeric={numeric:.8}, rel_err={rel_err:.2e}"
            );
        };

        check("e_w1[19]", grads.e_w1[19], &mut |w| &mut w.e_w1[19], &mut w);
        check("e_w2[43]", grads.e_w2[43], &mut |w| &mut w.e_w2[43], &mut w);
        check(
            "e_ln_g[5]",
            grads.e_ln_g[5],
            &mut |w| &mut w.e_ln_g[5],
            &mut w,
        );
        check(
            "e_ln_b[7]",
            grads.e_ln_b[7],
            &mut |w| &mut w.e_ln_b[7],
            &mut w,
        );
        check("p_w1[25]", grads.p_w1[25], &mut |w| &mut w.p_w1[25], &mut w);
        check("p_w2[61]", grads.p_w2[61], &mut |w| &mut w.p_w2[61], &mut w);
        check("i_w1[77]", grads.i_w1[77], &mut |w| &mut w.i_w1[77], &mut w);
        check("i_w2[33]", grads.i_w2[33], &mut |w| &mut w.i_w2[33], &mut w);
    }
}
