// SPDX-License-Identifier: GPL-3.0-only
//! 环境与硬件无关的通用具身大脑契约（WP-K：Embodiment-Agnostic Brain Contract）。
//!
//! 设计原则：
//! - **大脑不写死场景，也不写死身体**：Web 多人群、Discord、Minecraft 只是虚拟身体；
//!   桌面机器人、智能音箱、智能眼镜、车载或任意真实物理世界硬件，均实现同一套感知帧与动作能力契约；
//! - **身体决定能做什么（Affordance）**：载体接入时声明 `EmbodimentManifest`（可用模态、动作能力、后果等级与审批门禁）；
//! - **环境反馈普适化（OutcomeFeedback）**：不依赖特定文字词表，而是任何物理/社交世界都存在的普适反馈信号。

use serde::{Deserialize, Serialize};

/// 开放动作通用物理/信息属性嵌入维数：
/// `[0] vocal_or_text_output`（发声/发文字占公共频道）
/// `[1] physical_gesture`（肢体/手势/微表情非语言表达，如挥手/点头/转向）
/// `[2] information_seeking`（主动检索/搜索/查资料/感知探测）
/// `[3] environment_actuation`（改变外部物理或软件状态，如控灯/发PR/操作外设）
/// `[4] social_intrusion`（对周围人的打断/侵入程度）
/// `[5] energy_or_latency_cost`（执行耗时与能耗）
/// `[6] reversibility`（可逆性，1.0=完全可逆）
/// `[7] passive_wait`（按兵不动/静观等待倾向）
pub const ACTION_EMBED_DIM: usize = 8;

/// 默认动作属性向量（按动作大类生成，兼容旧序列化数据）。
pub const fn default_action_profile(class: ActionClass) -> [f32; ACTION_EMBED_DIM] {
    match class {
        ActionClass::HoldStill => [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0],
        ActionClass::ObserveMore => [0.0, 0.05, 0.30, 0.0, 0.0, 0.05, 1.0, 0.85],
        ActionClass::OrientOrCue => [0.0, 0.85, 0.05, 0.0, 0.12, 0.10, 1.0, 0.10],
        ActionClass::RecallOrInspect => [0.0, 0.0, 0.92, 0.0, 0.0, 0.25, 1.0, 0.15],
        ActionClass::ExecuteAffordance => [0.05, 0.15, 0.10, 0.92, 0.35, 0.55, 0.25, 0.0],
        ActionClass::ExpressOrEngage => [0.95, 0.15, 0.05, 0.05, 0.65, 0.35, 0.20, 0.0],
    }
}

fn default_zero_profile() -> [f32; ACTION_EMBED_DIM] {
    [0.0; ACTION_EMBED_DIM]
}

/// 任意载体可上报的感官模态（可扩展）。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalityKind {
    TextStream,
    AudioSpeech,
    VisionScene,
    TouchOrImu,
    ProximityOrRadar,
    SystemTelemetry,
    Custom(String),
}

/// 大脑内部的通用语义动作大类（与具体平台和硬件形态解耦）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    /// 保持安静 / 不打断 / 原地不动（后果 None）
    HoldStill,
    /// 继续倾听 / 观察一会儿再决定（后果 None）
    ObserveMore,
    /// 轻量非侵入反馈：物理上的转头看向声源/点头/微表情，或软件上的轻点表情（后果 Low）
    OrientOrCue,
    /// 内部记忆检索或只读环境巡检（后果 Low）
    RecallOrInspect,
    /// 调用当前身体声明的特定能力/执行器（后果依身体清单动态判定）
    ExecuteAffordance,
    /// 主动开口说话 / 语音播报 / 深度交互（后果 Medium）
    ExpressOrEngage,
}

/// 动作的外部物理/社交后果等级（Layer 0 与 Layer 1 仲裁通用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AffordanceConsequence {
    None = 0,
    Low = 1,
    Medium = 2,
    High = 3,
}

/// 当前身体声明的一项具体动作能力（例如“搜索网页”、“挥手打招呼”、“舵机转向”、“控制智能门锁”）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionAffordance {
    pub id: String,
    pub action_class: ActionClass,
    pub label: String,
    pub consequence: AffordanceConsequence,
    pub reversible: bool,
    pub requires_owner_approval: bool,
    pub max_per_hour: Option<u32>,
    /// 8 维通用开放动作属性嵌入向量（全零时自动按 `action_class` 补全）。
    #[serde(default = "default_zero_profile")]
    pub profile: [f32; ACTION_EMBED_DIM],
}

