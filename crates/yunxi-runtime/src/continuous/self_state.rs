// SPDX-License-Identifier: GPL-3.0-only
//! 跨空间统一的全局自我状态（Global Self State）。
//!
//! 无论在 QQ 群、主人私聊、Minecraft 还是工坊，芸汐只有一份身体、一条时间线与有限的注意力：
//! - 情绪惯性（`MoodInertia`）：真实事件触发、按小时级半衰期回落，自然进入情境卡并有界调节非点名插话门槛；
//! - 作息与精力（`CircadianEnergy`）：按 Asia/Shanghai 昼夜节律 + 发言负荷 + 熬夜债平滑变化；
//! - 今日经历流（`DailyEpisodicStream`）：记录 5–8 条当天真实发生的经历作为自然聊资；
//! - 全局注意力焦点（`AttentionFocus`）：主人私聊/电话或 MC 危险时自动拉宽闲聊群间隔；
//! - 内心便签（`InnerWorkingNotes`）：跨思考保留 3–5 条 ≤50 字短念头，保持连续心理活动。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::{PlatformKind, SpaceId};

const MINUTE_MS: f64 = 60_000.0;
const HOUR_MS: f64 = 60.0 * MINUTE_MS;
const DAY_MS: i64 = 86_400_000;
const SHANGHAI_OFFSET_MIN: i64 = 8 * 60;

pub const MAX_EPISODES: usize = 8;
pub const MAX_WORKING_NOTES: usize = 5;
pub const MAX_NOTE_CHARS: usize = 50;

/// Asia/Shanghai 本地时间分钟数（UTC+8，无夏令时，0..1440）。
pub fn shanghai_minute_of_day(now_ms: i64) -> u16 {
    ((now_ms.div_euclid(60_000) + SHANGHAI_OFFSET_MIN).rem_euclid(1440)) as u16
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoodKind {
    Calm,
    Happy,
    Curious,
    Wistful,
    Tired,
    Shy,
}

impl MoodKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Calm => "平静",
            Self::Happy => "开心",
            Self::Curious => "有点好奇",
            Self::Wistful => "有点小失落",
            Self::Tired => "有点犯困",
            Self::Shy => "有点拘谨",
        }
    }
}

/// 驱动全局自我状态更新的真实世界事件（每条事件至多更新一次）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SelfEvent {
    OwnerWarmReply,
    FriendlyExchange,
    ColdShouldered,
    ToldTooNoisy,
    InterestingTopic { summary: String },
    McIncident { summary: String, scary: bool },
    McAchievement { summary: String },
    WorkshopCompleted { summary: String },
    SpokeExternally { chars: usize },
    LateNightActivity,
}

/// 带小时级半衰期衰减的功能性情绪状态。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MoodInertia {
    /// 愉悦度（`-1.0` 小失落 ~ `+1.0` 开心），半衰期 3 小时。
    pub valence: f64,
    /// 好奇/兴致（`0.0..=1.0`），半衰期 1.5 小时。
    pub curiosity: f64,
    /// 拘谨/警觉（`0.0..=1.0`），半衰期 2 小时。
    pub caution: f64,
    pub updated_at_ms: i64,
}

impl MoodInertia {
    pub fn neutral(now_ms: i64) -> Self {
        Self {
            valence: 0.0,
            curiosity: 0.15,
            caution: 0.10,
            updated_at_ms: now_ms,
        }
    }

    fn decay(val: f64, elapsed_ms: f64, half_life_ms: f64) -> f64 {
        if elapsed_ms <= 0.0 || !elapsed_ms.is_finite() {
            val
        } else {
            val * (-elapsed_ms / half_life_ms).exp2()
        }
    }

    pub fn decayed_at(&self, now_ms: i64) -> (f64, f64, f64) {
        let dt = now_ms.saturating_sub(self.updated_at_ms) as f64;
        let v = Self::decay(self.valence, dt, 3.0 * HOUR_MS).clamp(-1.0, 1.0);
        let cur = Self::decay(self.curiosity, dt, 1.5 * HOUR_MS).clamp(0.0, 1.0);
        let cau = Self::decay(self.caution, dt, 2.0 * HOUR_MS).clamp(0.0, 1.0);
        (v, cur, cau)
    }

