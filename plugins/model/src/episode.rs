//! Episodic timeline: dated shared experiences on the behavioral ledger.
//!
//! Creation is model-based at a conversation-burst boundary (idle gap or
//! overflow), not on every turn and not by scanning inbound text. The shared
//! post-turn 480-token gateway is left alone: episodes need a multi-turn
//! window, and stuffing them into that call would raise every-turn cost.
//! One dedicated 8s / 280-token call runs per closed burst that is long
//! enough to be a shared experience.

use crate::model::semantic::{crosses_reply_or_tool_protocol, internal_judgement_json};
use crate::model::utils::params_model_without_reply_guidance;
use crate::model::{BotMemory, Roles};
use crate::quiet_commitment::{self, DueEpisodeFollowup};
use chrono::{DateTime, Duration, Utc};
use kovi::tokio::time::timeout;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use yunxi_core::{
    BehavioralItem, BehavioralItemId, ConversationId, EPISODE_PROTECTED_SALIENCE,
    MAX_EPISODE_FOLLOWUPS_DUE, OpenThreadBrief, OwnPromiseBrief, PersonId, QuietScopeKind,
    episode_burst_ready, valid_open_thread_key,
};

const JUDGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const MAX_OUTPUT_TOKENS: u32 = 280;
const MAX_TURN_CHARS: usize = 240;
const MAX_BURSTS: usize = 64;
const MAX_EPISODES_PER_BURST: usize = 2;
const MAX_DUE_OFFSET_MINUTES: i64 = 365 * 24 * 60;
const FOLLOWUP_RETRY: std::time::Duration = std::time::Duration::from_secs(3_600);
const DEFAULT_RETENTION_DAYS: i64 = 365;

#[derive(Debug, Clone)]
struct BurstTurn {
    inbound: String,
    reply: Option<String>,
    at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct Burst {
    person_id: PersonId,
    conversation_id: ConversationId,
    qq_group_id: Option<i64>,
    qq_user_id: i64,
    turns: Vec<BurstTurn>,
    first_at: DateTime<Utc>,
    last_at: DateTime<Utc>,
}

#[derive(Default)]
struct BurstBook {
    entries: HashMap<(PersonId, ConversationId), Burst>,
}

static BURSTS: OnceLock<Mutex<BurstBook>> = OnceLock::new();
static FOLLOWUP_ATTEMPTS: OnceLock<Mutex<HashMap<BehavioralItemId, Instant>>> = OnceLock::new();

fn bursts() -> &'static Mutex<BurstBook> {
    BURSTS.get_or_init(|| Mutex::new(BurstBook::default()))
}

fn followup_attempts() -> &'static Mutex<HashMap<BehavioralItemId, Instant>> {
    FOLLOWUP_ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EpisodePolicy {
    pub enabled: bool,
    pub min_confidence: f32,
    pub max_per_person: u32,
    pub max_total: u32,
    pub idle_gap_secs: u64,
    pub min_burst_turns: u32,
    pub max_burst_turns: u32,
    pub callback_enabled: bool,
    pub callback_min_salience: f32,
    pub callback_min_relationship_level: u8,
}

impl EpisodePolicy {
    pub(crate) fn from_config() -> Self {
        let config = crate::config::get();
        let config = config.episode();
        Self {
            enabled: config.enabled(),
            min_confidence: config.min_confidence(),
            max_per_person: config.max_per_person(),
            max_total: config.max_total(),
            idle_gap_secs: config.idle_gap_secs(),
            min_burst_turns: config.min_burst_turns(),
            max_burst_turns: config.max_burst_turns(),
            callback_enabled: config.callback_enabled(),
            callback_min_salience: config.callback_min_salience(),
            callback_min_relationship_level: config.callback_min_relationship_level(),
        }
    }
}

/// Every existing proactive gate an unsolicited episode callback must pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EpisodeCallbackGates {
    pub enabled: bool,
    pub callback_enabled: bool,
    pub quiet: bool,
    pub night: bool,
    pub daily_limit_reached: bool,
    pub cooldown_active: bool,
    pub relationship_level: u8,
    pub min_relationship_level: u8,
    pub affinity_ok: bool,
}

