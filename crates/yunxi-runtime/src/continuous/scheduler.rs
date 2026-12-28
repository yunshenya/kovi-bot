// SPDX-License-Identifier: GPL-3.0-only
//! 连续感知调度器：仅三类反射 + 快瞥一眼语义门 + 防抖/冷却/空闲推进。

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use yunxi_contracts::identity::{
    FamiliarityTier, Principal, PrincipalRole, RelationshipStore, Space, SpaceId, SpaceKind,
};

use super::self_state::GlobalSelfState;
use super::social_crowd::is_low_value_filler_text;

const HOUR_MS: i64 = 3_600_000;
const MAX_RECENT_LINES: usize = 24;

/// 严格限定的三类反射，之外没有（新增反射须改 v2.1 文档）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReflexKind {
    DirectAddress,
    OwnerDirectMessage,
    SafetyStopOrRevoke,
}

/// 推动连续环运转的统一世界观测事件。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PerceptionEvent {
    Message {
        space_id: SpaceId,
        principal: Principal,
        text: String,
        mentioned_self: bool,
        quoted_self: bool,
        has_media: bool,
        occurred_at_ms: i64,
    },
    PresenceChanged {
        space_id: SpaceId,
        summary: String,
        occurred_at_ms: i64,
    },
    ActionReceipt {
        space_id: SpaceId,
        action_id: u64,
        ok: bool,
        detail: String,
        occurred_at_ms: i64,
    },
    McTick {
        space_id: SpaceId,
        hp: u8,
        food: u8,
        danger: bool,
        summary: String,
        goal_progress: Option<String>,
        occurred_at_ms: i64,
    },
    GoalDue {
        space_id: SpaceId,
        goal_summary: String,
        occurred_at_ms: i64,
    },
    /// 主人明确纠正：立即让相关空间/线索的自主习惯与程序性记忆缓存失效（非第四类反射）。
    OwnerCorrection {
        space_id: Option<SpaceId>,
        cue_tag: Option<String>,
        reason: String,
        occurred_at_ms: i64,
    },
    EmergencyStop {
        reason: String,
        occurred_at_ms: i64,
    },
    RevokeGrant {
        grant_id: String,
        occurred_at_ms: i64,
    },
}