    pub fn apply(&mut self, event: &SelfEvent, now_ms: i64) {
        let (mut v, mut cur, mut cau) = self.decayed_at(now_ms);
        match event {
            SelfEvent::OwnerWarmReply => {
                v += 0.35;
                cau *= 0.6;
            }
            SelfEvent::FriendlyExchange => {
                v += 0.18;
                cur += 0.10;
                cau *= 0.8;
            }
            SelfEvent::ColdShouldered => {
                v -= 0.28;
                cau += 0.25;
            }
            SelfEvent::ToldTooNoisy => {
                v -= 0.40;
                cau += 0.50;
                cur *= 0.5;
            }
            SelfEvent::InterestingTopic { .. } => {
                cur += 0.35;
            }
            SelfEvent::McIncident { scary: true, .. } => {
                v -= 0.22;
                cau += 0.30;
            }
            SelfEvent::McIncident { scary: false, .. } => {
                v -= 0.08;
            }
            SelfEvent::McAchievement { .. } | SelfEvent::WorkshopCompleted { .. } => {
                v += 0.25;
                cur += 0.15;
            }
            SelfEvent::SpokeExternally { .. } | SelfEvent::LateNightActivity => {}
        }
        self.valence = v.clamp(-1.0, 1.0);
        self.curiosity = cur.clamp(0.0, 1.0);
        self.caution = cau.clamp(0.0, 1.0);
        self.updated_at_ms = now_ms;
    }

    pub fn dominant_mood(&self, energy: f64, now_ms: i64) -> MoodKind {
        let (v, cur, cau) = self.decayed_at(now_ms);
        if energy < 0.30 {
            MoodKind::Tired
        } else if cau >= 0.45 {
            MoodKind::Shy
        } else if v <= -0.25 {
            MoodKind::Wistful
        } else if v >= 0.30 {
            MoodKind::Happy
        } else if cur >= 0.45 {
            MoodKind::Curious
        } else {
            MoodKind::Calm
        }
    }

    /// 对**非点名群聊插话门槛**的有界偏移（`[-0.12, +0.22]`）。
    /// 正值代表更倾向沉默；负值代表略愿意接话；绝不影响直呼反射或任何硬上限。
    pub fn chime_threshold_shift(&self, energy: f64, now_ms: i64) -> f64 {
        let (v, cur, cau) = self.decayed_at(now_ms);
        let energy_drag = if energy < 0.45 {
            (0.45 - energy) * 0.45
        } else {
            0.0
        };
        let shift =
            0.22 * cau - 0.10 * v.max(0.0) + 0.12 * (-v).max(0.0) - 0.08 * cur + energy_drag;
        shift.clamp(-0.12, 0.22)
    }
}

/// 当天真实发生的一条生活经历。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeItem {
    pub occurred_at_ms: i64,
    pub platform: PlatformKind,
    pub summary: String,
}

/// 跨思考延续的短内心便签（上限 5 条，每条 ≤ 50 字）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingNote {
    pub id: u64,
    pub space_id: Option<SpaceId>,
    pub text: String,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// 全局注意力焦点（真人单线程注意力：高专注场景自然压低其他闲聊群的余光频率）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttentionFocus {
    Idle,
    OwnerDm { until_ms: i64 },
    VoiceCall { until_ms: i64 },
    McDanger { until_ms: i64 },
}

impl AttentionFocus {
    pub fn active_at(&self, now_ms: i64) -> bool {
        match *self {
            Self::Idle => false,
            Self::OwnerDm { until_ms }
            | Self::VoiceCall { until_ms }
            | Self::McDanger { until_ms } => now_ms < until_ms,
        }
    }

    /// 对普通群聊的最小间隔倍率（1.0 ~ 3.5）与额外沉默偏移。
    pub fn casual_group_damping(&self, now_ms: i64) -> (f64, f64) {
        if !self.active_at(now_ms) {
            return (1.0, 0.0);
        }
        match self {
            Self::Idle => (1.0, 0.0),
            Self::OwnerDm { .. } => (3.0, 0.16),
            Self::McDanger { .. } => (3.0, 0.18),
            Self::VoiceCall { .. } => (3.5, 0.25),
        }
    }