impl EpisodeCallbackGates {
    #[must_use]
    pub(crate) fn allow(self) -> bool {
        self.enabled
            && self.callback_enabled
            && !self.quiet
            && !self.night
            && !self.daily_limit_reached
            && !self.cooldown_active
            && self.relationship_level >= self.min_relationship_level
            && self.affinity_ok
    }
}

/// Remember one finished turn. No model call.
pub(crate) fn note_turn(
    person_id: PersonId,
    conversation_id: ConversationId,
    qq_group_id: Option<i64>,
    qq_user_id: i64,
    inbound: &str,
    reply: Option<&str>,
    at: DateTime<Utc>,
) {
    let policy = EpisodePolicy::from_config();
    if !policy.enabled {
        return;
    }
    let Ok(mut book) = bursts().lock() else {
        return;
    };
    let key = (person_id, conversation_id);
    let turn = BurstTurn {
        inbound: truncate(inbound, MAX_TURN_CHARS),
        reply: reply.map(|line| truncate(line, MAX_TURN_CHARS)),
        at,
    };
    if let Some(burst) = book.entries.get_mut(&key) {
        burst.qq_group_id = qq_group_id.or(burst.qq_group_id);
        burst.qq_user_id = qq_user_id;
        burst.turns.push(turn);
        if burst.turns.len() > policy.max_burst_turns as usize {
            let overflow = burst.turns.len() - policy.max_burst_turns as usize;
            burst.turns.drain(0..overflow);
            if let Some(first) = burst.turns.first() {
                burst.first_at = first.at;
            }
        }
        burst.last_at = at;
    } else {
        if book.entries.len() >= MAX_BURSTS
            && let Some(oldest) = book
                .entries
                .iter()
                .min_by_key(|(_, burst)| burst.last_at)
                .map(|(id, _)| *id)
        {
            book.entries.remove(&oldest);
        }
        book.entries.insert(
            key,
            Burst {
                person_id,
                conversation_id,
                qq_group_id,
                qq_user_id,
                first_at: at,
                last_at: at,
                turns: vec![turn],
            },
        );
    }
    let ready = book.entries.get(&key).is_some_and(|burst| {
        episode_burst_ready(
            burst.turns.len(),
            burst.last_at,
            at,
            Duration::seconds(policy.idle_gap_secs as i64),
            policy.min_burst_turns as usize,
            policy.max_burst_turns as usize,
        )
    });
    if ready && let Some(burst) = book.entries.remove(&key) {
        drop(book);
        kovi::tokio::spawn(async move {
            consolidate_burst(burst).await;
        });
    }
}

