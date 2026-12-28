// SPDX-License-Identifier: GPL-3.0-only
//! QQ 主人和普通好友共用的私聊交接。身份、已确认的发送和配额仍由运行时判定。
//! 模型只在留白、继续听和请求理解之间分配概率，不直接取得发送或工具权限。
mod network;

use super::habit::{HabitFeatures, HabitOutput, MAX_TURN_SEQ};
use super::scheduler::{RecentLine, SpaceRuntimeState};
use network::{Network, Turn};
use yunxi_contracts::identity::{PlatformKind, PrincipalRole, SpaceKind};

pub(super) struct PrivateTurn<'a> {
    state: &'a SpaceRuntimeState,
    last: &'a RecentLine,
}

impl<'a> PrivateTurn<'a> {
    pub(super) fn read(state: &'a SpaceRuntimeState) -> Option<Self> {
        if state.space.kind != SpaceKind::DirectMessage || state.space.platform != PlatformKind::Qq
        {
            return None;
        }
        let actor = state.last_actor.as_ref()?;
        let last = state.recent_lines.back()?;
        if !matches!(actor.role, PrincipalRole::Peer | PrincipalRole::Owner)
            || last.is_self
            || last.speaker_id.as_ref() != Some(&actor.id)
            || last.seq <= state.seen_watermark
        {
            return None;
        }
        Some(Self { state, last })
    }

    /// 历史对账也会更新 last_self_speak_ms。只在当前可见对话里已有答复时放宽最小间隔。
    pub(super) fn answered_since(&self, thought_ms: i64) -> bool {
        let mut history = self
            .state
            .recent_lines
            .iter()
            .rev()
            .skip_while(|line| !line.is_self && line.speaker_id == self.last.speaker_id);
        matches!((history.next(), history.next()), (Some(reply), Some(prev))
            if reply.is_self && reply.occurred_at_ms >= thought_ms
                && !prev.is_self && prev.speaker_id == self.last.speaker_id)
    }

    fn history(&self) -> Vec<Turn<'a>> {
        let mut rows: Vec<&RecentLine> = Vec::with_capacity(MAX_TURN_SEQ);
        for line in self.state.recent_lines.iter().rev().take(MAX_TURN_SEQ + 1) {
            if !line.is_self && line.speaker_id != self.last.speaker_id {
                // 旧快照缺少身份或发生换绑。连同答给旧主体的话一并隔离。
                while rows.last().is_some_and(|r| r.is_self) {
                    rows.pop();
                }
                break;
            }
            if rows.len() == MAX_TURN_SEQ {
                break;
            }
            rows.push(line);
        }
        let mut previous = None;
        rows.into_iter()
            .rev()
            .map(|line| {
                let prev = previous
                    .replace(line.occurred_at_ms)
                    .unwrap_or(line.occurred_at_ms);
                Turn {
                    text: &line.text,
                    me: line.is_self,
                    unread: !line.is_self && line.seq > self.state.seen_watermark,
                    gap_ms: line.occurred_at_ms.saturating_sub(prev),
                    has_media: line.has_media,
                }
            })
            .collect()
    }

    pub(super) fn evaluate(&self, f: &HabitFeatures, now_ms: i64) -> Option<HabitOutput> {
        // 庆祝沿用原有具备表情载荷的策略，私聊三分类器不能凭空构造载荷。
        if f.window_has_reactable_cheer {
            return None;
        }
        let net = Network::shared()?;
        let turns = self.history();
        let idle = now_ms.saturating_sub(self.last.occurred_at_ms);
        Some(Self::decision(
            net.logits(&turns, idle),
            f.estimate_familiarity(),
            turns.len(),
        ))
    }

    fn decision([quiet, wait, engage]: [f64; 3], familiarity: f64, messages: usize) -> HabitOutput {
        let masked = f64::NEG_INFINITY;
        let mut output = HabitOutput::from_logits(
            [quiet, wait, masked, masked, masked, engage],
            familiarity,
            None,
            String::new(),
        );
        // 三个有效动作在六槽仲裁器中即使均匀分布，熵也达不到原来的升级线。
        // 用校准后的前两类概率差限制熟悉度，难以区分时交由原有仲裁器升级。
        let mut sorted = output.probs;
        sorted.sort_unstable_by(|a, b| b.total_cmp(a));
        output.familiarity = output.familiarity.min(sorted[0] - sorted[1]);
        output.rationale = format!(
            "私聊 Transformer（{messages} 句，留白 {:.2}，等待 {:.2}，理解 {:.2}）",
            output.probs[0], output.probs[1], output.probs[5]
        );
        output
    }
}

#[cfg(test)]
mod tests;
