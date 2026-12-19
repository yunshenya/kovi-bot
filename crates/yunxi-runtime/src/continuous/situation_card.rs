// SPDX-License-Identifier: GPL-3.0-only
//! 极简固定六段情境卡渲染器（WP-F）。
//!
//! 特点：
//! - 取代旧版 148 行操作手册式系统提示：工程协议全部沉入代码，这里只给芸汐真实看到的现场与自然状态；
//! - 平静时短、有事时全量，**总字数严格有界（≤ 2800 字）**，不进会话历史，不随运行时长线性增长；
//! - 记忆余光严格受限于同域至多 6 条、总计 ≤ 900 字。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::{PlatformKind, Principal, RelationshipStore, Space, SpaceKind};

use super::scheduler::{SpaceRuntimeState, TriggerReason};
use super::self_state::GlobalSelfState;
use super::social_crowd::{CrowdMessage, SocialCrowdAnalyzer};

pub const MAX_MEMORY_ITEMS: usize = 6;
pub const MAX_MEMORY_CHARS: usize = 900;
pub const MAX_CARD_CHARS: usize = 2800;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBlurb {
    pub subject: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SituationCard {
    pub text: String,
    pub char_count: usize,
    pub memory_items_shown: usize,
    pub recent_lines_shown: usize,
}

pub struct CardInput<'a> {
    pub space: &'a Space,
    pub space_state: &'a SpaceRuntimeState,
    pub self_state: &'a GlobalSelfState,
    pub relationships: &'a RelationshipStore,
    pub visible_peers: &'a [Principal],
    pub memories: &'a [MemoryBlurb],
    pub trigger: &'a TriggerReason,
    pub remaining_hourly_thinks: u32,
    pub now_ms: i64,
}