    pub fn label(&self, now_ms: i64) -> Option<&'static str> {
        if !self.active_at(now_ms) {
            return None;
        }
        match self {
            Self::Idle => None,
            Self::OwnerDm { .. } => Some("正在和主人私聊"),
            Self::VoiceCall { .. } => Some("正在语音通话中"),
            Self::McDanger { .. } => Some("Minecraft 里正遇到危险"),
        }
    }
}

/// 跨所有空间共享的唯一「芸汐自身状态」。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlobalSelfState {
    pub mood: MoodInertia,
    /// 近期发言负担（按 30 分钟半衰期自然恢复）。
    pub speaking_load: f64,
    pub load_updated_at_ms: i64,
    /// 昨晚熬夜带来的次日犯困债（`0.0..=0.35`，按 12 小时半衰期衰减）。
    pub stayed_up_debt: f64,
    pub debt_updated_at_ms: i64,
    pub focus: AttentionFocus,
    pub episodes: Vec<EpisodeItem>,
    pub notes: Vec<WorkingNote>,
    next_note_id: u64,
}

impl GlobalSelfState {
    pub fn new(now_ms: i64) -> Self {
        Self {
            mood: MoodInertia::neutral(now_ms),
            speaking_load: 0.0,
            load_updated_at_ms: now_ms,
            stayed_up_debt: 0.0,
            debt_updated_at_ms: now_ms,
            focus: AttentionFocus::Idle,
            episodes: Vec::new(),
            notes: Vec::new(),
            next_note_id: 1,
        }
    }

    /// 结合昼夜节律、发言负荷与熬夜债，算出当下精力（`0.0..=1.0`）。
    pub fn energy_at(&self, now_ms: i64) -> f64 {
        let min = shanghai_minute_of_day(now_ms);
        let circadian = match min {
            0..=419 => 0.18,     // 00:00–06:59 深夜睡觉
            420..=539 => 0.55,   // 07:00–08:59 刚醒
            540..=1259 => 0.88,  // 09:00–20:59 白天与晚间活跃
            1260..=1379 => 0.62, // 21:00–22:59 渐松弛
            1380..=1409 => 0.35, // 23:00–23:29 渐困
            _ => 0.22,           // 23:30–23:59 很困
        };
        let load_dt = now_ms.saturating_sub(self.load_updated_at_ms) as f64;
        let load = MoodInertia::decay(self.speaking_load, load_dt, 30.0 * MINUTE_MS);
        let debt_dt = now_ms.saturating_sub(self.debt_updated_at_ms) as f64;
        let debt = MoodInertia::decay(self.stayed_up_debt, debt_dt, 12.0 * HOUR_MS);
        (circadian - (load * 0.05).min(0.28) - debt).clamp(0.08, 1.0)
    }

    pub fn apply_event(&mut self, event: SelfEvent, platform: PlatformKind, now_ms: i64) {
        self.mood.apply(&event, now_ms);
        let min = shanghai_minute_of_day(now_ms);
        if !(5 * 60..23 * 60 + 30).contains(&min) {
            let debt_dt = now_ms.saturating_sub(self.debt_updated_at_ms) as f64;
            let cur = MoodInertia::decay(self.stayed_up_debt, debt_dt, 12.0 * HOUR_MS);
            self.stayed_up_debt = (cur + 0.06).min(0.35);
            self.debt_updated_at_ms = now_ms;
        }
        match event {
            SelfEvent::SpokeExternally { chars } => {
                let dt = now_ms.saturating_sub(self.load_updated_at_ms) as f64;
                let cur = MoodInertia::decay(self.speaking_load, dt, 30.0 * MINUTE_MS);
                let delta = 0.6 + (chars as f64 / 80.0).min(1.0);
                self.speaking_load = (cur + delta).min(8.0);
                self.load_updated_at_ms = now_ms;
            }
            SelfEvent::McIncident { summary, scary } => {
                self.push_episode(platform, summary, now_ms);
                if scary {
                    self.focus = AttentionFocus::McDanger {
                        until_ms: now_ms + 3 * 60_000,
                    };
                }
            }
            SelfEvent::McAchievement { summary }
            | SelfEvent::WorkshopCompleted { summary }
            | SelfEvent::InterestingTopic { summary } => {
                self.push_episode(platform, summary, now_ms);
            }
            SelfEvent::LateNightActivity => {
                let debt_dt = now_ms.saturating_sub(self.debt_updated_at_ms) as f64;
                let cur = MoodInertia::decay(self.stayed_up_debt, debt_dt, 12.0 * HOUR_MS);
                self.stayed_up_debt = (cur + 0.12).min(0.35);
                self.debt_updated_at_ms = now_ms;
            }
            _ => {}
        }
    }

