// SPDX-License-Identifier: GPL-3.0-only
//! 多人群聊「读空气」分析器（WP-J）：
//! 在 10–50 人高频并发群聊中，以微秒级纯 Rust 算法拆分并行话题线程，并识别：
//! 1. **双人互聊/互喷保护（`dyadic_crosstalk`）**：两个群友你一言我一语聊得起劲且没叫芸汐 → 不乱插嘴；
//! 2. **问题已被群友抢答（`latest_question_already_answered`）**：别人已经把问题答完了 → 绝不复读抢话；
//! 3. **刚说话被冷落（`self_recently_ignored`）**：自己插了一句但大家继续聊别的 → 自然降温闭嘴；
//! 4. **自然接话窗口（`open_invitation_for_self`）**：有人抛出她懂的梗或开放式问题且无人抢答 → 适合短句接茬。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

const THREAD_WINDOW_MS: i64 = 90_000;
const SAME_SPEAKER_BURST_MS: i64 = 18_000;
const DYADIC_WINDOW_MS: i64 = 60_000;

/// 群聊中的单条观测消息（平台无关：Web 房 / Discord / 飞书 / 钉钉 / MC 统一格式）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrowdMessage {
    pub seq: u64,
    pub speaker_id: String,
    pub speaker_name: String,
    pub text: String,
    pub mentioned_self: bool,
    pub quoted_self: bool,
    pub is_self: bool,
    pub at_ms: i64,
}

/// 从混杂群聊中自动拆分出的单条活跃话题线程。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveThread {
    pub thread_id: usize,
    pub participants: Vec<String>,
    pub participant_names: Vec<String>,
    pub message_seqs: Vec<u64>,
    pub latest_text: String,
    pub has_open_question: bool,
    pub answered_by_peer: bool,
    pub involves_self: bool,
    pub last_at_ms: i64,
    pub turn_alternations: usize,
}

/// 多人群聊空气快照：同时供 Layer 1（社交特征 + INTACT-JEPA）与 Layer 2（极简情境卡）使用。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrowdAtmosphere {
    pub active_thread_count: usize,
    pub unique_speakers_recent: usize,
    pub messages_per_minute: f64,
    pub dyadic_crosstalk: bool,
    pub latest_question_already_answered: bool,
    pub self_recently_ignored: bool,
    pub open_invitation_for_self: bool,
    pub latest_thread_id: Option<usize>,
    pub focus_thread_summary: String,
    pub threads: Vec<ActiveThread>,
}

impl Default for CrowdAtmosphere {
    fn default() -> Self {
        Self {
            active_thread_count: 0,
            unique_speakers_recent: 0,
            messages_per_minute: 0.0,
            dyadic_crosstalk: false,
            latest_question_already_answered: false,
            self_recently_ignored: false,
            open_invitation_for_self: false,
            latest_thread_id: None,
            focus_thread_summary: "当前群内安静".into(),
            threads: Vec::new(),
        }
    }
}

struct ThreadWork {
    participants: Vec<String>,
    participant_names: Vec<String>,
    messages: Vec<CrowdMessage>,
    grams: HashSet<String>,
    has_question: bool,
    question_asker: Option<String>,
    answered_by_peer: bool,
    involves_self: bool,
    last_at_ms: i64,
    turn_alternations: usize,
}

/// 纯函数多人群空气分析器（亚毫秒级，零外部模型依赖）。
pub struct SocialCrowdAnalyzer;

