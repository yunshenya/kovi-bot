// SPDX-License-Identifier: GPL-3.0-only
//! 通用具身开放世界大脑（WP-K：Embodiment-Agnostic Open-World Brain）。
//!
//! 彻底脱离固定聊天场景与写死关键词：
//! - **身体无关**：任何虚拟环境（Web/Discord/飞书/MC）或物理硬件（桌面机器人/音箱/眼镜）只需提供
//!   `EmbodimentManifest`，大脑零改动热切换载体，动作指令自动映射到当前身体支持的能力；
//! - **零固定场景词表**：`UniversalInteractionProjector` 只看跨模态通用多主体交互动力学
//!   （指向自身的强度、周围他者闭环互聊比、新颖显著度、环境活跃度、历史正负反馈压力）；
//! - **陌生环境自动谨慎 + 在线自监督进化**：进入从未见过的物理/社交环境时，INTACT-JEPA 潜空间预测
//!   意外度自然升高 → 自动收声观察、不乱插嘴；随着收到真实环境演化 `(o_t, a_t, o_{t+1})` 与
//!   `OutcomeFeedback`，在线自监督增量更新 INTACT-JEPA，自己长出适配该新环境的直觉。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use yunxi_contracts::embodiment::{
    ACTION_EMBED_DIM, ActionAffordance, ActionCandidateScore, ActionClass, AffordanceConsequence,
    EmbodimentCommand, EmbodimentManifest, OpenObservation, OutcomeFeedback,
    default_action_profile,
};

use super::habit::{HABIT_FEATURE_DIM, HabitAction};
use super::jepa::{
    IntactJepaModel, IntactJepaReport, IntactJepaTrainConfig, IntactJepaTrainer, WorldTransition,
    generate_social_crowd_transitions, social_awkward_risk_obs, social_warm_goal_obs,
    train_social_crowd_jepa,
};
use super::open_action_jepa::{
    OpenActionJepaModel, OpenActionJepaReport, OpenActionJepaTrainer, OpenActionTrainConfig,
    OpenActionTransition, generate_open_action_transitions, train_default_open_action_jepa,
};

const MAX_ONLINE_TRANSITIONS: usize = 512;
const OWNER_CORRECTION_COOLDOWN_MS: i64 = 30 * 60_000;

/// 单个环境（客厅/办公室/未知社区/任意房间）的独立在线认知与适应记忆。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentMemory {
    pub environment_id: String,
    pub observations_seen: u64,
    pub surprise_ema: f64,
    pub volatility: f64,
    pub recent_positive_ema: f32,
    pub recent_ignored_ema: f32,
    pub recent_negative_ema: f32,
    pub last_obs_vec: Option<[f32; HABIT_FEATURE_DIM]>,
    pub last_action: Option<HabitAction>,
    pub last_action_embed: Option<[f32; ACTION_EMBED_DIM]>,
    pub last_at_ms: i64,
    pub invalidated_until_ms: i64,
    /// 该环境实际收过正向反馈的真实原型观测（随经验在线自适应，不写死）。
    pub warm_goal_obs: Option<[f32; HABIT_FEATURE_DIM]>,
    /// 该环境实际收过无视/打断/纠正的真实风险原型观测（随经验在线自适应，不写死）。
    pub awkward_risk_obs: Option<[f32; HABIT_FEATURE_DIM]>,
}

impl EnvironmentMemory {
    pub fn new(environment_id: String, now_ms: i64) -> Self {
        Self {
            environment_id,
            observations_seen: 0,
            surprise_ema: 0.0,
            volatility: 0.35,
            recent_positive_ema: 0.5,
            recent_ignored_ema: 0.0,
            recent_negative_ema: 0.0,
            last_obs_vec: None,
            last_action: None,
            last_action_embed: None,
            last_at_ms: now_ms,
            invalidated_until_ms: 0,
            warm_goal_obs: None,
            awkward_risk_obs: None,
        }
    }
}

/// 通用投影后的结构化动力学摘要（不含任何场景硬编码词表）。
#[derive(Clone, Debug)]
pub struct ProjectedObservation {
    pub vec: [f32; HABIT_FEATURE_DIM],
    pub max_directed_at_self: f32,
    pub other_to_other_ratio: f32,
    pub any_closed_loop: bool,
    pub max_salience: f32,
    pub top_actor_id: Option<String>,
}

/// 跨模态通用交互动力学投影器（物理世界与虚拟空间共用同一套 16 维无量纲语义）。
pub struct UniversalInteractionProjector;