    pub fn push_episode(&mut self, platform: PlatformKind, summary: String, now_ms: i64) {
        let trimmed: String = summary.trim().chars().take(64).collect();
        if trimmed.is_empty() {
            return;
        }
        self.episodes
            .retain(|e| now_ms.saturating_sub(e.occurred_at_ms) < DAY_MS && e.summary != trimmed);
        self.episodes.push(EpisodeItem {
            occurred_at_ms: now_ms,
            platform,
            summary: trimmed,
        });
        if self.episodes.len() > MAX_EPISODES {
            let drain = self.episodes.len() - MAX_EPISODES;
            self.episodes.drain(0..drain);
        }
    }

    pub fn recent_episodes(&self, now_ms: i64) -> Vec<&EpisodeItem> {
        self.episodes
            .iter()
            .filter(|e| now_ms.saturating_sub(e.occurred_at_ms) < DAY_MS)
            .collect()
    }

    pub fn jot_note(
        &mut self,
        space_id: Option<SpaceId>,
        text: &str,
        ttl_ms: i64,
        now_ms: i64,
    ) -> Option<u64> {
        self.prune_notes(now_ms);
        let clean: String = text.trim().chars().take(MAX_NOTE_CHARS).collect();
        if clean.is_empty() {
            return None;
        }
        // 相同念头直接刷新过期时间，不重复堆积。
        if let Some(existing) = self
            .notes
            .iter_mut()
            .find(|n| n.space_id == space_id && n.text == clean)
        {
            existing.expires_at_ms = now_ms.saturating_add(ttl_ms.max(60_000));
            return Some(existing.id);
        }
        let id = self.next_note_id;
        self.next_note_id += 1;
        if self.notes.len() >= MAX_WORKING_NOTES {
            self.notes.remove(0);
        }
        self.notes.push(WorkingNote {
            id,
            space_id,
            text: clean,
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(ttl_ms.max(60_000)),
        });
        Some(id)
    }

    pub fn resolve_note(&mut self, id: u64) -> bool {
        let before = self.notes.len();
        self.notes.retain(|n| n.id != id);
        self.notes.len() < before
    }

    pub fn prune_notes(&mut self, now_ms: i64) {
        self.notes.retain(|n| now_ms < n.expires_at_ms);
    }

    pub fn active_notes(&self, space_id: &SpaceId, now_ms: i64) -> Vec<&WorkingNote> {
        self.notes
            .iter()
            .filter(|n| {
                now_ms < n.expires_at_ms
                    && (n.space_id.is_none() || n.space_id.as_ref() == Some(space_id))
            })
            .collect()
    }

    /// 面向情境卡的一句自然语言当下状态（不暴露干巴巴的浮点权重）。
    pub fn describe_state(&self, now_ms: i64) -> String {
        let energy = self.energy_at(now_ms);
        let mood = self.mood.dominant_mood(energy, now_ms);
        let energy_text = if energy >= 0.72 {
            "精力充沛"
        } else if energy >= 0.48 {
            "状态还行"
        } else if energy >= 0.28 {
            "有点困，回话可以简短些"
        } else {
            "很困了，能不插话就不插话"
        };
        match self.focus.label(now_ms) {
            Some(f) => format!("心情{}｜{}｜{}", mood.label(), energy_text, f),
            None => format!("心情{}｜{}", mood.label(), energy_text),
        }
    }
}