impl SocialCrowdAnalyzer {
    pub fn analyze(
        messages: &[CrowdMessage],
        now_ms: i64,
        affinity_cues: &[String],
    ) -> CrowdAtmosphere {
        let recent: Vec<&CrowdMessage> = messages
            .iter()
            .filter(|m| now_ms.saturating_sub(m.at_ms) <= THREAD_WINDOW_MS)
            .collect();
        if recent.is_empty() {
            return CrowdAtmosphere::default();
        }

        let unique_speakers: BTreeSet<&str> = recent
            .iter()
            .filter(|m| !m.is_self)
            .map(|m| m.speaker_id.as_str())
            .collect();

        let span_ms = (now_ms - recent.first().map_or(now_ms, |m| m.at_ms)).max(15_000) as f64;
        let messages_per_minute = (recent.len() as f64) * 60_000.0 / span_ms;

        let mut threads: Vec<ThreadWork> = Vec::new();
        let mut latest_thread_idx: Option<usize> = None;

        for &msg in &recent {
            let msg_grams = extract_topic_grams(&msg.text);
            let target_idx = find_best_thread(&threads, msg, &msg_grams);

            let idx = if let Some(i) = target_idx {
                let th = &mut threads[i];
                if let Some(prev) = th.messages.last()
                    && prev.speaker_id != msg.speaker_id
                {
                    th.turn_alternations += 1;
                }
                if !th.participants.contains(&msg.speaker_id) {
                    th.participants.push(msg.speaker_id.clone());
                    th.participant_names.push(msg.speaker_name.clone());
                }
                if msg.is_self || msg.mentioned_self || msg.quoted_self {
                    th.involves_self = true;
                }
                // 更新提问 / 群友抢答状态
                if is_question_text(&msg.text) {
                    th.has_question = true;
                    th.question_asker = Some(msg.speaker_id.clone());
                    th.answered_by_peer = false;
                } else if th.has_question
                    && !msg.is_self
                    && th.question_asker.as_deref() != Some(msg.speaker_id.as_str())
                    && looks_like_peer_answer(&msg.text)
                {
                    th.answered_by_peer = true;
                }
                th.grams.extend(msg_grams);
                th.last_at_ms = msg.at_ms;
                th.messages.push(msg.clone());
                i
            } else {
                let is_q = is_question_text(&msg.text);
                threads.push(ThreadWork {
                    participants: vec![msg.speaker_id.clone()],
                    participant_names: vec![msg.speaker_name.clone()],
                    messages: vec![msg.clone()],
                    grams: msg_grams,
                    has_question: is_q,
                    question_asker: is_q.then(|| msg.speaker_id.clone()),
                    answered_by_peer: false,
                    involves_self: msg.is_self || msg.mentioned_self || msg.quoted_self,
                    last_at_ms: msg.at_ms,
                    turn_alternations: 0,
                });
                threads.len() - 1
            };
            latest_thread_idx = Some(idx);
        }

        // 检查最近一次发言是否为双人互聊/互喷（仅 2 个非芸汐成员，近期连续交替 ≥ 3 次且全程未提芸汐）
        let dyadic_crosstalk = latest_thread_idx.is_some_and(|idx| {
            let th = &threads[idx];
            let recent_in_th = th
                .messages
                .iter()
                .filter(|m| now_ms.saturating_sub(m.at_ms) <= DYADIC_WINDOW_MS)
                .count();
            !th.involves_self
                && th.participants.len() == 2
                && th.turn_alternations >= 3
                && recent_in_th >= 4
        });

        // 检查最新活跃问题是否已经被群友回答完毕
        let latest_question_already_answered = latest_thread_idx.is_some_and(|idx| {
            let th = &threads[idx];
            th.has_question && th.answered_by_peer
        });

        // 检查芸汐最近一次发言后是否被群友无视/冷落（连续 >= 2 条其他人的消息都未接她的线程或未提她）
        let self_recently_ignored = detect_self_recently_ignored(&recent, &threads);

        // 检查是否出现“自然接话窗口”：非双人互聊、没被冷落、问题未被抢答，且最新消息含兴趣线索或开放未答问题
        let open_invitation_for_self = latest_thread_idx.is_some_and(|idx| {
            let th = &threads[idx];
            let Some(last) = th.messages.last() else {
                return false;
            };
            if last.is_self
                || dyadic_crosstalk
                || latest_question_already_answered
                || self_recently_ignored
            {
                return false;
            }
            let lower = last.text.to_lowercase();
            let cue_hit = affinity_cues
                .iter()
                .any(|c| !c.is_empty() && lower.contains(&c.to_lowercase()));
            let open_unanswered_q =
                th.has_question && !th.answered_by_peer && th.messages.len() <= 2;
            cue_hit || open_unanswered_q || last.mentioned_self || last.quoted_self
        });

        let active_threads: Vec<ActiveThread> = threads
            .iter()
            .enumerate()
            .map(|(i, th)| ActiveThread {
                thread_id: i + 1,
                participants: th.participants.clone(),
                participant_names: th.participant_names.clone(),
                message_seqs: th.messages.iter().map(|m| m.seq).collect(),
                latest_text: th
                    .messages
                    .last()
                    .map(|m| m.text.clone())
                    .unwrap_or_default(),
                has_open_question: th.has_question && !th.answered_by_peer,
                answered_by_peer: th.answered_by_peer,
                involves_self: th.involves_self,
                last_at_ms: th.last_at_ms,
                turn_alternations: th.turn_alternations,
            })
            .collect();

        let focus_thread_summary = build_summary(
            &active_threads,
            latest_thread_idx,
            messages_per_minute,
            dyadic_crosstalk,
            latest_question_already_answered,
            self_recently_ignored,
        );

        CrowdAtmosphere {
            active_thread_count: active_threads.len(),
            unique_speakers_recent: unique_speakers.len(),
            messages_per_minute,
            dyadic_crosstalk,
            latest_question_already_answered,
            self_recently_ignored,
            open_invitation_for_self,
            latest_thread_id: latest_thread_idx.map(|i| i + 1),
            focus_thread_summary,
            threads: active_threads,
        }
    }
}