/// Idle tick: close bursts whose last turn is old enough.
pub(crate) fn observe_idle(now: DateTime<Utc>) {
    let policy = EpisodePolicy::from_config();
    if !policy.enabled {
        return;
    }
    let ready = {
        let Ok(mut book) = bursts().lock() else {
            return;
        };
        let idle = Duration::seconds(policy.idle_gap_secs as i64);
        let min_turns = policy.min_burst_turns as usize;
        let max_turns = policy.max_burst_turns as usize;
        let keys: Vec<(PersonId, ConversationId)> = book
            .entries
            .iter()
            .filter(|(_, burst)| {
                episode_burst_ready(
                    burst.turns.len(),
                    burst.last_at,
                    now,
                    idle,
                    min_turns,
                    max_turns,
                )
            })
            .map(|(key, _)| *key)
            .collect();
        keys.into_iter()
            .filter_map(|key| book.entries.remove(&key))
            .collect::<Vec<_>>()
    };
    for burst in ready {
        kovi::tokio::spawn(async move {
            consolidate_burst(burst).await;
        });
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ExtractedEpisode {
    key: String,
    summary: String,
    valence: f32,
    salience: f32,
    scope: QuietScopeKind,
    related: Vec<String>,
    callback_offset_minutes: Option<i64>,
    confidence: f32,
}

#[derive(serde::Deserialize)]
struct RawExtractedEpisode {
    #[serde(default)]
    key: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    valence: f32,
    #[serde(default)]
    salience: f32,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    related: Vec<String>,
    #[serde(default)]
    callback_offset_minutes: Option<f64>,
    #[serde(default)]
    confidence: f32,
}

#[derive(serde::Deserialize)]
struct RawEpisodeJudgement {
    #[serde(default)]
    episodes: Vec<RawExtractedEpisode>,
}

#[cfg(test)]
fn parse_episodes(content: &str, min_confidence: f32) -> Vec<ExtractedEpisode> {
    parse_episodes_from(content, min_confidence)
}

fn parse_episodes_from(content: &str, min_confidence: f32) -> Vec<ExtractedEpisode> {
    if crosses_reply_or_tool_protocol(content) {
        return Vec::new();
    }
    let Some(value) = internal_judgement_json(content) else {
        return Vec::new();
    };
    let Ok(raw) = serde_json::from_str::<RawEpisodeJudgement>(value) else {
        return Vec::new();
    };
    raw.episodes
        .into_iter()
        .filter_map(|item| validate_extracted(item, min_confidence))
        .take(MAX_EPISODES_PER_BURST)
        .collect()
}

fn validate_extracted(raw: RawExtractedEpisode, min_confidence: f32) -> Option<ExtractedEpisode> {
    if !raw.confidence.is_finite() || raw.confidence < min_confidence {
        return None;
    }
    if !raw.valence.is_finite() || !(-1.0..=1.0).contains(&raw.valence) {
        return None;
    }
    if !raw.salience.is_finite() || !(0.0..=1.0).contains(&raw.salience) {
        return None;
    }
    let key = raw.key.trim().to_ascii_lowercase();
    let summary = truncate(raw.summary.trim(), 120);
    if !valid_open_thread_key(&key) || summary.is_empty() {
        return None;
    }
    let scope = match raw.scope.trim() {
        "group" | "conversation" => QuietScopeKind::Group,
        "person" | "self" | "" => QuietScopeKind::Person,
        _ => return None,
    };
    let callback_offset_minutes = raw.callback_offset_minutes.and_then(|value| {
        if !value.is_finite() {
            return None;
        }
        let minutes = value.round() as i64;
        (1..=MAX_DUE_OFFSET_MINUTES)
            .contains(&minutes)
            .then_some(minutes)
    });
    Some(ExtractedEpisode {
        key,
        summary,
        valence: raw.valence.clamp(-1.0, 1.0),
        salience: raw.salience.clamp(0.0, 1.0),
        scope,
        related: raw
            .related
            .into_iter()
            .map(|value| truncate(value.trim(), 80))
            .filter(|value| !value.is_empty())
            .take(8)
            .collect(),
        callback_offset_minutes,
        confidence: raw.confidence.clamp(0.0, 1.0),
    })
}

fn resolve_related(
    values: &[String],
    promises: &[OwnPromiseBrief],
    threads: &[OpenThreadBrief],
    feeling_ids: &[(BehavioralItemId, String)],
) -> Vec<BehavioralItemId> {
    let mut ids = Vec::new();
    for value in values {
        if let Ok(uuid) = value.parse::<uuid::Uuid>() {
            let id = BehavioralItemId::from_uuid(uuid);
            if promises.iter().any(|item| item.id == id)
                || threads.iter().any(|item| item.id == id)
                || feeling_ids.iter().any(|(item, _)| *item == id)
            {
                ids.push(id);
            }
            continue;
        }
        if let Some(item) = promises.iter().find(|item| item.summary == *value) {
            ids.push(item.id);
            continue;
        }
        if let Some(item) = threads
            .iter()
            .find(|item| item.key == *value || item.summary == *value)
        {
            ids.push(item.id);
            continue;
        }
        if let Some((id, _)) = feeling_ids.iter().find(|(_, summary)| summary == value) {
            ids.push(*id);
        }
    }
    ids
}

fn prompt(burst: &Burst, links: &str) -> String {
    let mut transcript = String::new();
    for turn in &burst.turns {
        transcript.push_str(&format!("Other person: {}\n", turn.inbound));
        if let Some(reply) = &turn.reply {
            transcript.push_str(&format!("芸汐: {reply}\n"));
        } else {
            transcript.push_str("芸汐: (silent)\n");
        }
    }
    format!(
        "You are judging 芸汐's shared experiences with this person or group. Do not write a user-facing reply.\n\
         Look at the whole conversation burst. Extract at most two notable dated episodes — \
         a night they stayed up talking, someone coming back after time away, a roast, a fight, a first, a goodbye.\n\
         Empty array if this was only small talk, logistics, or nothing she would later recall.\n\
         Be conservative. Inventing an episode is worse than missing one.\n\
         Only output one JSON object, no Markdown:\n\
         {{\"episodes\":[{{\"key\":\"\",\"summary\":\"\",\"valence\":0.0,\"salience\":0.0,\"scope\":\"person|group\",\"related\":[],\"callback_offset_minutes\":null,\"confidence\":0.0}}]}}\n\
         - key: ascii slug [a-z][a-z0-9_]{{1,31}}, stable if the same night is mentioned again. Never quiet/own.\n\
         - summary: short third-person shared-experience line, not a user-facing sentence.\n\
         - valence -1..1 emotional tone. salience 0..1 how much this should stay with her.\n\
         - scope: person = this speaker; group = this group. Never global.\n\
         - related: ids or keys from the living feelings / threads / promises list that belong to this episode.\n\
         - callback_offset_minutes: only if a later anniversary / check-in would be kind; otherwise null.\n\
         - confidence 0..1. Below 0.7 the host ignores the item.\n\
         Living links:\n{links}\n\
         Burst:\n{transcript}"
    )
}

async fn consolidate_burst(burst: Burst) {
    let policy = EpisodePolicy::from_config();
    if !policy.enabled || burst.turns.len() < policy.min_burst_turns as usize {
        return;
    }
    let promises =
        quiet_commitment::open_promises_for(Some(burst.person_id), Some(burst.conversation_id));
    let threads =
        quiet_commitment::open_threads_for(Some(burst.person_id), Some(burst.conversation_id));
    let feelings = quiet_commitment::feelings_for(
        Some(burst.person_id),
        Some(burst.conversation_id),
        &crate::config::get().feeling().scale_params(),
    );
    let feeling_ids: Vec<(BehavioralItemId, String)> = feelings
        .iter()
        .map(|item| (item.id, item.summary.clone()))
        .collect();
    let links = format_links(&promises, &threads, &feelings);
    let Some(extracted) = ask_model(&burst, &links, policy.min_confidence).await else {
        return;
    };
    apply_episodes(
        &burst,
        extracted,
        &promises,
        &threads,
        &feeling_ids,
        &policy,
    );
}

fn format_links(
    promises: &[OwnPromiseBrief],
    threads: &[OpenThreadBrief],
    feelings: &[yunxi_core::FeelingBrief],
) -> String {
    let mut block = String::new();
    for item in promises {
        block.push_str(&format!(
            "- promise id={} summary={}\n",
            item.id.as_uuid(),
            item.summary
        ));
    }
    for item in threads {
        block.push_str(&format!(
            "- thread id={} key={} summary={}\n",
            item.id.as_uuid(),
            item.key,
            item.summary
        ));
    }
    for item in feelings {
        block.push_str(&format!(
            "- feeling id={} kind={} summary={}\n",
            item.id.as_uuid(),
            item.kind.as_str(),
            item.summary
        ));
    }
    if block.is_empty() {
        "(none)\n".to_owned()
    } else {
        block
    }
}

async fn ask_model(
    burst: &Burst,
    links: &str,
    min_confidence: f32,
) -> Option<Vec<ExtractedEpisode>> {
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: "你是芸汐的内部情节判据层，只做判断，不回复用户，也不生成任何发送内容。"
                .to_string(),
        },
        BotMemory {
            role: Roles::User,
            content: prompt(burst, links),
        },
    ];
    let response = crate::model::llm_trace::with_purpose(
        "episode",
        timeout(
            JUDGE_TIMEOUT,
            params_model_without_reply_guidance(
                &mut messages,
                Some(MAX_OUTPUT_TOKENS),
                &[],
                None,
                None,
            ),
        ),
    )
    .await;
    let Ok(response) = response else {
        kovi::log::info!("Yunxi episode consolidation timed out; skipped");
        return None;
    };
    if crate::model::utils::is_model_error_response(&response.content) {
        kovi::log::info!("Yunxi episode consolidation failed; skipped");
        return None;
    }
    let extracted = parse_episodes_from(&response.content, min_confidence);
    if extracted.is_empty() && !response.content.trim().is_empty() {
        kovi::log::debug!(
            "Yunxi episode consolidation empty or unparsed chars={}",
            response.content.chars().count()
        );
    }
    Some(extracted)
}