impl ActionAffordance {
    /// 返回有效的 8 维动作嵌入向量（若调用方未显式填写则回退至大类默认画像）。
    pub fn effective_profile(&self) -> [f32; ACTION_EMBED_DIM] {
        if self.profile.iter().all(|v| v.abs() < 1e-6) {
            default_action_profile(self.action_class)
        } else {
            self.profile
        }
    }
}

/// 任意虚拟或物理身体接入大脑时声明的“身体说明书”。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EmbodimentManifest {
    pub embodiment_id: String,
    pub display_name: String,
    pub is_physical_hardware: bool,
    pub has_hardware_estop: bool,
    pub modalities: Vec<ModalityKind>,
    pub affordances: Vec<ActionAffordance>,
}

impl EmbodimentManifest {
    /// 运行期动态热插拔/更新一个新动作能力（例如突然加装了机械臂挥手、联网搜索、拍照或调光能力）。
    pub fn register_affordance(&mut self, affordance: ActionAffordance) {
        if let Some(slot) = self.affordances.iter_mut().find(|a| a.id == affordance.id) {
            *slot = affordance;
        } else {
            self.affordances.push(affordance);
        }
    }

    /// 查找当前身体支持某一语义动作大类的默认能力（优先挑无需审批、低后果的项）。
    pub fn resolve_default(&self, class: ActionClass) -> Option<&ActionAffordance> {
        self.affordances
            .iter()
            .filter(|a| a.action_class == class && !a.requires_owner_approval)
            .min_by_key(|a| a.consequence)
            .or_else(|| self.affordances.iter().find(|a| a.action_class == class))
    }

    pub fn find_affordance(&self, id: &str) -> Option<&ActionAffordance> {
        self.affordances.iter().find(|a| a.id == id)
    }

