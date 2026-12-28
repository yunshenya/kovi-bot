// SPDX-License-Identifier: GPL-3.0-only
//! QQ 好友私聊的交接信号。只影响普通消息的节奏和习惯判断，不创建反射或发言权限。
use super::habit::HabitFeatures;
use super::scheduler::{FRAGMENT_WAIT_MS, RecentLine, SemanticRuleGlance, SpaceRuntimeState};
use super::turn_completion_net::{MAX_WAIT_MS, holds_floor};
use yunxi_contracts::identity::{PlatformKind, PrincipalRole, SpaceKind};

pub(super) enum Cue {
    Listen,
    Engage(&'static str),
    Quiet(&'static str),
}

/// 只认本房间同一主体的实际发言。历史对账也会更新 last_self_speak_ms，
/// 但不会写入当前对话，所以不能只看那个时间戳来放宽思考间隔。
pub(super) struct PeerTurn<'a> {
    state: &'a SpaceRuntimeState,
    last: &'a RecentLine,
    exchange: Option<(&'a RecentLine, &'a RecentLine)>,
}

impl<'a> PeerTurn<'a> {
    pub(super) fn read(state: &'a SpaceRuntimeState) -> Option<Self> {
        if state.space.kind != SpaceKind::DirectMessage || state.space.platform != PlatformKind::Qq
        {
            return None;
        }
        let actor = state.last_actor.as_ref()?;
        let last = state.recent_lines.back()?;
        if actor.role != PrincipalRole::Peer
            || last.is_self
            || last.speaker_id.as_ref() != Some(&actor.id)
            || last.seq <= state.seen_watermark
        {
            return None;
        }
        let mut history = state
            .recent_lines
            .iter()
            .rev()
            .skip_while(|line| !line.is_self && line.speaker_id == last.speaker_id);
        let exchange = match (history.next(), history.next()) {
            (Some(reply), Some(prev)) if reply.is_self && prev.speaker_id == last.speaker_id => {
                Some((prev, reply))
            }
            _ => None,
        };
        Some(Self {
            state,
            last,
            exchange,
        })
    }

    pub(super) fn answered_since(&self, thought_ms: i64) -> bool {
        self.exchange
            .is_some_and(|(_, reply)| reply.occurred_at_ms >= thought_ms)
    }

    pub(super) fn cue(&self, f: &HabitFeatures) -> Option<Cue> {
        let text = self.last.text.trim();
        if holds_floor(text) {
            return Some(Cue::Listen);
        }
        // 标点停顿只在原来的碎句窗口内等待。到期交还原策略，保留倾诉和求助判断。
        if SemanticRuleGlance::looks_dangling(text) {
            return None;
        }
        if self.crossed_ping() {
            return Some(Cue::Quiet("刚回答过同一声招呼，双方消息交错"));
        }
        // 问题和庆祝有各自的判断。最后一声“嗯”不能盖过前面尚未接住的内容。
        if f.window_has_question || f.window_has_reactable_cheer {
            return None;
        }
        let unread = self.state.unread_lines();
        let replying = self.exchange.filter(|_| f.recent_self_exchange);
        // “嗯”既可能是对一个选择的回答，也可能只表示已经听到。
        let answering = replying.is_some_and(|(_, line)| {
            unread
                .first()
                .is_some_and(|first| first.seq == line.seq + 1)
                && line.text.trim_end().ends_with(['?', '？', '吗'])
        });
        if !answering && matches!(text, "我" | "你") {
            return Some(Cue::Listen);
        }
        if unread.iter().all(|line| is_ack(&line.text)) {
            return Some(if answering {
                Cue::Engage("正在回答我刚才的问题")
            } else {
                Cue::Quiet("对方已经听到，没有新的话题")
            });
        }
        if replying.is_none() && is_short_greeting(text) {
            return Some(Cue::Engage("好友主动打招呼"));
        }
        if !unread.iter().any(|line| {
            let t = line.text.trim();
            !(t.starts_with('[') && t.ends_with(']')) && t.chars().any(char::is_alphanumeric)
        }) {
            return None;
        }
        if f.window_all_low_value_filler && !answering {
            return None;
        }
        Some(Cue::Engage(if replying.is_some() {
            "好友接着刚才的话说了新内容"
        } else {
            "好友主动发起私聊"
        }))
    }

    fn crossed_ping(&self) -> bool {
        let Some((prev, reply)) = self.exchange else {
            return false;
        };
        // 只在一个连发窗口内、紧挨已确认的答复、前后都是纯在线询问时去掉重复招呼。
        // 有补充内容、未确认、换人或隔了一阵再问，都当成新消息。
        let since_reply = self
            .last
            .occurred_at_ms
            .saturating_sub(reply.occurred_at_ms);
        let latency = reply.occurred_at_ms.saturating_sub(prev.occurred_at_ms);
        prev.seq == self.state.seen_watermark
            && reply.seq + 1 == self.last.seq
            && (0..=MAX_WAIT_MS as i64).contains(&since_reply)
            && (0..=FRAGMENT_WAIT_MS).contains(&latency)
            && is_ping(&prev.text)
            && is_ping(&self.last.text)
    }
}

// 群聊的低信息判别会把单字、短英文和挥手一起判成附和。只在开场补回这些信号。
fn is_short_greeting(text: &str) -> bool {
    let t = text.trim_end_matches(['！', '!', '~', '～', '呀', '啊']);
    matches!(t, "嗨" | "早" | "嘿" | "👋")
        || ["hi", "hey", "hello"]
            .iter()
            .any(|s| t.eq_ignore_ascii_case(s))
}

fn is_ping(text: &str) -> bool {
    let t = text
        .trim()
        .trim_end_matches(['?', '？', '~', '～', '！', '!']);
    matches!(
        t.strip_prefix('你').unwrap_or(t),
        "在吗" | "在嘛" | "在么" | "在不在"
    )
}

fn is_ack(text: &str) -> bool {
    let t = text
        .trim()
        .trim_end_matches(['。', '.', '！', '!', '~', '～']);
    matches!(t, "好" | "好的" | "好哒" | "收到" | "知道了" | "明白了")
        || t.eq_ignore_ascii_case("ok")
        || (!t.is_empty() && t.chars().all(|c| matches!(c, '嗯' | '哦' | '噢')))
}