fn apply_episodes(
    burst: &Burst,
    extracted: Vec<ExtractedEpisode>,
    promises: &[OwnPromiseBrief],
    threads: &[OpenThreadBrief],
    feeling_ids: &[(BehavioralItemId, String)],
    policy: &EpisodePolicy,
) {
    let now = Utc::now();
    for item in extracted {
        let scope = match (item.scope, burst.qq_group_id) {
            (QuietScopeKind::Group, None) => QuietScopeKind::Person,
            (scope, _) => scope,
        };
        let person_id = (scope == QuietScopeKind::Person).then_some(burst.person_id);
        let conversation_id = match scope {
            QuietScopeKind::Group | QuietScopeKind::Person => Some(burst.conversation_id),
            QuietScopeKind::Global => None,
        };
        let related = resolve_related(&item.related, promises, threads, feeling_ids);
        let due_at = if policy.callback_enabled
            && item.salience + f32::EPSILON >= policy.callback_min_salience
        {
            item.callback_offset_minutes
                .map(|minutes| now + Duration::minutes(minutes))
        } else {
            None
        };
        let expires_at = if item.salience + f32::EPSILON >= EPISODE_PROTECTED_SALIENCE {
            None
        } else {
            Some(now + Duration::days(DEFAULT_RETENTION_DAYS))
        };
        let stored = BehavioralItem::episode(
            scope,
            person_id,
            conversation_id,
            item.key,
            item.summary,
            item.valence,
            item.salience,
            burst.first_at,
            burst.last_at,
            related,
            person_id.into_iter().collect(),
            now,
            due_at,
            expires_at,
            item.confidence,
        );
        quiet_commitment::record_episode(stored, burst.qq_group_id, Some(burst.qq_user_id));
    }
}