fn find_best_thread(
    threads: &[ThreadWork],
    msg: &CrowdMessage,
    msg_grams: &HashSet<String>,
) -> Option<usize> {
    // 1. 同一发言人 18 秒内连发碎句且不带跨线程 @ 指向 → 归入其最近一条线程
    if let Some((idx, _)) = threads.iter().enumerate().rev().find(|(_, th)| {
        th.messages.last().is_some_and(|m| {
            m.speaker_id == msg.speaker_id
                && msg.at_ms.saturating_sub(m.at_ms) <= SAME_SPEAKER_BURST_MS
        })
    }) {
        return Some(idx);
    }

    let mut best_idx: Option<usize> = None;
    let mut best_score = 0.0_f64;

    for (idx, th) in threads.iter().enumerate() {
        let dt = msg.at_ms.saturating_sub(th.last_at_ms);
        if dt > THREAD_WINDOW_MS {
            continue;
        }
        let mut score = 0.0;

        // 显式点名线程中某位参与者（@昵称 或提到昵称）
        for name in &th.participant_names {
            if name.chars().count() >= 2 && msg.text.contains(name.as_str()) {
                score += 3.0;
            }
        }
        // 引用/直呼芸汐，优先归入包含芸汐的线程
        if (msg.mentioned_self || msg.quoted_self) && th.involves_self {
            score += 2.5;
        }
        // 话题词/中文双字重叠（2 个以上实词双字命中已是极强同话题证据）
        if !msg_grams.is_empty() && !th.grams.is_empty() {
            let overlap = msg_grams.intersection(&th.grams).count() as f64;
            if overlap > 0.0 {
                let jaccard = overlap / (msg_grams.len().min(th.grams.len()) as f64);
                score += 2.0 * jaccard + 0.55 * overlap.min(4.0);
            }
        }
        // 紧邻 10 秒内且带明显第二人称回怼/接话词（“你”、“滚蛋”等）
        if dt <= 10_000
            && !msg.is_self
            && th
                .messages
                .last()
                .is_some_and(|m| m.speaker_id != msg.speaker_id)
            && ["你", "滚", "胡说", "哪有", "才不是", "笑死", "对啊", "确实"]
                .iter()
                .any(|k| msg.text.contains(k))
        {
            score += 0.45;
        }
        // 发言人本来就是该线程的 2 人互聊成员之一
        if th.participants.contains(&msg.speaker_id) && dt <= DYADIC_WINDOW_MS {
            score += 1.6;
        }
        // 紧邻提问后的实质性回答（无明确跨话题词且 25 秒内）
        if th.has_question
            && !th.answered_by_peer
            && !msg.is_self
            && th.question_asker.as_deref() != Some(msg.speaker_id.as_str())
            && dt <= 25_000
            && looks_like_peer_answer(&msg.text)
            && !is_question_text(&msg.text)
        {
            score += 1.2;
        }
        // 轻微时间衰减
        score *= 1.0 - (dt as f64 / (THREAD_WINDOW_MS as f64 * 2.0)).clamp(0.0, 0.45);

        if score > best_score && score >= 1.0 {
            best_score = score;
            best_idx = Some(idx);
        }
    }
    best_idx
}