impl UniversalInteractionProjector {
    pub fn project(obs: &OpenObservation, env: &EnvironmentMemory) -> ProjectedObservation {
        let non_self: Vec<_> = obs.signals.iter().filter(|s| !s.is_self).collect();
        let n = non_self.len().max(1) as f32;

        let mut max_dir_self: f32 = 0.0;
        let mut sum_dir_self: f32 = 0.0;
        let mut other_to_other_cnt = 0usize;
        let mut closed_loop_cnt = 0usize;
        let mut max_salience: f32 = 0.0;
        let mut max_intensity: f32 = 0.0;
        let mut top_actor_id: Option<String> = None;
        let mut top_score: f32 = -1.0;

        for sig in &non_self {
            let d_self = sig.directed_at_self.clamp(0.0, 1.0);
            let sal = sig.salience.clamp(0.0, 1.0);
            let inten = sig.intensity.clamp(0.0, 1.0);
            max_dir_self = max_dir_self.max(d_self);
            sum_dir_self += d_self;
            max_salience = max_salience.max(sal);
            max_intensity = max_intensity.max(inten);
            if sig.directed_at_other.is_some() && d_self < 0.35 {
                other_to_other_cnt += 1;
            }
            if sig.closed_loop {
                closed_loop_cnt += 1;
            }
            let score = d_self * 1.5 + sal + inten * 0.5;
            if score > top_score {
                top_score = score;
                top_actor_id = Some(sig.actor_id.clone());
            }
        }

        let mean_dir_self = if non_self.is_empty() {
            0.0
        } else {
            sum_dir_self / n
        };
        let other_to_other_ratio = if non_self.is_empty() {
            0.0
        } else {
            (other_to_other_cnt as f32) / n
        };
        let closed_loop_ratio = if non_self.is_empty() {
            0.0
        } else {
            (closed_loop_cnt as f32) / n
        };
        let custom_peak = obs
            .custom_channels
            .iter()
            .map(|(_, v)| v.abs())
            .fold(0.0_f32, f32::max)
            .clamp(0.0, 3.0);
        let recent_self_action = if obs.signals.iter().any(|s| s.is_self)
            || matches!(
                env.last_action,
                Some(HabitAction::NeedSpeakOrUnderstand | HabitAction::React)
            ) {
            1.0
        } else {
            0.0
        };

        let vec = [
            ((obs.actor_count as f32).ln_1p() / 4.0).clamp(0.0, 2.0),
            obs.ambient_activity.clamp(0.0, 1.5),
            max_dir_self,
            mean_dir_self,
            other_to_other_ratio,
            closed_loop_ratio,
            max_salience,
            max_intensity,
            recent_self_action,
            env.recent_positive_ema.clamp(0.0, 1.0),
            env.recent_ignored_ema.clamp(0.0, 1.0),
            env.recent_negative_ema.clamp(0.0, 1.0),
            obs.self_energy.clamp(0.0, 1.0),
            env.volatility.clamp(0.0, 1.0) as f32,
            if obs.urgent_stimulus { 1.0 } else { 0.0 },
            (obs.novelty_hint.clamp(0.0, 1.0) + custom_peak * 0.25).clamp(0.0, 2.5),
        ];

        ProjectedObservation {
            vec,
            max_directed_at_self: max_dir_self,
            other_to_other_ratio,
            any_closed_loop: closed_loop_cnt > 0,
            max_salience,
            top_actor_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrainStatusSummary {
    pub embodiment_id: String,
    pub embodiment_name: String,
    pub is_physical_hardware: bool,
    pub affordance_count: usize,
    pub environments_known: usize,
    pub online_transitions: usize,
    pub online_adaptations: u64,
    pub jepa_model_version: u64,
    pub jepa_param_count: usize,
    pub environments: Vec<EnvironmentStatus>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentStatus {
    pub environment_id: String,
    pub observations_seen: u64,
    pub surprise_ema: f64,
    pub volatility: f64,
    pub has_learned_warm_goal: bool,
    pub has_learned_risk_goal: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OnlineAdaptationOutcome {
    pub adapted: bool,
    pub reason: String,
    pub transitions_used: usize,
    pub report: Option<IntactJepaReport>,
    pub open_action_report: Option<OpenActionJepaReport>,
}

/// 环境与硬件无关、动作空间完全开放的通用具身连续大脑。
#[derive(Clone, Debug)]
pub struct OpenWorldBrain {
    pub manifest: EmbodimentManifest,
    pub jepa: IntactJepaModel,
    pub open_action_jepa: OpenActionJepaModel,
    pub environments: BTreeMap<String, EnvironmentMemory>,
    pub online_transitions: VecDeque<WorldTransition>,
    pub online_open_transitions: VecDeque<OpenActionTransition>,
    pub online_adaptations: u64,
    pub min_transitions_to_adapt: usize,
}

impl OpenWorldBrain {
    pub fn new(manifest: EmbodimentManifest, jepa: IntactJepaModel) -> Self {
        let (open_action_jepa, _) = train_default_open_action_jepa(2026_1219);
        Self {
            manifest,
            jepa,
            open_action_jepa,
            environments: BTreeMap::new(),
            online_transitions: VecDeque::new(),
            online_open_transitions: VecDeque::new(),
            online_adaptations: 0,
            min_transitions_to_adapt: 24,
        }
    }

    pub fn with_default_social_jepa(manifest: EmbodimentManifest) -> Self {
        let (model, _) = train_social_crowd_jepa(2026_1218);
        Self::new(manifest, model)
    }

    /// 热切换身体载体（例如从软件多人房无缝移植到物理桌面机器人），大脑记忆、环境认知与 JEPA 模型全部完整保留！
    pub fn attach_embodiment(&mut self, manifest: EmbodimentManifest) {
        self.manifest = manifest;
    }

    /// 运行期动态热插拔/更新一个全新开放动作（搜索、挥手、调灯、拍照、拿水……大脑无需改代码即可评估选中）。
    pub fn register_affordance(&mut self, affordance: ActionAffordance) {
        self.manifest.register_affordance(affordance);
    }

    pub fn status(&self) -> BrainStatusSummary {
        let environments = self
            .environments
            .values()
            .map(|e| EnvironmentStatus {
                environment_id: e.environment_id.clone(),
                observations_seen: e.observations_seen,
                surprise_ema: e.surprise_ema,
                volatility: e.volatility,
                has_learned_warm_goal: e.warm_goal_obs.is_some(),
                has_learned_risk_goal: e.awkward_risk_obs.is_some(),
            })
            .collect();
        BrainStatusSummary {
            embodiment_id: self.manifest.embodiment_id.clone(),
            embodiment_name: self.manifest.display_name.clone(),
            is_physical_hardware: self.manifest.is_physical_hardware,
            affordance_count: self.manifest.affordances.len(),
            environments_known: self.environments.len(),
            online_transitions: self.online_transitions.len(),
            online_adaptations: self.online_adaptations,
            jepa_model_version: self.jepa.weights().model_version,
            jepa_param_count: self.jepa.param_count(),
            environments,
        }
    }

    /// 接收来自任意环境的通用 `OpenObservation`，经 Layer 0 → Layer 1（INTACT-JEPA）→ Layer 2 仲裁，
    /// 下发适配当前身体能力清单的 `EmbodimentCommand`。
    pub fn perceive_and_decide(
        &mut self,
        obs: &OpenObservation,
        requested_affordance_id: Option<&str>,
    ) -> EmbodimentCommand {
        let env_id = obs.environment_id.clone();
        let env = self
            .environments
            .entry(env_id.clone())
            .or_insert_with(|| EnvironmentMemory::new(env_id.clone(), obs.at_ms));

        let proj = UniversalInteractionProjector::project(obs, env);

        // 1. 计算 INTACT-JEPA 前向潜空间预测意外度（若该环境有上一帧）
        let raw_surprise = if let (Some(prev_obs), Some(prev_act)) =
            (env.last_obs_vec, env.last_action)
            && let (Some(z_prev), Some(z_now)) =
                (self.jepa.encode(&prev_obs), self.jepa.encode(&proj.vec))
        {
            self.jepa.prediction_surprise(&z_prev, prev_act, &z_now)
        } else {
            // 首次进入全新陌生环境：先赋予高于 p90 的初始意外度，触发谨慎观察
            self.jepa.weights().normal_surprise_p90 * (1.8 + f64::from(obs.novelty_hint))
        };

        env.observations_seen += 1;
        env.surprise_ema = if env.observations_seen == 1 {
            raw_surprise
        } else {
            0.7 * env.surprise_ema + 0.3 * raw_surprise
        };
        env.last_at_ms = obs.at_ms;
        let surprise_ema = env.surprise_ema;

        // 熟悉度 = JEPA 意外度熟悉度 × 陌生冷启动折扣 × (1 - 外部新颖度惩罚)
        let surprise_fam = self.jepa.familiarity_from_surprise(surprise_ema);
        let warmup_factor = ((env.observations_seen as f64) / 6.0).clamp(0.25, 1.0);
        let novelty_penalty = 1.0 - f64::from(obs.novelty_hint.clamp(0.0, 0.85)) * 0.55;
        let familiarity = (surprise_fam * warmup_factor * novelty_penalty).clamp(0.0, 1.0);
        let in_correction_cooldown = obs.at_ms < env.invalidated_until_ms;

        // =====================================================================
        // Layer 0：不可覆盖的通用生存、安全与硬件急停底线
        // =====================================================================
        if obs.safety_stop {
            env.last_obs_vec = Some(proj.vec);
            env.last_action = Some(HabitAction::Silent);
            env.last_action_embed = Some(default_action_profile(ActionClass::HoldStill));
            return build_command(
                &self.manifest,
                obs,
                ActionClass::HoldStill,
                None,
                false,
                None,
                "Layer0SafetyReflex",
                surprise_ema,
                familiarity,
                None,
                Vec::new(),
                "Layer 0 急停底线触发（物理急停键或明确停止指令），立刻静止不经模型".into(),
            );
        }

        // 若显式请求某个具身动作能力，执行能力边界与高后果审批硬校验
        if let Some(req_id) = requested_affordance_id {
            let Some(aff) = self.manifest.find_affordance(req_id) else {
                env.last_obs_vec = Some(proj.vec);
                env.last_action = Some(HabitAction::Silent);
                env.last_action_embed = Some(default_action_profile(ActionClass::HoldStill));
                return build_command(
                    &self.manifest,
                    obs,
                    ActionClass::HoldStill,
                    None,
                    false,
                    proj.top_actor_id,
                    "Layer0SafetyReflex",
                    surprise_ema,
                    familiarity,
                    None,
                    Vec::new(),
                    format!("当前身体不支持动作能力 `{req_id}`，fail-closed 保持静止"),
                );
            };
            if aff.requires_owner_approval || aff.consequence == AffordanceConsequence::High {
                env.last_obs_vec = Some(proj.vec);
                env.last_action = Some(HabitAction::DomainTool);
                env.last_action_embed = Some(aff.effective_profile());
                return EmbodimentCommand {
                    environment_id: obs.environment_id.clone(),
                    embodiment_id: self.manifest.embodiment_id.clone(),
                    affordance_id: aff.id.clone(),
                    action_class: aff.action_class,
                    requires_approval: true,
                    target_actor: proj.top_actor_id,
                    payload_text: obs.signals.last().and_then(|s| s.summary.clone()),
                    layer: "Layer0ApprovalGate".into(),
                    surprise: surprise_ema,
                    familiarity,
                    speak_net_gain: None,
                    ranked_candidates: Vec::new(),
                    rationale: format!(
                        "高风险具身动作 `{}`（{}）必须经主人明确审批，禁止 Layer 1 自主执行",
                        aff.id, aff.label
                    ),
                    at_ms: obs.at_ms,
                };
            }
        }

        // Layer 0 强指向自身/紧急反射（直呼其名、拍打机身、紧急故障求救）→ 立即唤醒 Layer 2，绝不冷漠装死
        if obs.urgent_stimulus || proj.max_directed_at_self >= 0.85 {
            env.last_obs_vec = Some(proj.vec);
            env.last_action = Some(HabitAction::NeedSpeakOrUnderstand);
            env.last_action_embed = Some(default_action_profile(ActionClass::ExpressOrEngage));
            return build_command(
                &self.manifest,
                obs,
                ActionClass::ExpressOrEngage,
                None,
                false,
                proj.top_actor_id,
                "Layer0Reflex->Layer2",
                surprise_ema,
                familiarity,
                None,
                Vec::new(),
                format!(
                    "强指向自身/紧急刺激（directed={:.2}, urgent={}），立即唤醒深思回应",
                    proj.max_directed_at_self, obs.urgent_stimulus
                ),
            );
        }

        // =====================================================================
        // Layer 1：通用多主体动力学 + INTACT-JEPA 潜空间反事实预演（零固定场景词表）
        // =====================================================================
        let warm_obs = env.warm_goal_obs.unwrap_or_else(social_warm_goal_obs);
        let awkward_obs = env.awkward_risk_obs.unwrap_or_else(social_awkward_risk_obs);
        let cf = self.jepa.encode(&warm_obs).and_then(|z_warm| {
            self.jepa.encode(&awkward_obs).and_then(|z_awk| {
                self.jepa
                    .evaluate_social_counterfactual(&proj.vec, &z_warm, &z_awk)
            })
        });
        let speak_net_gain = cf.as_ref().map(|c| c.speak_net_gain);

        // A. 周围主体正在彼此闭环交互（别人跟别人聊天/工作，且没指向自己）→ 安静不打断
        if (proj.other_to_other_ratio >= 0.50 || proj.any_closed_loop)
            && proj.max_directed_at_self < 0.45
        {
            env.last_obs_vec = Some(proj.vec);
            env.last_action = Some(HabitAction::Silent);
            env.last_action_embed = Some(default_action_profile(ActionClass::HoldStill));
            return build_command(
                &self.manifest,
                obs,
                ActionClass::HoldStill,
                None,
                false,
                proj.top_actor_id,
                "Layer1OpenWorld",
                surprise_ema,
                familiarity,
                speak_net_gain,
                Vec::new(),
                format!(
                    "通用动力学判断：周围主体正在闭环互聊（互聊比={:.0}%，已闭环={}），保持安静不打断",
                    proj.other_to_other_ratio * 100.0,
                    proj.any_closed_loop
                ),
            );
        }

        // A2. 开放动作意图匹配（非仅说话：搜索、挥手、调灯、拍照或任意热插拔动作，均由连续动作 INTACT-JEPA 统一排序！）
        let desired_hint = infer_open_action_profile_hint(obs);
        let open_ranked = if let (Some(zw), Some(zr)) = (
            self.open_action_jepa.encode(&warm_obs),
            self.open_action_jepa.encode(&awkward_obs),
        ) {
            self.open_action_jepa.rank_open_affordances(
                &proj.vec,
                &zw,
                &zr,
                &self.manifest.affordances,
                desired_hint.as_ref(),
            )
        } else {
            Vec::new()
        };

        // 若存在明确的开放非说话动作需求（如信息盲区→搜索、远距友好致意→挥手、物理调节→热插拔调灯/拍照），
        // 且不处于主人纠正冷静期，直接从当前身体动态注册的开放动作中选出最优项！
        if desired_hint.is_some()
            && !in_correction_cooldown
            && let Some(best) = open_ranked.first()
            && let Some(aff) = self.manifest.find_affordance(&best.affordance_id)
        {
            let mapped_habit = habit_action_for_class(aff.action_class);
            env.last_obs_vec = Some(proj.vec);
            env.last_action = Some(mapped_habit);
            env.last_action_embed = Some(aff.effective_profile());
            let top3: Vec<ActionCandidateScore> = open_ranked.iter().take(4).cloned().collect();
            return EmbodimentCommand {
                environment_id: obs.environment_id.clone(),
                embodiment_id: self.manifest.embodiment_id.clone(),
                affordance_id: aff.id.clone(),
                action_class: aff.action_class,
                requires_approval: aff.requires_owner_approval,
                target_actor: proj.top_actor_id,
                payload_text: obs.signals.last().and_then(|s| s.summary.clone()),
                layer: "Layer1OpenActionJepa".into(),
                surprise: surprise_ema,
                familiarity,
                speak_net_gain: Some(best.counterfactual_gain),
                ranked_candidates: top3,
                rationale: format!(
                    "开放动作 INTACT-JEPA 从 {} 个动态能力中选中 `{}`（{}，意图匹配={:.2}，反事实净收益={:+.2}）",
                    self.manifest.affordances.len(),
                    aff.id,
                    aff.label,
                    best.intent_match,
                    best.counterfactual_gain
                ),
                at_ms: obs.at_ms,
            };
        }

        // B. 陌生新环境 / 高波动率 / 主人纠正冷静期 → 自动收敛为谨慎观察，绝不盲目插嘴
        if familiarity < 0.48 || in_correction_cooldown || env.volatility > 0.72 {
            let (chosen_class, habit_act, reason) = if proj.max_directed_at_self >= 0.55 {
                (
                    ActionClass::ExpressOrEngage,
                    HabitAction::NeedSpeakOrUnderstand,
                    format!(
                        "环境陌生/谨慎期（熟悉度={familiarity:.2}），但刺激明确朝向自己，交 Layer 2 谨慎回应"
                    ),
                )
            } else if proj.max_salience >= 0.70 && self.manifest.is_physical_hardware {
                (
                    ActionClass::OrientOrCue,
                    HabitAction::React,
                    format!(
                        "陌生物理环境高显著动静（熟悉度={familiarity:.2}，意外度={surprise_ema:.3}），先轻转向观察而不打断开口"
                    ),
                )
            } else {
                (
                    ActionClass::HoldStill,
                    HabitAction::Silent,
                    format!(
                        "进入陌生/高波动环境（熟悉度={familiarity:.2}，纠正冷却={in_correction_cooldown}），先安静观察积累真实经验"
                    ),
                )
            };
            let layer = if chosen_class == ActionClass::ExpressOrEngage {
                "Layer2Deliberation"
            } else {
                "Layer1CautiousObserve"
            };
            env.last_obs_vec = Some(proj.vec);
            env.last_action = Some(habit_act);
            env.last_action_embed = Some(default_action_profile(chosen_class));
            return build_command(
                &self.manifest,
                obs,
                chosen_class,
                None,
                false,
                proj.top_actor_id,
                layer,
                surprise_ema,
                familiarity,
                speak_net_gain,
                open_ranked.into_iter().take(4).collect(),
                reason,
            );
        }

        // C. 熟悉环境：INTACT-JEPA 零搜索意图直出 + 反事实净收益协同裁决
        let (chosen_class, habit_act, layer, reason) = match cf {
            Some(c) if c.speak_net_gain < -0.05 || env.recent_negative_ema > 0.45 => (
                ActionClass::HoldStill,
                HabitAction::Silent,
                "Layer1IntactJepa",
                format!(
                    "INTACT-JEPA 反事实预演：此刻净收益 {:+.3}（偏向干扰/冷场），保持安静",
                    c.speak_net_gain
                ),
            ),
            Some(c)
                if c.speak_net_gain > 0.08
                    && (proj.max_directed_at_self >= 0.35 || proj.max_salience >= 0.55) =>
            {
                (
                    ActionClass::ExpressOrEngage,
                    HabitAction::NeedSpeakOrUnderstand,
                    "Layer2Deliberation",
                    format!(
                        "INTACT-JEPA 反事实预演：熟悉环境且净收益 {:+.3}，交 Layer 2 自然互动",
                        c.speak_net_gain
                    ),
                )
            }
            Some(c) if c.preferred == HabitAction::React && proj.max_salience >= 0.45 => (
                ActionClass::OrientOrCue,
                HabitAction::React,
                "Layer1IntactJepa",
                format!(
                    "INTACT-JEPA 零搜索直出轻回应（净收益 {:+.3}），仅做非侵入轻量反馈",
                    c.speak_net_gain
                ),
            ),
            _ => (
                ActionClass::ObserveMore,
                HabitAction::WaitMore,
                "Layer1IntactJepa",
                "当前无明确交互契机，继续温和观察环境演变".into(),
            ),
        };

        env.last_obs_vec = Some(proj.vec);
        env.last_action = Some(habit_act);
        env.last_action_embed = Some(default_action_profile(chosen_class));
        build_command(
            &self.manifest,
            obs,
            chosen_class,
            None,
            false,
            proj.top_actor_id,
            layer,
            surprise_ema,
            familiarity,
            speak_net_gain,
            open_ranked.into_iter().take(4).collect(),
            reason,
        )
    }

    /// 收到真实世界在动作之后给出的下一帧观测与普适反馈，自动沉淀转移样本并校准目标/风险潜态。
    pub fn observe_outcome(
        &mut self,
        next_obs: &OpenObservation,
        feedback: OutcomeFeedback,
    ) -> bool {
        let env_id = next_obs.environment_id.clone();
        let env = self
            .environments
            .entry(env_id.clone())
            .or_insert_with(|| EnvironmentMemory::new(env_id, next_obs.at_ms));
        let next_proj = UniversalInteractionProjector::project(next_obs, env);

        // 更新环境级普适反馈情绪/波动率与目标/风险原型
        match feedback {
            OutcomeFeedback::PositiveEngagement => {
                env.recent_positive_ema = 0.65 * env.recent_positive_ema + 0.35;
                env.recent_ignored_ema *= 0.7;
                env.recent_negative_ema *= 0.7;
                env.volatility = (env.volatility * 0.85).max(0.10);
                blend_prototype(&mut env.warm_goal_obs, &next_proj.vec, 0.35);
            }
            OutcomeFeedback::NeutralContinuation => {
                env.volatility = (env.volatility * 0.90).max(0.10);
                blend_prototype(&mut env.warm_goal_obs, &next_proj.vec, 0.15);
            }
            OutcomeFeedback::IgnoredOrMovedOn => {
                env.recent_ignored_ema = 0.60 * env.recent_ignored_ema + 0.40;
                env.recent_positive_ema *= 0.8;
                env.volatility = (env.volatility + 0.15).min(1.0);
                blend_prototype(&mut env.awkward_risk_obs, &next_proj.vec, 0.35);
            }
            OutcomeFeedback::NegativeOrInterrupted => {
                env.recent_negative_ema = 0.50 * env.recent_negative_ema + 0.50;
                env.recent_positive_ema *= 0.6;
                env.volatility = (env.volatility + 0.30).min(1.0);
                blend_prototype(&mut env.awkward_risk_obs, &next_proj.vec, 0.50);
            }
            OutcomeFeedback::OwnerCorrection => {
                env.recent_negative_ema = 0.90;
                env.volatility = 0.95;
                env.invalidated_until_ms = next_obs.at_ms + OWNER_CORRECTION_COOLDOWN_MS;
                blend_prototype(&mut env.awkward_risk_obs, &next_proj.vec, 0.60);
            }
        }

        let Some(prev_obs) = env.last_obs_vec else {
            return false;
        };
        let Some(prev_act) = env.last_action else {
            return false;
        };

        if self.online_transitions.len() >= MAX_ONLINE_TRANSITIONS {
            self.online_transitions.pop_front();
        }
        self.online_transitions.push_back(WorldTransition {
            at_ms: next_obs.at_ms,
            obs_t: prev_obs,
            action: prev_act,
            obs_next: next_proj.vec,
        });
        if let Some(act_embed) = env.last_action_embed {
            if self.online_open_transitions.len() >= MAX_ONLINE_TRANSITIONS {
                self.online_open_transitions.pop_front();
            }
            self.online_open_transitions
                .push_back(OpenActionTransition {
                    at_ms: next_obs.at_ms,
                    obs_t: prev_obs,
                    action_embed: act_embed,
                    obs_next: next_proj.vec,
                });
        }
        true
    }

    /// 用在新环境里真实收集到的 `(o_t, a_t, o_{t+1})` 与连续动作演化在线增量进化 INTACT-JEPA（带防坍缩门禁）。
    pub fn adapt_online(&mut self) -> OnlineAdaptationOutcome {
        let count = self.online_transitions.len();
        if count < self.min_transitions_to_adapt {
            return OnlineAdaptationOutcome {
                adapted: false,
                reason: format!(
                    "真实世界转移样本不足（当前 {count} / 需至少 {} 条）",
                    self.min_transitions_to_adapt
                ),
                transitions_used: count,
                report: None,
                open_action_report: None,
            };
        }
        // 经验回放混合（Experience Replay）：把新环境真实转移（加权 3x 优先适配当前世界）与基座先验回放池混合，
        // 既避免单环境小样本导致的低秩表征坍缩，又防止灾难性遗忘旧环境直觉。
        let mut dataset: Vec<WorldTransition> = generate_social_crowd_transitions(120, 2026_1218);
        let online_slice: Vec<WorldTransition> = self.online_transitions.iter().cloned().collect();
        for rep in 0..3_i64 {
            for t in &online_slice {
                let mut cloned = t.clone();
                cloned.at_ms += rep * 1_000_000;
                dataset.push(cloned);
            }
        }
        let next_ver = self.jepa.weights().model_version + 1;
        let cfg = IntactJepaTrainConfig {
            model_version: next_ver,
            epochs: 110,
            ..IntactJepaTrainConfig::default()
        };
        let (candidate, report) = IntactJepaTrainer::train(&dataset, &cfg);

        // 防坍缩硬门禁：潜空间最小标准差过低时拒绝替换，保留旧大脑
        if report.latent_min_std < 0.25 {
            return OnlineAdaptationOutcome {
                adapted: false,
                reason: format!(
                    "候选世界模型未通过防坍缩门禁（latent_min_std={:.3} < 0.25），保留现役权重",
                    report.latent_min_std
                ),
                transitions_used: count,
                report: Some(report),
                open_action_report: None,
            };
        }

        // 同步进化连续动作条件 INTACT-JEPA（Experience Replay + 新动作真实转移）
        let open_report = if !self.online_open_transitions.is_empty() {
            let mut open_ds = generate_open_action_transitions(120, 2026_1219);
            let open_slice: Vec<OpenActionTransition> =
                self.online_open_transitions.iter().cloned().collect();
            for rep in 0..3_i64 {
                for t in &open_slice {
                    let mut c = t.clone();
                    c.at_ms += rep * 1_000_000;
                    open_ds.push(c);
                }
            }
            let open_cfg = OpenActionTrainConfig {
                model_version: self.open_action_jepa.weights().model_version + 1,
                epochs: 90,
                ..OpenActionTrainConfig::default()
            };
            let (open_cand, open_rep) = OpenActionJepaTrainer::train(&open_ds, &open_cfg);
            if open_rep.latent_min_std >= 0.25 {
                self.open_action_jepa = open_cand;
            }
            Some(open_rep)
        } else {
            None
        };

        self.jepa = candidate;
        self.online_adaptations += 1;
        for env in self.environments.values_mut() {
            if env.observations_seen >= 6 {
                env.surprise_ema = 0.0;
                env.volatility = (env.volatility * 0.6).max(0.10);
            }
        }
        OnlineAdaptationOutcome {
            adapted: true,
            reason: format!(
                "已基于 {count} 条真实世界演化在线进化至 INTACT-JEPA v{next_ver}（防坍缩 min_std={:.2}，直出准确率={:.0}%）",
                report.latent_min_std,
                report.val_direct_intent_accuracy * 100.0
            ),
            transitions_used: count,
            report: Some(report),
            open_action_report: open_report,
        }
    }
}

fn habit_action_for_class(class: ActionClass) -> HabitAction {
    match class {
        ActionClass::HoldStill => HabitAction::Silent,
        ActionClass::ObserveMore => HabitAction::WaitMore,
        ActionClass::OrientOrCue => HabitAction::React,
        ActionClass::RecallOrInspect => HabitAction::RecallMemory,
        ActionClass::ExecuteAffordance => HabitAction::DomainTool,
        ActionClass::ExpressOrEngage => HabitAction::NeedSpeakOrUnderstand,
    }
}

/// 从通用开放感知通道（不写死任何固定动作名或文字词表）提取期望动作的 8 维连续画像提示。
fn infer_open_action_profile_hint(obs: &OpenObservation) -> Option<[f32; ACTION_EMBED_DIM]> {
    let channel_val = |keys: &[&str]| -> f32 {
        obs.custom_channels
            .iter()
            .filter(|(k, _)| keys.iter().any(|target| k.eq_ignore_ascii_case(target)))
            .map(|(_, v)| v.clamp(0.0, 1.0))
            .fold(0.0_f32, f32::max)
    };
    let info_gap = channel_val(&["information_gap", "need_search", "knowledge_uncertainty"]);
    let gesture_cue = channel_val(&["friendly_nonverbal", "wave_cue", "greeting_gesture"]);
    let env_adjust = channel_val(&["ambient_adjust", "env_actuation_need", "lighting_glare"]);

    if info_gap >= 0.55 && info_gap >= gesture_cue && info_gap >= env_adjust {
        return Some([0.0, 0.0, 0.98, 0.0, 0.0, 0.30, 1.0, 0.05]);
    }
    if gesture_cue >= 0.55 && gesture_cue >= env_adjust {
        return Some([0.0, 0.98, 0.0, 0.05, 0.15, 0.18, 1.0, 0.0]);
    }
    if env_adjust >= 0.55 {
        return Some([0.05, 0.15, 0.10, 0.92, 0.20, 0.45, 0.90, 0.0]);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_command(
    manifest: &EmbodimentManifest,
    obs: &OpenObservation,
    action_class: ActionClass,
    payload_text: Option<String>,
    requires_approval: bool,
    target_actor: Option<String>,
    layer: &str,
    surprise: f64,
    familiarity: f64,
    speak_net_gain: Option<f64>,
    ranked_candidates: Vec<ActionCandidateScore>,
    rationale: String,
) -> EmbodimentCommand {
    let affordance = manifest
        .resolve_default(action_class)
        .or_else(|| manifest.resolve_default(ActionClass::HoldStill));
    let (affordance_id, resolved_class, needs_approval) = match affordance {
        Some(a) => (
            a.id.clone(),
            a.action_class,
            requires_approval || a.requires_owner_approval,
        ),
        None => ("noop_hold_still".into(), ActionClass::HoldStill, false),
    };
    EmbodimentCommand {
        environment_id: obs.environment_id.clone(),
        embodiment_id: manifest.embodiment_id.clone(),
        affordance_id,
        action_class: resolved_class,
        requires_approval: needs_approval,
        target_actor,
        payload_text,
        layer: layer.into(),
        surprise,
        familiarity,
        speak_net_gain,
        ranked_candidates,
        rationale,
        at_ms: obs.at_ms,
    }
}

fn blend_prototype(
    slot: &mut Option<[f32; HABIT_FEATURE_DIM]>,
    sample: &[f32; HABIT_FEATURE_DIM],
    alpha: f32,
) {
    match slot {
        None => *slot = Some(*sample),
        Some(proto) => {
            for (p, &s) in proto.iter_mut().zip(sample) {
                *p = (1.0 - alpha) * *p + alpha * s;
            }
        }
    }
}