#[must_use]
pub(crate) fn followups_ready(now: DateTime<Utc>) -> Vec<DueEpisodeFollowup> {
    let policy = EpisodePolicy::from_config();
    if !policy.enabled
        || !policy.callback_enabled
        || crate::own_promise::in_night_hours(now.with_timezone(&chrono::Local))
    {
        return Vec::new();
    }
    let mut due = quiet_commitment::due_episode_followups();
    due.retain(|item| item.brief.salience + f32::EPSILON >= policy.callback_min_salience);
    let Ok(mut attempts) = followup_attempts().lock() else {
        due.truncate(MAX_EPISODE_FOLLOWUPS_DUE);
        return due;
    };
    attempts.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(86_400));
    due.retain(|item| {
        attempts
            .get(&item.brief.id)
            .is_none_or(|at| at.elapsed() >= FOLLOWUP_RETRY)
    });
    due.truncate(MAX_EPISODE_FOLLOWUPS_DUE);
    due
}

pub(crate) fn mark_followup_attempted(id: BehavioralItemId) {
    if let Ok(mut attempts) = followup_attempts().lock() {
        attempts.insert(id, Instant::now());
    }
}

pub(crate) fn mark_followup_delivered(id: BehavioralItemId) {
    quiet_commitment::clear_episode_due(id);
    if let Ok(mut attempts) = followup_attempts().lock() {
        attempts.remove(&id);
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use yunxi_core::episode_burst_ready;

    fn gates() -> EpisodeCallbackGates {
        EpisodeCallbackGates {
            enabled: true,
            callback_enabled: true,
            quiet: false,
            night: false,
            daily_limit_reached: false,
            cooldown_active: false,
            relationship_level: 4,
            min_relationship_level: 3,
            affinity_ok: true,
        }
    }

    #[test]
    fn callback_allows_a_known_person_in_daytime_when_explicitly_on() {
        assert!(gates().allow());
    }

    #[test]
    fn kill_switch_or_default_off_blocks_callback() {
        assert!(
            !EpisodeCallbackGates {
                enabled: false,
                ..gates()
            }
            .allow()
        );
        assert!(
            !EpisodeCallbackGates {
                callback_enabled: false,
                ..gates()
            }
            .allow()
        );
    }

    #[test]
    fn existing_hard_gates_block_callback() {
        assert!(
            !EpisodeCallbackGates {
                quiet: true,
                ..gates()
            }
            .allow()
        );
        assert!(
            !EpisodeCallbackGates {
                night: true,
                ..gates()
            }
            .allow()
        );
        assert!(
            !EpisodeCallbackGates {
                daily_limit_reached: true,
                ..gates()
            }
            .allow()
        );
        assert!(
            !EpisodeCallbackGates {
                cooldown_active: true,
                ..gates()
            }
            .allow()
        );
        assert!(
            !EpisodeCallbackGates {
                relationship_level: 1,
                min_relationship_level: 3,
                ..gates()
            }
            .allow()
        );
        assert!(
            !EpisodeCallbackGates {
                affinity_ok: false,
                ..gates()
            }
            .allow()
        );
    }

    #[test]
    fn parse_episodes_drops_protocol_and_low_confidence() {
        assert!(
            parse_episodes(
                "[[REPLY_ACTION]]{\"episodes\":[{\"key\":\"talk\",\"summary\":\"x\",\"valence\":0.2,\"salience\":0.8,\"scope\":\"person\",\"confidence\":1.0}]}",
                0.7
            )
            .is_empty()
        );
        assert!(
            parse_episodes(
                r#"{"episodes":[{"key":"talk","summary":"那晚你们熬夜聊到很晚","valence":0.3,"salience":0.6,"scope":"person","confidence":0.4}]}"#,
                0.7
            )
            .is_empty()
        );
        let parsed = parse_episodes(
            r#"{"episodes":[{"key":"late_night_talk","summary":"那晚你们熬夜聊到很晚","valence":0.4,"salience":0.7,"scope":"person","related":[],"callback_offset_minutes":null,"confidence":0.9}]}"#,
            0.7,
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].key, "late_night_talk");
        assert_eq!(parsed[0].summary, "那晚你们熬夜聊到很晚");
    }

    #[test]
    fn parse_episodes_rejects_keyword_like_bare_text() {
        assert!(parse_episodes("上周你说我们熬夜聊天", 0.7).is_empty());
        assert!(parse_episodes("{}", 0.7).is_empty());
        assert!(
            parse_episodes(
                r#"{"episodes":[{"key":"Quiet","summary":"x","valence":0.1,"salience":0.5,"scope":"person","confidence":0.9}]}"#,
                0.7
            )
            .is_empty()
        );
    }

    #[test]
    fn consolidation_boundary_is_idle_or_overflow_not_every_turn() {
        let now = Utc::now();
        assert!(!episode_burst_ready(
            1,
            now - Duration::minutes(20),
            now,
            Duration::minutes(10),
            2,
            24
        ));
        assert!(episode_burst_ready(
            4,
            now - Duration::minutes(12),
            now,
            Duration::minutes(10),
            2,
            24
        ));
        assert!(episode_burst_ready(
            24,
            now,
            now,
            Duration::minutes(10),
            2,
            24
        ));
    }

    #[test]
    fn mocked_gateway_writes_an_episode_from_a_closed_burst() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let burst = Burst {
                    person_id: PersonId::new(),
                    conversation_id: ConversationId::new(),
                    qq_group_id: None,
                    qq_user_id: 88_888_888,
                    first_at: Utc::now() - Duration::hours(2),
                    last_at: Utc::now() - Duration::minutes(20),
                    turns: vec![
                        BurstTurn {
                            inbound: "今晚别睡了，把那局聊完".to_owned(),
                            reply: Some("好，那就聊到天亮".to_owned()),
                            at: Utc::now() - Duration::hours(2),
                        },
                        BurstTurn {
                            inbound: "真的聊了好久".to_owned(),
                            reply: Some("嗯，今晚挺好的".to_owned()),
                            at: Utc::now() - Duration::minutes(20),
                        },
                    ],
                };
                crate::model::llm_mock::with_mock_model(
                    "episode burst consolidate",
                    |_| {
                        r#"{"episodes":[{"key":"late_night_talk","summary":"那晚你们熬夜聊到很晚","valence":0.5,"salience":0.72,"scope":"person","related":[],"callback_offset_minutes":null,"confidence":0.91}]}"#.to_string()
                    },
                    async {
                        consolidate_burst(burst.clone()).await;
                    },
                )
                .await;
                let params = crate::config::get().episode().scale_params();
                let open = crate::quiet_commitment::episodes_for(
                    Some(burst.person_id),
                    Some(burst.conversation_id),
                    &params,
                );
                assert!(
                    open.iter().any(|item| item.key == "late_night_talk"),
                    "mocked consolidation must write a behavioral episode"
                );
            });
    }
}