fn detect_self_recently_ignored(recent: &[&CrowdMessage], threads: &[ThreadWork]) -> bool {
    let Some(self_pos) = recent.iter().rposition(|m| m.is_self) else {
        return false;
    };
    let after = &recent[self_pos + 1..];
    if after.len() < 2 {
        return false;
    }
    let self_seq = recent[self_pos].seq;
    let self_thread_seqs: HashSet<u64> = threads
        .iter()
        .find(|th| th.messages.iter().any(|m| m.seq == self_seq))
        .map(|th| th.messages.iter().map(|m| m.seq).collect())
        .unwrap_or_default();

    let any_engaged = after.iter().any(|m| {
        m.mentioned_self
            || m.quoted_self
            || self_thread_seqs.contains(&m.seq)
            || is_friendly_ack(&m.text)
    });
    !any_engaged
}

fn is_friendly_ack(text: &str) -> bool {
    let t = text.trim();
    [
        "哈哈",
        "确实",
        "有道理",
        "谢谢",
        "笑死",
        "赞同",
        "对对",
        "好耶",
        "牛",
    ]
    .iter()
    .any(|k| t.contains(k))
}

pub fn is_question_text(text: &str) -> bool {
    let t = text.trim();
    t.contains('?')
        || t.contains('？')
        || [
            "怎么",
            "为什么",
            "为啥",
            "啥时候",
            "谁知道",
            "请问",
            "求问",
            "哪里",
            "多少",
            "吗",
            "有没有人",
            "怎么办",
        ]
        .iter()
        .any(|k| t.contains(k))
}

/// 判断一条群友消息是否像“实质性解答”（而非“同问/哈哈/+1/不知道”）。
pub fn looks_like_peer_answer(text: &str) -> bool {
    let t = text.trim();
    let chars = t.chars().count();
    if chars < 5 || is_question_text(t) {
        return false;
    }
    let non_answer = [
        "同问",
        "蹲一个",
        "不知道",
        "不清楚",
        "哈哈",
        "笑死",
        "草",
        "+1",
        "确实",
        "离谱",
        "666",
        "牛啊",
    ];
    if non_answer
        .iter()
        .any(|k| t == *k || (chars <= 8 && t.contains(k)))
    {
        return false;
    }
    let answer_cues = [
        "可以",
        "直接",
        "改成",
        "用",
        "试试",
        "因为",
        "因为是",
        "在",
        "去",
        "装",
        "加个",
        "重启",
        "看",
        "检查",
        "就是",
        "其实",
        "应该",
        "建议",
        "配置",
        "命令",
        "端口",
        "记得",
        "大概",
        "一般",
    ];
    chars >= 10 || answer_cues.iter().any(|k| t.contains(k))
}

/// 提取中文双字滑动窗 + 英文单词作为轻量话题指纹（零分词器依赖）。
fn extract_topic_grams(text: &str) -> HashSet<String> {
    let mut grams = HashSet::new();
    let mut cjk_run: Vec<char> = Vec::new();
    let mut ascii_run = String::new();

    let flush_cjk = |run: &mut Vec<char>, out: &mut HashSet<String>| {
        if run.len() >= 2 {
            for w in run.windows(2) {
                let s: String = w.iter().collect();
                if !is_cjk_stop_gram(&s) {
                    out.insert(s);
                }
            }
        }
        run.clear();
    };
    let flush_ascii = |run: &mut String, out: &mut HashSet<String>| {
        if run.len() >= 2 {
            out.insert(run.to_lowercase());
        }
        run.clear();
    };

    for ch in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            flush_ascii(&mut ascii_run, &mut grams);
            cjk_run.push(ch);
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_run, &mut grams);
            ascii_run.push(ch);
        } else {
            flush_cjk(&mut cjk_run, &mut grams);
            flush_ascii(&mut ascii_run, &mut grams);
        }
    }
    flush_cjk(&mut cjk_run, &mut grams);
    flush_ascii(&mut ascii_run, &mut grams);
    grams
}