pub fn render_situation_card(input: &CardInput<'_>) -> SituationCard {
    let CardInput {
        space,
        space_state,
        self_state,
        relationships,
        visible_peers,
        memories,
        trigger,
        remaining_hourly_thinks,
        now_ms,
    } = *input;
    let mut out = String::with_capacity(1024);

    // 1. 身份与受众
    let space_label = match (space.platform, space.kind) {
        (PlatformKind::Qq, SpaceKind::Group) => format!(
            "QQ群({})",
            space
                .member_count
                .map(|m| format!("{m}人"))
                .unwrap_or_else(|| "人数未知".into())
        ),
        (PlatformKind::Qq, SpaceKind::DirectMessage) => "QQ私聊".into(),
        (PlatformKind::Minecraft, _) | (_, SpaceKind::MinecraftWorld) => "Minecraft公屏".into(),
        (_, SpaceKind::Group) => format!(
            "多人聊天群({})",
            space
                .member_count
                .map(|m| format!("{m}人"))
                .unwrap_or_else(|| "多人".into())
        ),
        (_, SpaceKind::DirectMessage) => "私聊".into(),
        (_, SpaceKind::Workshop) => "工坊频道".into(),
    };
    let peer_desc: Vec<String> = visible_peers
        .iter()
        .take(5)
        .map(|p| {
            let hint = relationships
                .get(&p.id)
                .map(|r| r.card_hint(p.role, now_ms))
                .unwrap_or_else(|| match p.role {
                    yunxi_contracts::identity::PrincipalRole::Owner => "主人".into(),
                    _ => "陌生；礼貌慢热、话少些".into(),
                });
            format!("{}[{}]", p.callable_name, hint)
        })
        .collect();
    out.push_str(&format!(
        "【身份与受众】芸汐（19岁大一女生，成都新都，温柔慢热真诚，不提AI不写旁白）｜空间：{}｜在场：{}\n",
        space_label,
        if peer_desc.is_empty() {
            "暂无".into()
        } else {
            peer_desc.join("、")
        }
    ));

    // 2. 空间现场（最多最近 8 条压缩行，每条截断 80 字；群聊附带 1 行并发线程与空气速览）
    out.push_str("【空间现场】");
    if space.kind == SpaceKind::Group && !space_state.recent_lines.is_empty() {
        let crowd_msgs: Vec<CrowdMessage> = space_state
            .recent_lines
            .iter()
            .map(|l| CrowdMessage {
                seq: l.seq,
                speaker_id: l.speaker.clone(),
                speaker_name: l.speaker.clone(),
                text: l.text.clone(),
                mentioned_self: l.mentioned_self,
                quoted_self: l.quoted_self,
                is_self: l.is_self,
                at_ms: l.occurred_at_ms,
            })
            .collect();
        let atmo = SocialCrowdAnalyzer::analyze(&crowd_msgs, now_ms, &[]);
        out.push_str(&format!("（空气：{}）", atmo.focus_thread_summary));
    }
    let recent = space_state.recent_compressed_lines(8);
    if recent.is_empty() {
        out.push_str("安静，暂无新消息\n");
    } else {
        out.push('\n');
        for line in &recent {
            let short: String = line.chars().take(80).collect();
            out.push_str("- ");
            out.push_str(&short);
            out.push('\n');
        }
    }

    // 3. 她自己（全局情绪精力 + 今日经历流 + 内心便签 + 未结目标 + 预算）
    out.push_str(&format!(
        "【她自己】{}｜本小时剩余思考：{}\n",
        self_state.describe_state(now_ms),
        remaining_hourly_thinks
    ));
    let episodes = self_state.recent_episodes(now_ms);
    if !episodes.is_empty() {
        let ep_line: Vec<&str> = episodes
            .iter()
            .rev()
            .take(4)
            .map(|e| e.summary.as_str())
            .collect();
        out.push_str("今天经历：");
        out.push_str(&ep_line.join("；"));
        out.push('\n');
    }
    let notes = self_state.active_notes(&space.id, now_ms);
    if !notes.is_empty() {
        let note_line: Vec<String> = notes
            .iter()
            .take(4)
            .map(|n| format!("#{} {}", n.id, n.text))
            .collect();
        out.push_str("心里惦记：");
        out.push_str(&note_line.join("；"));
        out.push('\n');
    }
    if let Some(goal) = &space_state.open_goal {
        let short_goal: String = goal.chars().take(60).collect();
        out.push_str(&format!("未结目标：{short_goal}\n"));
    }

    // 4. 记忆余光（至多 6 条，总计 ≤ 900 字）
    let mut mem_used = 0usize;
    let mut mem_shown = 0usize;
    let mut mem_lines = Vec::new();
    for item in memories.iter().take(MAX_MEMORY_ITEMS) {
        let line = format!("- {}：{}", item.subject.trim(), item.text.trim());
        let len = line.chars().count();
        if mem_used + len > MAX_MEMORY_CHARS {
            break;
        }
        mem_used += len;
        mem_shown += 1;
        mem_lines.push(line);
    }
    if mem_lines.is_empty() {
        out.push_str("【记忆余光】无须刻意翻旧账\n");
    } else {
        out.push_str("【记忆余光】自然相关才提：\n");
        for l in mem_lines {
            out.push_str(&l);
            out.push('\n');
        }
    }

    // 5. 触发原因一行
    out.push_str(&format!("【触发】{}\n", trigger.label()));

    // 6. 可用动作与硬约束（极简原语，工程协议归运行时）
    let action_hint = match space.kind {
        SpaceKind::MinecraftWorld => {
            "内部(0-2)：jot_note/resolve_note｜外部(0-1)：domain_tool(mc_bot_*)/say/silent"
        }
        SpaceKind::Group => {
            "内部(0-2)：recall_memory/search_info/jot_note｜外部(0-1)：say(单条短句)/react/wait/silent(默认)"
        }
        _ => {
            "内部(0-2)：recall_memory/search_info/jot_note｜外部(0-1)：say/react/wait/domain_tool/silent"
        }
    };
    out.push_str(&format!("【可用动作】{action_hint}\n"));

    // 绝对上限兜底：保证无论跑多久，单卡绝不超过 MAX_CARD_CHARS。
    let text: String = out.chars().take(MAX_CARD_CHARS).collect();
    let char_count = text.chars().count();
    SituationCard {
        text,
        char_count,
        memory_items_shown: mem_shown,
        recent_lines_shown: recent.len(),
    }
}