impl PerceptionEvent {
    pub fn occurred_at_ms(&self) -> i64 {
        match self {
            Self::Message { occurred_at_ms, .. }
            | Self::PresenceChanged { occurred_at_ms, .. }
            | Self::ActionReceipt { occurred_at_ms, .. }
            | Self::McTick { occurred_at_ms, .. }
            | Self::GoalDue { occurred_at_ms, .. }
            | Self::OwnerCorrection { occurred_at_ms, .. }
            | Self::EmergencyStop { occurred_at_ms, .. }
            | Self::RevokeGrant { occurred_at_ms, .. } => *occurred_at_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerReason {
    Reflex(ReflexKind),
    GlanceEngaged(String),
    HabitEscalated { rule: u8, detail: String },
    McStateDiff(String),
    GoalDue(String),
    IdleOpenGoal,
    ActionReceipt(String),
}

impl TriggerReason {
    pub fn is_direct_reflex(&self) -> bool {
        matches!(
            self,
            Self::Reflex(ReflexKind::DirectAddress | ReflexKind::OwnerDirectMessage)
        )
    }

    pub fn label(&self) -> String {
        match self {
            Self::Reflex(ReflexKind::DirectAddress) => "反射：被直接点名或引用".into(),
            Self::Reflex(ReflexKind::OwnerDirectMessage) => "反射：主人发来私聊".into(),
            Self::Reflex(ReflexKind::SafetyStopOrRevoke) => "反射：安全停止或撤权".into(),
            Self::GlanceEngaged(why) => format!("瞥见值得参与：{why}"),
            Self::HabitEscalated { rule, detail } => {
                format!("三层仲裁(规则{rule})升级深思：{detail}")
            }
            Self::McStateDiff(why) => format!("游戏状态变化：{why}"),
            Self::GoalDue(goal) => format!("未结目标到期：{goal}"),
            Self::IdleOpenGoal => "空闲推进未结目标".into(),
            Self::ActionReceipt(detail) => format!("动作回执：{detail}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerConfig {
    pub reflex_delay_ms: i64,
    pub quiet_debounce_ms: i64,
    pub active_debounce_ms: i64,
    pub min_think_gap_ms: i64,
    pub max_thinks_per_hour: u32,
    pub idle_goal_interval_ms: i64,
    pub quiet_streak_relaxed_min_ms: i64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            reflex_delay_ms: 400,
            quiet_debounce_ms: 2_000,
            active_debounce_ms: 5_000,
            min_think_gap_ms: 15_000,
            max_thinks_per_hour: 20,
            idle_goal_interval_ms: 30 * 60_000,
            quiet_streak_relaxed_min_ms: 3 * 60_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecentLine {
    pub seq: u64,
    pub occurred_at_ms: i64,
    pub speaker: String,
    /// 仅真实发言行有稳定主体。旧快照和系统行不参与跨行归并。
    #[serde(default)]
    pub speaker_id: Option<yunxi_contracts::identity::PrincipalId>,
    pub is_self: bool,
    pub text: String,
    /// 只记录入站时是否带附件。旧快照缺失该观测时按纯文字处理。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_media: bool,
    #[serde(default)]
    pub mentioned_self: bool,
    #[serde(default)]
    pub quoted_self: bool,
}

impl RecentLine {
    /// 名字可重复也可更改。没有身份的旧行只和自己相等。
    pub fn speaker_key(&self) -> String {
        if self.is_self {
            return "self".into();
        }
        self.speaker_id
            .as_ref()
            .map(|id| format!("principal:{}", id.0))
            .unwrap_or_else(|| format!("line:{}", self.seq))
    }
}

pub const FRAGMENT_WAIT_MS: i64 = 18_000;

/// 单个空间的现场状态（不含全局自我状态，绝不随时间无限增长）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpaceRuntimeState {
    pub space: Space,
    pub recent_lines: VecDeque<RecentLine>,
    pub visible_peers: Vec<Principal>,
    pub last_actor: Option<Principal>,
    pub next_seq: u64,
    /// 程序自动推进的已读水位，无需模型操心 `throughSeq`。
    pub seen_watermark: u64,
    /// 每次收到新的非自身入站消息时递增，用于异步长耗时思考的「过时上下文围栏」。
    pub event_version: u64,
    pub last_think_at_ms: Option<i64>,
    pub pending_due_at_ms: Option<i64>,
    pub pending_trigger: Option<TriggerReason>,
    pub think_timestamps: VecDeque<i64>,
    pub unaddressed_speak_timestamps: VecDeque<i64>,
    pub unanswered_outreach_streak: u32,
    pub last_self_speak_ms: Option<i64>,
    pub waiting_reply_from: Option<yunxi_contracts::identity::PrincipalId>,
    pub open_goal: Option<String>,
    pub quiet_streak: u32,
}

impl SpaceRuntimeState {
    pub fn new(space: Space) -> Self {
        Self {
            space,
            recent_lines: VecDeque::new(),
            visible_peers: Vec::new(),
            last_actor: None,
            next_seq: 1,
            seen_watermark: 0,
            event_version: 0,
            last_think_at_ms: None,
            pending_due_at_ms: None,
            pending_trigger: None,
            think_timestamps: VecDeque::new(),
            unaddressed_speak_timestamps: VecDeque::new(),
            unanswered_outreach_streak: 0,
            last_self_speak_ms: None,
            waiting_reply_from: None,
            open_goal: None,
            quiet_streak: 0,
        }
    }

    pub fn push_line(&mut self, speaker: String, is_self: bool, text: String, occurred_at_ms: i64) {
        self.push_line_with_address(speaker, is_self, text, false, false, occurred_at_ms);
    }

    pub fn push_line_with_address(
        &mut self,
        speaker: String,
        is_self: bool,
        text: String,
        mentioned_self: bool,
        quoted_self: bool,
        occurred_at_ms: i64,
    ) {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.recent_lines.len() >= MAX_RECENT_LINES {
            self.recent_lines.pop_front();
        }
        self.recent_lines.push_back(RecentLine {
            seq,
            occurred_at_ms,
            speaker,
            speaker_id: None,
            is_self,
            text,
            has_media: false,
            mentioned_self,
            quoted_self,
        });
    }

    pub fn note_peer(&mut self, principal: Principal) {
        self.last_actor = Some(principal.clone());
        if let Some(pos) = self.visible_peers.iter().position(|p| p.id == principal.id) {
            self.visible_peers.remove(pos);
        }
        self.visible_peers.insert(0, principal);
        self.visible_peers.truncate(8);
    }

    pub fn recent_compressed_lines(&self, limit: usize) -> Vec<String> {
        let len = self.recent_lines.len();
        let skip = len.saturating_sub(limit);
        self.recent_lines
            .iter()
            .skip(skip)
            .map(|l| {
                let tag = if l.is_self { "我" } else { l.speaker.as_str() };
                format!("{tag}: {}", l.text)
            })
            .collect()
    }

    pub fn unread_lines(&self) -> Vec<&RecentLine> {
        self.recent_lines
            .iter()
            .filter(|l| !l.is_self && l.seq > self.seen_watermark)
            .collect()
    }

    /// 只合并本房间最后一位发言人的连续未读片段，绝不用显示名猜身份。
    pub fn pending_message(&self) -> (String, usize) {
        let mut lines = self
            .recent_lines
            .iter()
            .rev()
            .take_while(|l| !l.is_self && l.seq > self.seen_watermark);
        let Some(last) = lines.next() else {
            return (String::new(), 0);
        };
        let mut parts = vec![last.text.trim()];
        if let Some(id) = &last.speaker_id {
            for line in lines.take_while(|l| l.speaker_id.as_ref() == Some(id)) {
                parts.push(line.text.trim());
            }
        }
        parts.reverse();
        (parts.join(" "), parts.len())
    }

    pub fn advance_watermark(&mut self) {
        if let Some(last) = self.recent_lines.back() {
            self.seen_watermark = self.seen_watermark.max(last.seq);
        }
    }

    pub fn prune_hourly(&mut self, now_ms: i64) {
        while let Some(&front) = self.think_timestamps.front() {
            if now_ms - front >= HOUR_MS {
                self.think_timestamps.pop_front();
            } else {
                break;
            }
        }
        while let Some(&front) = self.unaddressed_speak_timestamps.front() {
            if now_ms - front >= HOUR_MS {
                self.unaddressed_speak_timestamps.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn thinks_last_hour(&self) -> u32 {
        self.think_timestamps.len() as u32
    }

    pub fn unaddressed_speaks_last_hour(&self) -> u32 {
        self.unaddressed_speak_timestamps.len() as u32
    }

    /// 连续 3 次空闲无新信息后，放宽空闲检查间隔到 3–5 分钟。
    pub fn next_idle_gap_ms(&self, cfg: &SchedulerConfig) -> i64 {
        if self.quiet_streak >= 3 {
            cfg.quiet_streak_relaxed_min_ms
                .max(cfg.idle_goal_interval_ms)
        } else {
            cfg.idle_goal_interval_ms
        }
    }
}

/// 快瞥一眼（Fast Glance）的裁决结果。
#[derive(Clone, Debug, PartialEq)]
pub enum GlanceVerdict {
    Ignore { reason: String },
    WaitMore { wait_ms: i64, reason: String },
    Engage { score: f64, reason: String },
}

/// 快瞥一眼门接口：生产可接便宜快模型，离线/默认用语义+关系+情绪规则门。
pub trait GlanceGate {
    fn glance(
        &self,
        space_state: &SpaceRuntimeState,
        self_state: &GlobalSelfState,
        relationships: &RelationshipStore,
        now_ms: i64,
    ) -> GlanceVerdict;
}

/// 默认快瞥一眼实现：识别碎句未说完（先等再看）、结合情绪/精力/注意力焦点与关系温度决策。
#[derive(Clone, Debug, Default)]
pub struct SemanticRuleGlance;

impl SemanticRuleGlance {
    pub fn looks_dangling(text: &str) -> bool {
        let t = text.trim();
        if t.is_empty() {
            return false;
        }
        const PREFIXES: &[&str] = &[
            "等一下",
            "等等",
            "我跟你说",
            "我跟你讲",
            "你知道吗",
            "对了",
            "还有",
            "然后",
            "但是",
            "就是",
            "那个",
            "先说好",
        ];
        if PREFIXES.iter().any(|p| t == *p || t.ends_with(p)) {
            return true;
        }
        t.ends_with(['，', ',', '：', ':'])
            || t.ends_with("...")
            || t.ends_with('…')
            || t.ends_with("——")
    }

    pub fn is_low_value_filler(text: &str) -> bool {
        is_low_value_filler_text(text)
    }
}

impl GlanceGate for SemanticRuleGlance {
    fn glance(
        &self,
        space_state: &SpaceRuntimeState,
        self_state: &GlobalSelfState,
        relationships: &RelationshipStore,
        now_ms: i64,
    ) -> GlanceVerdict {
        let unread = space_state.unread_lines();
        if unread.is_empty() {
            return GlanceVerdict::Ignore {
                reason: "没有未读新消息".into(),
            };
        }
        let latest = unread.last().expect("non-empty unread");

        // 1. 对方明显话没说完：不抢话、不耗慢思考，先顺延等待。
        if Self::looks_dangling(&latest.text) {
            return GlanceVerdict::WaitMore {
                wait_ms: 8_000,
                reason: "对方话还没说完".into(),
            };
        }

        // 2. 整个未读窗口全是纯附和/水群短词才安静看过去（防止尾句「哈哈」误杀前句提问）。
        if unread.iter().all(|l| Self::is_low_value_filler(&l.text)) {
            return GlanceVerdict::Ignore {
                reason: "纯附和短句，安静看过去".into(),
            };
        }

        // 3. 结合整个未读窗口语境相关度、关系熟络度、当前精力情绪与注意力焦点打分。
        let mut score = 0.20;
        let has_question = unread
            .iter()
            .any(|l| l.text.contains('?') || l.text.contains('？'));
        let has_substantive = unread.iter().any(|l| l.text.trim().chars().count() >= 10);
        // 话题亲和度由动态内心笔记与近期经历驱动（彻底移除写死“成都/新都/MC”词表）
        let has_affinity = unread.iter().any(|l| {
            let txt = l.text.trim();
            self_state
                .notes
                .iter()
                .any(|n| has_shared_bigram(txt, &n.text))
                || self_state
                    .episodes
                    .iter()
                    .any(|e| has_shared_bigram(txt, &e.summary))
        });
        if has_question {
            score += 0.25;
        }
        if has_substantive {
            score += 0.12;
        }
        if has_affinity {
            score += 0.25;
        }
        // 最近有来有回的对话延续感
        if space_state
            .last_self_speak_ms
            .is_some_and(|t| now_ms - t <= 3 * 60_000)
        {
            score += 0.22;
        }

        if let Some(actor) = &space_state.last_actor {
            if actor.role == PrincipalRole::Owner {
                score += 0.22;
            } else if let Some(rel) = relationships.get(&actor.id) {
                match rel.tier_at(actor.role, now_ms) {
                    FamiliarityTier::Close => score += 0.20,
                    FamiliarityTier::Friendly => score += 0.10,
                    FamiliarityTier::Acquaintance => score += 0.03,
                    FamiliarityTier::Stranger => score -= 0.08,
                    FamiliarityTier::Owner => score += 0.22,
                }
            } else {
                score -= 0.08; // 陌生人慢热克制
            }
        }

        // 情绪惯性、精力与全局注意力焦点调节沉默门槛（绝不触碰硬上限）。
        let energy = self_state.energy_at(now_ms);
        let mood_shift = self_state.mood.chime_threshold_shift(energy, now_ms);
        let (_, focus_shift) = if space_state.space.kind == SpaceKind::Group {
            self_state.focus.casual_group_damping(now_ms)
        } else {
            (1.0, 0.0)
        };
        let threshold = (0.55 + mood_shift + focus_shift).clamp(0.40, 0.92);

        if score >= threshold {
            GlanceVerdict::Engage {
                score,
                reason: format!("语义与关系相关度 {score:.2} ≥ 门槛 {threshold:.2}"),
            }
        } else {
            GlanceVerdict::Ignore {
                reason: format!("保持沉默（相关度 {score:.2} < 门槛 {threshold:.2}）"),
            }
        }
    }
}

fn has_shared_bigram(a: &str, b: &str) -> bool {
    let ca: Vec<char> = a.chars().filter(|c| !c.is_whitespace()).collect();
    let cb: Vec<char> = b.chars().filter(|c| !c.is_whitespace()).collect();
    if ca.len() < 2 || cb.len() < 2 {
        return false;
    }
    for wa in ca.windows(2) {
        if cb.windows(2).any(|wb| wb == wa) {
            return true;
        }
    }
    false
}