fn is_cjk_stop_gram(s: &str) -> bool {
    matches!(
        s,
        "哈哈"
            | "这个"
            | "那个"
            | "一下"
            | "一个"
            | "什么"
            | "怎么"
            | "可以"
            | "不是"
            | "就是"
            | "真的"
            | "感觉"
            | "觉得"
            | "现在"
            | "今天"
            | "大家"
            | "我们"
            | "你们"
            | "他们"
            | "没有"
            | "已经"
            | "还是"
            | "所以"
            | "因为"
            | "但是"
            | "如果"
    )
}

fn build_summary(
    threads: &[ActiveThread],
    latest_idx: Option<usize>,
    mpm: f64,
    dyadic: bool,
    answered: bool,
    ignored: bool,
) -> String {
    let mut parts = vec![format!(
        "近90秒{}条并发话题（流速{:.1}条/分）",
        threads.len(),
        mpm
    )];
    if dyadic {
        parts.push("双人热聊互喷中（建议闭嘴）".into());
    }
    if answered {
        parts.push("最新问题已被群友抢答（勿复读）".into());
    }
    if ignored {
        parts.push("刚发言无人接茬（主动降温）".into());
    }
    if let Some(i) = latest_idx
        && let Some(th) = threads.get(i)
    {
        let names = th.participant_names.join("/");
        let snippet: String = th.latest_text.chars().take(24).collect();
        parts.push(format!("主焦点#{}[{names}]:「{snippet}」", th.thread_id));
    }
    parts.join("；")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(seq: u64, who: &str, text: &str, at_ms: i64) -> CrowdMessage {
        CrowdMessage {
            seq,
            speaker_id: format!("u:{who}"),
            speaker_name: who.into(),
            text: text.into(),
            mentioned_self: text.contains("@芸汐") || text.contains("芸汐"),
            quoted_self: false,
            is_self: who == "芸汐",
            at_ms,
        }
    }

    #[test]
    fn splits_interleaved_topics_and_detects_peer_already_answered() {
        let t = 1_000_000;
        let stream = vec![
            msg(1, "小李", "中午外卖点烤肉拌饭还是螺蛳粉？", t),
            msg(
                2,
                "小王",
                "请问 Rust 里 cargo deny 报错怎么排查？",
                t + 2_000,
            ),
            msg(3, "阿强", "烤肉拌饭吧，螺蛳粉办公室味道太大了", t + 4_000),
            msg(
                4,
                "老陈",
                "直接跑 cargo deny check bans 看具体哪条依赖冲突就行",
                t + 6_000,
            ),
        ];
        let atmo = SocialCrowdAnalyzer::analyze(&stream, t + 8_000, &["rust".into()]);
        assert!(
            atmo.active_thread_count >= 2,
            "expected >=2 concurrent threads, got {}",
            atmo.active_thread_count
        );
        assert!(
            atmo.latest_question_already_answered,
            "老陈已经回答了小王的问题，应标记为已被抢答: {}",
            atmo.focus_thread_summary
        );
        assert!(!atmo.open_invitation_for_self);
    }

    #[test]
    fn detects_dyadic_crosstalk_and_suppresses_interruption() {
        let t = 2_000_000;
        let stream = vec![
            msg(1, "阿强", "你昨晚排位连跪五把是不是又选亚索了", t),
            msg(2, "小李", "滚蛋，昨晚打野全在逛街我亚索尽力了", t + 4_000),
            msg(3, "阿强", "我看了战绩你亚索 0-8 还好意思怪打野", t + 8_000),
            msg(4, "小李", "那把对面三人越塔抓我亚索我能咋办", t + 12_000),
        ];
        let atmo = SocialCrowdAnalyzer::analyze(&stream, t + 14_000, &["游戏".into()]);
        assert!(atmo.dyadic_crosstalk, "{}", atmo.focus_thread_summary);
        assert!(!atmo.open_invitation_for_self);
    }

    #[test]
    fn detects_self_recently_ignored_for_cool_down() {
        let t = 3_000_000;
        let stream = vec![
            msg(1, "芸汐", "我刚刚看晚霞超好看诶", t),
            msg(2, "小王", "明早后端发版记得先把数据库备份好", t + 5_000),
            msg(3, "老陈", "明白，数据库备份脚本我今晚就跑一遍", t + 10_000),
        ];
        let atmo = SocialCrowdAnalyzer::analyze(&stream, t + 12_000, &[]);
        assert!(atmo.self_recently_ignored, "{}", atmo.focus_thread_summary);
    }
}