    /// 预设身体 1：软件多人群聊虚拟身体（含静观、等待、轻表情、记忆、联网搜索、短句发言）。
    pub fn virtual_social_room(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            embodiment_id: id.into(),
            display_name: name.into(),
            is_physical_hardware: false,
            has_hardware_estop: false,
            modalities: vec![ModalityKind::TextStream, ModalityKind::SystemTelemetry],
            affordances: vec![
                ActionAffordance {
                    id: "stay_quiet".into(),
                    action_class: ActionClass::HoldStill,
                    label: "保持安静围观".into(),
                    consequence: AffordanceConsequence::None,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: None,
                    profile: default_action_profile(ActionClass::HoldStill),
                },
                ActionAffordance {
                    id: "wait_context".into(),
                    action_class: ActionClass::ObserveMore,
                    label: "再看几秒上下文".into(),
                    consequence: AffordanceConsequence::None,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: None,
                    profile: default_action_profile(ActionClass::ObserveMore),
                },
                ActionAffordance {
                    id: "send_reaction".into(),
                    action_class: ActionClass::OrientOrCue,
                    label: "轻点表情回应".into(),
                    consequence: AffordanceConsequence::Low,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: Some(30),
                    profile: [0.0, 0.80, 0.0, 0.0, 0.12, 0.05, 1.0, 0.10],
                },
                ActionAffordance {
                    id: "search_web".into(),
                    action_class: ActionClass::RecallOrInspect,
                    label: "静默联网搜索查证资料".into(),
                    consequence: AffordanceConsequence::Low,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: Some(40),
                    profile: [0.0, 0.0, 0.98, 0.0, 0.0, 0.30, 1.0, 0.05],
                },
                ActionAffordance {
                    id: "recall_memory".into(),
                    action_class: ActionClass::RecallOrInspect,
                    label: "内部翻历史记忆".into(),
                    consequence: AffordanceConsequence::Low,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: None,
                    profile: [0.0, 0.0, 0.80, 0.0, 0.0, 0.10, 1.0, 0.20],
                },
                ActionAffordance {
                    id: "send_short_message".into(),
                    action_class: ActionClass::ExpressOrEngage,
                    label: "发送自然短句".into(),
                    consequence: AffordanceConsequence::Medium,
                    reversible: false,
                    requires_owner_approval: false,
                    max_per_hour: Some(20),
                    profile: default_action_profile(ActionClass::ExpressOrEngage),
                },
            ],
        }
    }

    /// 预设身体 2：真实物理桌面伴侣机器人身体（含静听、观察、转向眨眼、挥手打招呼、联网搜索、语音开口、智能家居外设）。
    pub fn desktop_companion_robot(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            embodiment_id: id.into(),
            display_name: name.into(),
            is_physical_hardware: true,
            has_hardware_estop: true,
            modalities: vec![
                ModalityKind::AudioSpeech,
                ModalityKind::VisionScene,
                ModalityKind::TouchOrImu,
                ModalityKind::ProximityOrRadar,
            ],
            affordances: vec![
                ActionAffordance {
                    id: "idle_listen".into(),
                    action_class: ActionClass::HoldStill,
                    label: "安静待机倾听".into(),
                    consequence: AffordanceConsequence::None,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: None,
                    profile: default_action_profile(ActionClass::HoldStill),
                },
                ActionAffordance {
                    id: "keep_observing".into(),
                    action_class: ActionClass::ObserveMore,
                    label: "继续观察周围动态".into(),
                    consequence: AffordanceConsequence::None,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: None,
                    profile: default_action_profile(ActionClass::ObserveMore),
                },
                ActionAffordance {
                    id: "orient_head_and_blink".into(),
                    action_class: ActionClass::OrientOrCue,
                    label: "舵机转向声源并轻眨眼/点头".into(),
                    consequence: AffordanceConsequence::Low,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: Some(60),
                    profile: [0.0, 0.72, 0.25, 0.0, 0.08, 0.12, 1.0, 0.15],
                },
                ActionAffordance {
                    id: "wave_hand".into(),
                    action_class: ActionClass::OrientOrCue,
                    label: "抬起小手友好挥手打招呼".into(),
                    consequence: AffordanceConsequence::Low,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: Some(40),
                    profile: [0.0, 0.98, 0.0, 0.05, 0.15, 0.18, 1.0, 0.0],
                },
                ActionAffordance {
                    id: "search_web".into(),
                    action_class: ActionClass::RecallOrInspect,
                    label: "静默联网搜索查证信息".into(),
                    consequence: AffordanceConsequence::Low,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: Some(40),
                    profile: [0.0, 0.0, 0.98, 0.0, 0.0, 0.30, 1.0, 0.05],
                },
                ActionAffordance {
                    id: "inspect_scene_memory".into(),
                    action_class: ActionClass::RecallOrInspect,
                    label: "核对环境记忆与当前传感器".into(),
                    consequence: AffordanceConsequence::Low,
                    reversible: true,
                    requires_owner_approval: false,
                    max_per_hour: None,
                    profile: [0.0, 0.0, 0.78, 0.0, 0.0, 0.10, 1.0, 0.20],
                },
                ActionAffordance {
                    id: "speak_tts".into(),
                    action_class: ActionClass::ExpressOrEngage,
                    label: "通过扬声器自然开口说话".into(),
                    consequence: AffordanceConsequence::Medium,
                    reversible: false,
                    requires_owner_approval: false,
                    max_per_hour: Some(25),
                    profile: default_action_profile(ActionClass::ExpressOrEngage),
                },
                ActionAffordance {
                    id: "actuate_smart_home".into(),
                    action_class: ActionClass::ExecuteAffordance,
                    label: "控制物理外设/智能家居设备".into(),
                    consequence: AffordanceConsequence::High,
                    reversible: false,
                    requires_owner_approval: true,
                    max_per_hour: Some(10),
                    profile: default_action_profile(ActionClass::ExecuteAffordance),
                },
            ],
        }
    }
}

/// 开放世界中的单条“周围主体信号”（不假设文字聊天，同样适用物理世界人声、目光、触摸、动作）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActorSignal {
    pub actor_id: String,
    pub actor_label: String,
    pub modality: ModalityKind,
    /// 该信号指向芸汐自身的概率/强度（`0.0..=1.0`；如面对她说话/直呼其名/轻拍机身接近 1.0，路人自言自语接近 0.0）。
    pub directed_at_self: f32,
    /// 若明显指向另一个主体（如 A 转头对 B 说话、或在群里回复某人），填对方 `actor_id`。
    pub directed_at_other: Option<String>,
    /// 信号物理/情绪强度（`0.0..=1.0`，例如音量/急促度/触摸力度）。
    pub intensity: f32,
    /// 相对背景噪声的新颖显著度（`0.0..=1.0`）。
    pub salience: f32,
    /// 是否是芸汐自己的行为回显。
    pub is_self: bool,
    /// 该信号是否标志着前一个话题/请求已被其他主体闭环解决（如客厅里有人已经回答了提问）。
    pub closed_loop: bool,
    /// 可选的人类可读摘要（如 ASR 转写、视觉描述、文本内容；Layer 1 不依赖其中固定词表）。
    pub summary: Option<String>,
    pub at_ms: i64,
}

/// 统一开放世界感知帧：大脑从任意环境（物理客厅、办公室、户外、任意线上社区）看到的同一结构。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenObservation {
    /// 任意环境标识（例如 `"env:home:living_room"`、`"env:office:desk"`、`"room:crowd-lobby"`）。
    pub environment_id: String,
    pub at_ms: i64,
    pub signals: Vec<ActorSignal>,
    /// 环境总体活跃度/喧闹度（`0.0..=1.0`，如背景噪音、同时说话人数、消息流速）。
    pub ambient_activity: f32,
    /// 当前可感知到的周围主体总数（房间里的人数或在线活跃人数）。
    pub actor_count: u32,
    /// 感知端上报的场景变化/新颖度提示（`0.0..=1.0`，例如刚换了新房间/新光照/陌生人群）。
    pub novelty_hint: f32,
    /// 自身精力/电量余量（`0.0..=1.0`）。
    pub self_energy: f32,
    /// 是否存在紧急刺激（如跌倒碰撞、火警/服务宕机、明确求救）。
    pub urgent_stimulus: bool,
    /// Layer 0 硬件/软件急停信号（物理按钮/语音喊停）：永远最高优先、不可覆盖。
    pub safety_stop: bool,
    /// 任意自定义连续传感器通道（如温度、电量、光照、心率等，键名开放）。
    #[serde(default)]
    pub custom_channels: Vec<(String, f32)>,
}

/// 行动发出后真实世界给出的普适反馈（用于在线自监督演化 INTACT-JEPA，零硬编码词表）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeFeedback {
    /// 对方接话/微笑/注视/任务成功 → 正向强化
    PositiveEngagement,
    /// 环境平静自然继续（例如选择闭嘴后大家聊得很顺）→ 稳态确认
    NeutralContinuation,
    /// 发出动作后无人理会/立刻转头聊别的 → 提示刚才多嘴了
    IgnoredOrMovedOn,
    /// 被打断/嫌吵/物理避让/操作失败 → 强负反馈
    NegativeOrInterrupted,
    /// 主人明确纠正 → 立即使当前环境习惯失效、退回谨慎模式
    OwnerCorrection,
}

/// 单个候选开放动作的透明评分（用于实时解释为何选了“搜索/挥手/静观/调光/说话”而非其他动作）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionCandidateScore {
    pub affordance_id: String,
    pub label: String,
    pub intent_match: f64,
    pub counterfactual_gain: f64,
    pub total_score: f64,
}

/// 大脑下发给当前身体的统一动作指令。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EmbodimentCommand {
    /// 反馈必须回传原始决定 ID 和执行结果，不能靠最新环境猜测。
    #[serde(default)]
    pub decision_id: String,
    pub environment_id: String,
    pub embodiment_id: String,
    pub affordance_id: String,
    pub action_class: ActionClass,
    pub requires_approval: bool,
    pub target_actor: Option<String>,
    pub payload_text: Option<String>,
    pub layer: String,
    pub surprise: f64,
    pub familiarity: f64,
    pub speak_net_gain: Option<f64>,
    #[serde(default)]
    pub ranked_candidates: Vec<ActionCandidateScore>,
    pub rationale: String,
    pub at_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embodiment_manifest_resolves_virtual_and_physical_affordances_cleanly() {
        let web = EmbodimentManifest::virtual_social_room("body:web", "网页多人房");
        let robot = EmbodimentManifest::desktop_companion_robot("body:deskbot-1", "桌面伴侣芸汐");

        assert_eq!(
            web.resolve_default(ActionClass::OrientOrCue)
                .map(|a| a.id.as_str()),
            Some("send_reaction")
        );
        assert_eq!(
            robot
                .resolve_default(ActionClass::OrientOrCue)
                .map(|a| a.id.as_str()),
            Some("orient_head_and_blink")
        );
        assert!(robot.has_hardware_estop);
        assert!(
            robot.find_affordance("actuate_smart_home").is_some_and(
                |a| a.requires_owner_approval && a.consequence == AffordanceConsequence::High
            )
        );
    }
}
