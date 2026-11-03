//! Semantic retrieval ranking for long-term memory.
//!
//! Prompt injection used to rank by CJK-bigram / substring overlap
//! (`STRPOS` + `lexical_terms`). A 3-character group message like「差一点」
//! therefore matched dozens of memories that merely contained「一点」.
//!
//! This module ranks with:
//! - embedding cosine when the host supplies it
//! - a rare-hit evidence score (no stopword / keyword lists): terms that show
//!   up across the candidate pool do not count, so common overlap alone cannot
//!   open the gate
//! - half-life freshness and salience, which reorder rows that already passed
//!   and cannot carry a weak match through the gate
//! - per-source and total budgets, and MMR diversity
//!
//! Profile / preference / fact rows that share a fact key keep only the latest.
//! Short or low-information queries retrieve little or nothing. The host kill
//! switch (`RetrievalPolicy::enabled = false`) restores the lexicographic
//! overlap ranker.

use crate::identity::PersonId;
use crate::memory::{
    MAX_MEMORY_QUERY_BYTES, MEMORY_PROTECTED_IMPORTANCE, Memory, MemoryId, MemoryKind, MemoryScope,
    SPEAKER_TAG_PREFIX, attributed_turn_text, speaker_from_tags,
};
use crate::perception::event::EventType;
use crate::state::working::CompactEvent;
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use uuid::Uuid;

/// Policy version written to the recall ledger when semantic ranking is on.
///
/// `2026-10.4` → `2026-10.5`: drop her own just-sent conversation replies from
/// recall, and cap ledger rows at (above cutoff ∪ top N).
///
/// `2026-10.5` → `2026-10.6`: rare-hit evidence gate (freshness and importance
/// only rank), half-life freshness, and fact-key supersede.
pub const SEMANTIC_RETRIEVAL_POLICY: &str = "semantic-mmr@2026-10.6";
/// Writeback tag on her own outgoing conversation line.
pub const OWN_OUTGOING_TAG: &str = "own_reply";
/// Drop own outgoing conversation memories newer than this many seconds.
pub const DEFAULT_EXCLUDE_OWN_OUTGOING_SECS: i64 = 300;
/// Ledger: always keep this many top-ranked candidates for eval, even below cutoff.
pub const DEFAULT_RECALL_LEDGER_TOP_N: usize = 16;
/// Hard cap on recall-ledger rows written per recall.
pub const DEFAULT_RECALL_LEDGER_MAX_ROWS: usize = 48;
/// Policy version of the lexicographic overlap ranker (kill-switch path).
pub const LEGACY_RETRIEVAL_POLICY: &str = "fusion-lexicographic@2026-09.2";
/// Lexical evidence floor (`0.0..=1.0`). Common-pool overlap scores 0 and
/// cannot clear this on freshness or importance alone.
pub const DEFAULT_EVIDENCE_MIN: f32 = 0.25;
/// Conversation / event / emotion freshness half-life, in days.
/// Score is `2^(-age_days / half_life)`.
pub const DEFAULT_FRESHNESS_HALF_LIFE_DAYS: f32 = 30.0;
/// Profile / fact / preference half-life, in days. `0` means these rows do
/// not fade. The default is long enough that a month barely moves them.
pub const DEFAULT_FACT_FRESHNESS_HALF_LIFE_DAYS: f32 = 3_650.0;
/// Tag prefix for an agreement-style fact key (`fact_key:coffee`).
/// Profile `subject` is the same kind of key and wins when both are set.
pub const FACT_KEY_TAG_PREFIX: &str = "fact_key:";
/// Saturates the sum of rare-hit IDF into `0.0..=1.0`.
const EVIDENCE_SATURATE: f32 = 0.5;
/// A pool smaller than this has no stable "common" background, except terms
/// that appear in every row.
const COMMON_POOL_FLOOR: usize = 6;

/// Default recent-turn window used to form the retrieval query.
pub const DEFAULT_RETRIEVAL_WINDOW_TURNS: usize = 6;

const CJK_NGRAM: usize = 2;
const ASCII_MIN_TOKEN: usize = 2;
const DISCOVERY_ASCII_MIN: usize = 4;
const DISCOVERY_CJK_MIN: usize = 2;
const DISCOVERY_CJK_TRIGRAM: usize = 3;
const DISCOVERY_MAX_TERMS: usize = 64;
const FRESHNESS_HORIZON_DAYS: i64 = 365;

/// Host-tunable retrieval knobs. `enabled = false` is the kill switch.
#[derive(Debug, Clone, PartialEq)]
pub struct RetrievalPolicy {
    /// When false, callers must use [`legacy_select_memories`].
    pub enabled: bool,
    /// Combined score floor for an ordinary query (`0.0..=1.0`).
    pub min_score: f32,
    /// Raised floor used when [`query_is_uninformative`] is true.
    pub short_query_min_score: f32,
    /// Maximum memories injected into a prompt across sources.
    pub total_budget: usize,
    /// Approximate character budget for injected memory content.
    pub token_budget_chars: usize,
    /// Maximum memories returned by one store recall.
    pub per_source_budget: usize,
    /// MMR trade-off: `1.0` is pure relevance, `0.0` is pure diversity.
    pub mmr_lambda: f32,
    /// Hard-dedup only when char n-gram Jaccard reaches this (`0.0..=1.0`).
    /// Distinct same-topic facts such as「他喜欢爵士」/「他去看了爵士演出」
    /// sit well below 0.8; punctuation twins sit at 1.0.
    pub near_duplicate_jaccard: f32,
    /// Hard-dedup when both rows have embeddings and their cosine reaches this.
    pub near_duplicate_cosine: f32,
    /// Recent conversation turns folded into the retrieval query.
    pub window_turns: usize,
    /// Queries at or below this many non-space characters are uninformative
    /// unless they still carry rare n-grams.
    pub uninformative_char_ceiling: usize,
    pub semantic_weight: f32,
    pub idf_weight: f32,
    pub recency_weight: f32,
    pub salience_weight: f32,
    pub participant_weight: f32,
    /// Exclude her own Conversation-kind replies from the last N seconds.
    pub exclude_own_outgoing_secs: i64,
    /// Recall ledger: keep all above-cutoff candidates plus this many top rows.
    pub recall_ledger_top_n: usize,
    /// Recall ledger hard cap (above-cutoff ∪ top N, then truncated).
    pub recall_ledger_max_rows: usize,
    /// Rare-hit evidence floor. Freshness and importance do not count toward it.
    pub evidence_min: f32,
    /// Half-life in days for chat-like memories (`2^(-days/half_life)`).
    pub freshness_half_life_days: f32,
    /// Half-life in days for profile / fact / preference. `0` disables fade.
    pub fact_freshness_half_life_days: f32,
}

impl RetrievalPolicy {
    /// Production defaults. Tight budgets: a few genuinely relevant items, or none.
    #[must_use]
    pub const fn semantic_default() -> Self {
        Self {
            enabled: true,
            min_score: 0.35,
            short_query_min_score: 0.55,
            total_budget: 8,
            token_budget_chars: 1_600,
            per_source_budget: 4,
            mmr_lambda: 0.7,
            near_duplicate_jaccard: 0.8,
            near_duplicate_cosine: 0.95,
            window_turns: DEFAULT_RETRIEVAL_WINDOW_TURNS,
            uninformative_char_ceiling: 6,
            semantic_weight: 0.50,
            idf_weight: 0.20,
            recency_weight: 0.15,
            salience_weight: 0.10,
            participant_weight: 0.05,
            exclude_own_outgoing_secs: DEFAULT_EXCLUDE_OWN_OUTGOING_SECS,
            recall_ledger_top_n: DEFAULT_RECALL_LEDGER_TOP_N,
            recall_ledger_max_rows: DEFAULT_RECALL_LEDGER_MAX_ROWS,
            evidence_min: DEFAULT_EVIDENCE_MIN,
            freshness_half_life_days: DEFAULT_FRESHNESS_HALF_LIFE_DAYS,
            fact_freshness_half_life_days: DEFAULT_FACT_FRESHNESS_HALF_LIFE_DAYS,
        }
    }

    /// Kill-switch payload: callers should take the legacy path instead.
    #[must_use]
    pub const fn legacy() -> Self {
        let mut policy = Self::semantic_default();
        policy.enabled = false;
        policy.total_budget = 32;
        policy.per_source_budget = 32;
        policy
    }

    #[must_use]
    fn cutoff_for(&self, query: &str) -> f32 {
        if query_is_uninformative(query, self) {
            self.short_query_min_score
        } else {
            self.min_score
        }
    }

    /// Cap injection budgets at the caller's requested K.
    ///
    /// `MemoryQuery::limit` is the store contract; MMR must not return 4
    /// weakly overlapping extras when the caller asked for 2.
    #[must_use]
    pub fn with_result_limit(&self, limit: usize) -> Self {
        let mut policy = self.clone();
        let cap = limit.max(1);
        policy.per_source_budget = policy.per_source_budget.min(cap);
        policy.total_budget = policy.total_budget.min(cap);
        policy
    }
}

/// Where a candidate came from. Used for per-source budgets and traces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RetrievalSource {
    Conversation,
    Person,
    /// Reserved for when open-loop / Mind / episode stores rank through
    /// [`select_memories`]. Today those paths are list-or-skip, not scored.
    #[allow(dead_code)]
    OpenLoop,
    #[allow(dead_code)]
    Mind,
    #[allow(dead_code)]
    Episode,
    #[allow(dead_code)]
    Profile,
    Other,
}

impl RetrievalSource {
    #[must_use]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Person => "person",
            Self::OpenLoop => "open_loop",
            Self::Mind => "mind",
            Self::Episode => "episode",
            Self::Profile => "profile",
            Self::Other => "other",
        }
    }

    #[must_use]
    fn from_scope(scope: MemoryScope) -> Self {
        match scope {
            MemoryScope::Conversation(_) => Self::Conversation,
            MemoryScope::Person(_) => Self::Person,
            MemoryScope::Global => Self::Other,
        }
    }
}

/// One scored candidate, before or after the floor / MMR cut.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredMemory {
    pub memory: Memory,
    pub(crate) source: RetrievalSource,
    pub combined: f32,
    pub semantic: f32,
    pub idf: f32,
    /// Rare-hit evidence in `0.0..=1.0`. This is the lexical gate, not a rank bonus.
    pub evidence: f32,
    pub recency: f32,
    pub salience: f32,
    pub participant: f32,
}

/// Auditable outcome of one selection pass.
#[derive(Debug, Clone, PartialEq)]
pub struct RetrievalDecision {
    pub policy_version: &'static str,
    pub query: String,
    pub query_information: f32,
    pub cutoff: f32,
    pub uninformative: bool,
    /// Lexical evidence floor used for this decision.
    pub evidence_min: f32,
    pub candidates: Vec<ScoredMemory>,
    pub selected: Vec<ScoredMemory>,
}

impl RetrievalDecision {
    /// Compact one-line trace for logs / `decision_reason` / replay.
    #[must_use]
    pub fn format_trace(&self) -> String {
        let mut scores = String::new();
        for (index, item) in self.candidates.iter().take(12).enumerate() {
            if index > 0 {
                scores.push(',');
            }
            let kept = self
                .selected
                .iter()
                .any(|selected| selected.memory.id() == item.memory.id());
            let mark = if kept { "+" } else { "-" };
            let _ = write!(
                scores,
                "{mark}{:.2}/s{:.2}/e{:.2}/{}",
                item.combined,
                item.semantic,
                item.evidence,
                item.source.as_str()
            );
        }
        format!(
            "policy={} q_chars={} q_info={:.3} cutoff={:.2} emin={:.2} uninf={} cand={} inj={} scores=[{}]",
            self.policy_version,
            self.query.chars().filter(|c| !c.is_whitespace()).count(),
            self.query_information,
            self.cutoff,
            self.evidence_min,
            self.uninformative as u8,
            self.candidates.len(),
            self.selected.len(),
            scores
        )
    }

    #[must_use]
    pub fn injected_memories(&self) -> Vec<Memory> {
        self.selected
            .iter()
            .map(|item| item.memory.clone())
            .collect()
    }
}

/// Her own just-sent conversation line. Tagged writeback replies, still inside
/// the recent-turn window, must not be recalled as "memory" of the user.
#[must_use]
pub fn is_recent_own_outgoing(memory: &Memory, now: DateTime<Utc>, within_secs: i64) -> bool {
    if memory.kind() != MemoryKind::Conversation {
        return false;
    }
    let age = now
        .signed_duration_since(memory.occurred_at())
        .num_seconds();
    if within_secs <= 0 || age < 0 || age > within_secs {
        return false;
    }
    memory.tags().iter().any(|tag| tag == OWN_OUTGOING_TAG)
}

/// Ledger rows: every candidate above cutoff, plus the top N overall, then a
/// hard cap. Near-misses stay available for eval without writing hundreds of
/// rows per recall.
#[must_use]
pub fn ledger_records_for_eval(
    candidates: &[ScoredMemory],
    cutoff: f32,
    top_n: usize,
    max_rows: usize,
) -> Vec<&ScoredMemory> {
    if max_rows == 0 || candidates.is_empty() {
        return Vec::new();
    }
    let mut keep = vec![false; candidates.len()];
    for (index, item) in candidates.iter().enumerate() {
        if item.combined + f32::EPSILON >= cutoff {
            keep[index] = true;
        }
    }
    for selected in keep.iter_mut().take(top_n) {
        *selected = true;
    }
    keep.iter()
        .enumerate()
        .filter(|(_, selected)| **selected)
        .map(|(index, _)| &candidates[index])
        .take(max_rows)
        .collect()
}

/// Pieces used to build a retrieval query from the conversation window.
#[derive(Debug, Clone, Copy)]
pub struct RetrievalQueryParts<'a> {
    pub speaker: Option<PersonId>,
    pub topic: Option<&'a str>,
    pub window: &'a [CompactEvent],
    pub current: &'a str,
    pub max_turns: usize,
}

/// Lexical / embedding query plus the speakers who said those lines.
///
/// Ranking, discovery, and the embedder see [`Self::text`] only. Speaker ids
/// stay structured so a later join can use tag equality (`speaker:<uuid>`)
/// without putting a UUID into uninformative / IDF / STRPOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormedRetrievalQuery {
    text: String,
    speakers: Vec<PersonId>,
}

impl FormedRetrievalQuery {
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn speakers(&self) -> &[PersonId] {
        &self.speakers
    }
}

impl std::ops::Deref for FormedRetrievalQuery {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl AsRef<str> for FormedRetrievalQuery {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl From<FormedRetrievalQuery> for String {
    fn from(value: FormedRetrievalQuery) -> Self {
        value.text
    }
}

impl fmt::Display for FormedRetrievalQuery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

/// Build the retrieval query from recent inbound turns and the current line.
///
/// Truncates to [`MAX_MEMORY_QUERY_BYTES`], keeping the current utterance.
/// `MessageSent` lines stay out of the lexical query — they are her own
/// outgoing text and must not drive recall. Speaker ids are collected
/// separately; they are not interpolated into the string.
///
/// Host media markers in history (`[图片：一只猫]`, `[图片，未查看]`, `[语音]`)
/// are protocol tokens, not user keywords: a payload after `：`/`:` is kept,
/// a marker with no payload is dropped so placeholders cannot drive recall.
#[must_use]
pub fn form_retrieval_query(parts: RetrievalQueryParts<'_>) -> FormedRetrievalQuery {
    let mut speakers = Vec::new();
    let push_speaker = |speakers: &mut Vec<PersonId>, speaker: Option<PersonId>| {
        if let Some(person_id) = speaker
            && !speakers.contains(&person_id)
        {
            speakers.push(person_id);
        }
    };
    push_speaker(&mut speakers, parts.speaker);

    let mut lines = Vec::new();
    if let Some(topic) = parts
        .topic
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(history_for_retrieval)
        .filter(|value| !value.is_empty())
    {
        lines.push(topic);
    }
    let turns: Vec<String> = parts
        .window
        .iter()
        .filter(|event| event.event_type == EventType::MessageReceived)
        .filter_map(|event| {
            let cleaned = history_for_retrieval(event.text.as_deref()?);
            if cleaned.is_empty() {
                return None;
            }
            push_speaker(&mut speakers, event.person_id);
            let utterance = attributed_turn_text(event.person_id, &cleaned);
            (!utterance.is_empty()).then_some(utterance)
        })
        .collect();
    let keep = parts.max_turns.max(1);
    let start = turns.len().saturating_sub(keep);
    for text in &turns[start..] {
        push_unique_line(&mut lines, text);
    }
    let current = history_for_retrieval(parts.current);
    if !current.is_empty() {
        let current = attributed_turn_text(parts.speaker, &current);
        if !current.is_empty() {
            push_unique_line(&mut lines, &current);
        }
    }
    let mut joined = lines.join("\n");
    if joined.len() > MAX_MEMORY_QUERY_BYTES {
        // Drop oldest context first; the current utterance must survive.
        while joined.len() > MAX_MEMORY_QUERY_BYTES && lines.len() > 1 {
            lines.remove(0);
            joined = lines.join("\n");
        }
        if joined.len() > MAX_MEMORY_QUERY_BYTES {
            let mut end = MAX_MEMORY_QUERY_BYTES;
            while end > 0 && !joined.is_char_boundary(end) {
                end -= 1;
            }
            joined.truncate(end);
        }
    }
    FormedRetrievalQuery {
        text: joined,
        speakers,
    }
}

fn push_unique_line(lines: &mut Vec<String>, text: &str) {
    if lines.last().is_some_and(|last| last == text) {
        return;
    }
    lines.push(text.to_owned());
}

/// Keep caption / card payload; drop empty host markers.
///
/// A `[…]` span is a host marker only when its interior starts with CJK
/// (the labels the host writes: 图片 / 语音 / 转发消息 / …). ASCII brackets
/// like `arr[0]` stay untouched. Payload is the text after the first colon.
fn history_for_retrieval(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] == '['
            && let Some(close) = chars[index + 1..]
                .iter()
                .position(|character| *character == ']')
        {
            let inner_start = index + 1;
            let inner_end = index + 1 + close;
            let inner: String = chars[inner_start..inner_end].iter().collect();
            let trimmed_inner = inner.trim();
            if trimmed_inner.chars().next().is_some_and(is_cjk) {
                if let Some(payload) = marker_payload(trimmed_inner) {
                    push_retrieval_chunk(&mut out, payload);
                }
                index = inner_end + 1;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn marker_payload(inner: &str) -> Option<&str> {
    let payload = inner
        .split_once('：')
        .or_else(|| inner.split_once(':'))
        .map(|(_, rest)| rest.trim())
        .filter(|rest| !rest.is_empty())?;
    Some(payload)
}

fn push_retrieval_chunk(out: &mut String, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str(chunk);
}

/// Character-count / entropy prior in `0.0..=1.0`. Short chatter is near zero.
#[must_use]
pub fn query_information(query: &str) -> f32 {
    let terms = information_terms(query);
    if terms.is_empty() {
        return 0.0;
    }
    let chars = query.chars().filter(|c| !c.is_whitespace()).count();
    let unique: HashSet<char> = query
        .chars()
        .filter(|c| c.is_alphanumeric() || is_cjk(*c))
        .collect();
    let length_prior = (chars as f32 / 12.0).clamp(0.0, 1.0);
    let unique_prior = (unique.len() as f32 / 8.0).clamp(0.0, 1.0);
    let gram_prior = (terms.len() as f32 / (terms.len() as f32 + 3.0)).clamp(0.0, 1.0);
    let entropy = char_entropy(query);
    (0.35 * length_prior + 0.25 * unique_prior + 0.25 * gram_prior + 0.15 * entropy).clamp(0.0, 1.0)
}

/// A query that should retrieve little or nothing on its own.
#[must_use]
pub fn query_is_uninformative(query: &str, policy: &RetrievalPolicy) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    // An ASCII token of length >= 4 is already a word/identifier ("Rust"),
    // not chatter. Measured by run length, not a word list.
    if has_distinctive_ascii_token(trimmed) {
        return false;
    }
    let chars = trimmed.chars().filter(|c| !c.is_whitespace()).count();
    let terms = information_terms(trimmed);
    let info = query_information(trimmed);
    chars <= policy.uninformative_char_ceiling && (terms.len() <= 2 || info < 0.42)
}

fn has_distinctive_ascii_token(value: &str) -> bool {
    let mut run = 0usize;
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            run = run.saturating_add(1);
            if run >= DISCOVERY_ASCII_MIN {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Distinctive tokens used to discover SQL candidates on the semantic path.
///
/// [`crate::mind::lexical_terms`] emits CJK bigrams. Bigrams of「差一点」
/// include「一点」, which is the production incident. Discovery therefore
/// keeps whole CJK runs (and trigrams of longer runs) plus ASCII tokens of
/// length ≥ 4, never sliding bigrams of a short chatter query.
#[must_use]
pub fn discovery_terms(value: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut ascii = String::new();
    let mut cjk = Vec::new();
    let flush_ascii = |buffer: &mut String, terms: &mut Vec<String>| {
        if buffer.len() >= DISCOVERY_ASCII_MIN {
            push_unique_discovery(terms, std::mem::take(buffer));
        } else {
            buffer.clear();
        }
    };
    let flush_cjk = |buffer: &mut Vec<char>, terms: &mut Vec<String>| {
        if buffer.len() >= DISCOVERY_CJK_MIN {
            push_unique_discovery(terms, buffer.iter().collect());
        }
        if buffer.len() > DISCOVERY_CJK_TRIGRAM {
            for window in buffer.windows(DISCOVERY_CJK_TRIGRAM) {
                push_unique_discovery(terms, window.iter().collect());
            }
        }
        buffer.clear();
    };
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk, &mut terms);
            ascii.push(character);
        } else if is_cjk(character) {
            flush_ascii(&mut ascii, &mut terms);
            cjk.push(character);
        } else {
            flush_ascii(&mut ascii, &mut terms);
            flush_cjk(&mut cjk, &mut terms);
        }
        if terms.len() >= DISCOVERY_MAX_TERMS {
            return terms;
        }
    }
    flush_ascii(&mut ascii, &mut terms);
    flush_cjk(&mut cjk, &mut terms);
    terms
}

fn push_unique_discovery(terms: &mut Vec<String>, term: String) {
    if terms.len() < DISCOVERY_MAX_TERMS && !terms.contains(&term) {
        terms.push(term);
    }
}

/// Semantic (or IDF-fallback) selection with floor, budgets, and MMR.
#[must_use]
pub fn select_memories(
    memories: &[Memory],
    query: &str,
    now: DateTime<Utc>,
    speaker: Option<PersonId>,
    semantic_scores: &HashMap<Uuid, f32>,
    policy: &RetrievalPolicy,
) -> RetrievalDecision {
    select_memories_with_embeddings(
        memories,
        query,
        now,
        speaker,
        semantic_scores,
        &HashMap::new(),
        policy,
    )
}

/// Same as [`select_memories`], with per-row embedding vectors for pairwise
/// cosine near-duplicate detection.
#[must_use]
fn select_memories_with_embeddings(
    memories: &[Memory],
    query: &str,
    now: DateTime<Utc>,
    speaker: Option<PersonId>,
    semantic_scores: &HashMap<Uuid, f32>,
    embedding_vectors: &HashMap<Uuid, Vec<f32>>,
    policy: &RetrievalPolicy,
) -> RetrievalDecision {
    let query = query.trim();
    let uninformative = query_is_uninformative(query, policy);
    let cutoff = policy.cutoff_for(query);
    let info = query_information(query);
    let has_semantic = memories
        .iter()
        .any(|memory| semantic_scores.contains_key(&memory.id().into_uuid()));

    if query.is_empty() {
        return RetrievalDecision {
            policy_version: SEMANTIC_RETRIEVAL_POLICY,
            query: String::new(),
            query_information: 0.0,
            cutoff,
            uninformative: true,
            evidence_min: policy.evidence_min,
            candidates: Vec::new(),
            selected: Vec::new(),
        };
    }
    if uninformative && !has_semantic {
        return RetrievalDecision {
            policy_version: SEMANTIC_RETRIEVAL_POLICY,
            query: query.to_owned(),
            query_information: info,
            cutoff,
            uninformative: true,
            evidence_min: policy.evidence_min,
            candidates: Vec::new(),
            selected: Vec::new(),
        };
    }

    let memories: Vec<&Memory> = memories
        .iter()
        .filter(|memory| !is_recent_own_outgoing(memory, now, policy.exclude_own_outgoing_secs))
        .collect();
    let memories = retain_latest_fact_keys(memories);
    let corpus: Vec<&str> = memories.iter().map(|memory| memory.content()).collect();
    let idf = IdfTable::from_documents(&corpus);
    let searchables: Vec<String> = memories
        .iter()
        .map(|memory| retrieval_searchable(memory))
        .collect();
    let searchable_refs: Vec<&str> = searchables.iter().map(String::as_str).collect();
    let evidence_corpus = EvidenceCorpus::from_documents(&searchable_refs);
    let mut scored: Vec<ScoredMemory> = memories
        .iter()
        .map(|memory| {
            score_memory(
                memory,
                query,
                now,
                speaker,
                semantic_scores
                    .get(&memory.id().into_uuid())
                    .copied()
                    .unwrap_or(0.0),
                &RankTables {
                    idf: &idf,
                    evidence: &evidence_corpus,
                },
                policy,
            )
        })
        .collect();
    scored.sort_by(|left, right| {
        right
            .combined
            .total_cmp(&left.combined)
            .then_with(|| right.memory.importance().cmp(&left.memory.importance()))
            .then_with(|| right.memory.occurred_at().cmp(&left.memory.occurred_at()))
            .then_with(|| right.memory.id().cmp(&left.memory.id()))
    });

    // The gate is evidence or a strong embedding. Combined score still orders
    // the survivors, but recency / importance must not open it.
    let passing: Vec<ScoredMemory> = scored
        .iter()
        .filter(|item| passes_evidence_gate(item, policy, cutoff))
        .cloned()
        .collect();

    let selected = mmr_select(passing, query, &idf, embedding_vectors, policy);
    RetrievalDecision {
        policy_version: SEMANTIC_RETRIEVAL_POLICY,
        query: query.to_owned(),
        query_information: info,
        cutoff,
        uninformative,
        evidence_min: policy.evidence_min,
        candidates: scored,
        selected,
    }
}

/// Lexicographic overlap ranker used by the kill switch and the eval baseline.
#[must_use]
pub fn legacy_select_memories(
    memories: &[Memory],
    query: &str,
    now: DateTime<Utc>,
    limit: usize,
) -> Vec<Memory> {
    let mut ranked = latest_by_fact_key(memories);
    ranked.sort_by(|left, right| {
        legacy_rank(right, query, now)
            .cmp(&legacy_rank(left, query, now))
            .then_with(|| right.occurred_at().cmp(&left.occurred_at()))
            .then_with(|| right.created_at().cmp(&left.created_at()))
            .then_with(|| right.id().cmp(&left.id()))
    });
    ranked.truncate(limit.max(1));
    ranked
}

/// Dedup near-duplicate contents then apply the total / token budget.
#[must_use]
pub fn apply_injection_budget(
    memories: Vec<Memory>,
    _query: &str,
    policy: &RetrievalPolicy,
) -> Vec<Memory> {
    if !policy.enabled {
        return memories
            .into_iter()
            .filter(|memory| memory.kind() != MemoryKind::Profile)
            .take(32)
            .collect();
    }
    let mut kept: Vec<Memory> = Vec::new();
    let mut used_chars = 0usize;
    for memory in memories {
        if memory.kind() == MemoryKind::Profile {
            continue;
        }
        if kept.iter().any(|existing| existing.id() == memory.id()) {
            continue;
        }
        if kept.iter().any(|existing| {
            contents_are_near_identical(existing.content(), memory.content(), None, None, policy)
        }) {
            continue;
        }
        let extra = memory.content().chars().count();
        if !kept.is_empty() && used_chars.saturating_add(extra) > policy.token_budget_chars {
            continue;
        }
        if kept.len() >= policy.total_budget {
            break;
        }
        used_chars = used_chars.saturating_add(extra);
        kept.push(memory);
    }
    kept
}

struct RankTables<'a> {
    idf: &'a IdfTable,
    evidence: &'a EvidenceCorpus,
}

fn score_memory(
    memory: &Memory,
    query: &str,
    now: DateTime<Utc>,
    speaker: Option<PersonId>,
    semantic: f32,
    tables: &RankTables<'_>,
    policy: &RetrievalPolicy,
) -> ScoredMemory {
    let searchable = retrieval_searchable(memory);
    let idf_score = tables.idf.cosine(query, &searchable);
    let evidence = tables.evidence.evidence(query, &searchable);
    let recency = freshness_unit(memory, now, policy);
    let salience = (f32::from(memory.importance()) / 100.0).max(
        if memory.importance() >= MEMORY_PROTECTED_IMPORTANCE {
            0.7
        } else {
            0.0
        },
    );
    let participant = participant_unit(memory, speaker);
    let semantic = semantic.clamp(0.0, 1.0);
    let (w_sem, w_lex) = if semantic > 0.0 {
        (policy.semantic_weight, policy.idf_weight)
    } else {
        (0.0, policy.semantic_weight + policy.idf_weight)
    };
    let relevance = w_sem * semantic + w_lex * evidence;
    let secondary = policy.recency_weight * recency
        + policy.salience_weight * salience
        + policy.participant_weight * participant;
    // Recency / salience / participant may rerank among rows that already
    // cleared the evidence gate, but they must not outweigh that evidence.
    // Person-scope recall sets participant=1.0 for every row; without this
    // cap, shared-marker chatter cleared a 0.35 combined floor.
    let combined = (relevance + secondary.min(relevance)).clamp(0.0, 1.0);
    ScoredMemory {
        memory: memory.clone(),
        source: RetrievalSource::from_scope(memory.scope()),
        combined,
        semantic,
        idf: idf_score,
        evidence,
        recency,
        salience,
        participant,
    }
}

/// Lexical gate or a strong embedding. Either channel has to clear its own
/// floor; adding freshness on top of a weak channel does not.
fn retrieval_searchable(memory: &Memory) -> String {
    let tags: Vec<&str> = memory
        .tags()
        .iter()
        .filter(|tag| !tag.starts_with(SPEAKER_TAG_PREFIX))
        .filter(|tag| !tag.starts_with(FACT_KEY_TAG_PREFIX))
        .map(String::as_str)
        .collect();
    format!("{} {}", memory.content(), tags.join(" "))
}

fn passes_evidence_gate(
    item: &ScoredMemory,
    policy: &RetrievalPolicy,
    semantic_floor: f32,
) -> bool {
    let lexical = item.evidence > 0.0 && item.evidence + f32::EPSILON >= policy.evidence_min;
    let semantic = item.semantic > 0.0 && item.semantic + f32::EPSILON >= semantic_floor;
    lexical || semantic
}

fn participant_unit(memory: &Memory, speaker: Option<PersonId>) -> f32 {
    if let Some(speaker) = speaker
        && speaker_from_tags(memory.tags()) == Some(speaker)
    {
        return 1.0;
    }
    match (memory.scope(), speaker) {
        (MemoryScope::Person(person), Some(speaker)) if person == speaker => 1.0,
        (MemoryScope::Person(_), Some(_)) => 0.0,
        (MemoryScope::Conversation(_), _) => 0.45,
        _ => 0.2,
    }
}

fn freshness_unit(memory: &Memory, now: DateTime<Utc>, policy: &RetrievalPolicy) -> f32 {
    let half_life_days = if uses_long_freshness(memory) {
        policy.fact_freshness_half_life_days
    } else {
        policy.freshness_half_life_days
    };
    if !half_life_days.is_finite() || half_life_days <= 0.0 {
        return 1.0;
    }
    let elapsed = now.signed_duration_since(memory.occurred_at());
    let Ok(elapsed) = elapsed.to_std() else {
        return 1.0;
    };
    let retained = crate::executive::plan::exponential_retention(
        elapsed,
        f64::from(half_life_days) * 86_400.0,
    );
    (retained as f32).clamp(0.0, 1.0)
}

/// Profile, fact, and preference are standing knowledge. Chat, events, and
/// emotion use the short half-life.
fn uses_long_freshness(memory: &Memory) -> bool {
    matches!(
        memory.kind(),
        MemoryKind::Profile | MemoryKind::Fact | MemoryKind::Preference
    )
}

/// Document frequency of lexical terms over this recall's candidate pool.
///
/// Commonness is measured here, not from a word list: a term in every row, or
/// in at least half of a pool of [`COMMON_POOL_FLOOR`] or more, contributes
/// nothing. A hapax still counts.
struct EvidenceCorpus {
    df: HashMap<Term, usize>,
    n: usize,
}

impl EvidenceCorpus {
    fn from_documents(documents: &[&str]) -> Self {
        let mut df: HashMap<Term, usize> = HashMap::new();
        for document in documents {
            let mut seen = HashSet::new();
            for term in information_terms(document) {
                if seen.insert(term.clone()) {
                    *df.entry(term).or_insert(0) += 1;
                }
            }
        }
        Self {
            df,
            n: documents.len(),
        }
    }

    fn evidence(&self, query: &str, document: &str) -> f32 {
        if self.n == 0 {
            return 0.0;
        }
        let doc_terms: HashSet<Term> = information_terms(document).into_iter().collect();
        let mut seen = HashSet::new();
        let mut raw = 0.0_f32;
        for term in information_terms(query) {
            if !seen.insert(term.clone()) || !doc_terms.contains(&term) {
                continue;
            }
            let df = self.df.get(&term).copied().unwrap_or(0);
            raw += term_rarity(df, self.n);
        }
        saturate_evidence(raw)
    }
}

fn term_is_common(df: usize, n: usize) -> bool {
    if df == 0 || n == 0 {
        return false;
    }
    if n >= 2 && df >= n {
        return true;
    }
    n >= COMMON_POOL_FLOOR && df >= 2 && (df as f32) / (n as f32) >= 0.5
}

fn term_rarity(df: usize, n: usize) -> f32 {
    if term_is_common(df, n) {
        return 0.0;
    }
    let idf = ((n.max(1) as f32 + 1.0) / (df.max(1) as f32 + 1.0)).ln();
    if idf > 0.05 { idf } else { 1.0 }
}

fn saturate_evidence(raw: f32) -> f32 {
    if raw <= 0.0 {
        0.0
    } else {
        (raw / (raw + EVIDENCE_SATURATE)).clamp(0.0, 1.0)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FactKey {
    scope: MemoryScope,
    key: String,
}

fn fact_keyed_kind(kind: MemoryKind) -> bool {
    matches!(
        kind,
        MemoryKind::Profile | MemoryKind::Fact | MemoryKind::Preference
    )
}

/// Stable key for profile / agreement rows. Conversation chatter never has one,
/// even if a tag happens to use the prefix.
fn fact_key(memory: &Memory) -> Option<FactKey> {
    if !fact_keyed_kind(memory.kind()) {
        return None;
    }
    let key = memory
        .subject()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            memory.tags().iter().find_map(|tag| {
                let rest = tag.strip_prefix(FACT_KEY_TAG_PREFIX)?.trim();
                (!rest.is_empty()).then(|| rest.to_owned())
            })
        })?;
    Some(FactKey {
        scope: memory.scope(),
        key,
    })
}

fn fact_key_winners<'a>(
    memories: impl IntoIterator<Item = &'a Memory>,
) -> HashMap<FactKey, MemoryId> {
    let mut best: HashMap<FactKey, (DateTime<Utc>, DateTime<Utc>, MemoryId)> = HashMap::new();
    for memory in memories {
        let Some(key) = fact_key(memory) else {
            continue;
        };
        let rank = (memory.occurred_at(), memory.created_at(), memory.id());
        match best.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if rank > *slot.get() {
                    slot.insert(rank);
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(rank);
            }
        }
    }
    best.into_iter()
        .map(|(key, (_, _, id))| (key, id))
        .collect()
}

fn retain_latest_fact_keys(memories: Vec<&Memory>) -> Vec<&Memory> {
    let winners = fact_key_winners(memories.iter().copied());
    memories
        .into_iter()
        .filter(|memory| match fact_key(memory) {
            None => true,
            Some(key) => winners.get(&key) == Some(&memory.id()),
        })
        .collect()
}

/// Drop older profile / preference / fact rows that share a fact key.
///
/// Order of the survivors matches `memories`. Rows without a fact key stay.
#[must_use]
pub fn latest_by_fact_key(memories: &[Memory]) -> Vec<Memory> {
    let winners = fact_key_winners(memories.iter());
    memories
        .iter()
        .filter(|memory| match fact_key(memory) {
            None => true,
            Some(key) => winners.get(&key) == Some(&memory.id()),
        })
        .cloned()
        .collect()
}

fn mmr_select(
    mut passing: Vec<ScoredMemory>,
    _query: &str,
    idf: &IdfTable,
    embedding_vectors: &HashMap<Uuid, Vec<f32>>,
    policy: &RetrievalPolicy,
) -> Vec<ScoredMemory> {
    let budget = policy
        .per_source_budget
        .max(1)
        .min(policy.total_budget.max(1));
    let mut selected = Vec::new();
    let mut per_source: HashMap<RetrievalSource, usize> = HashMap::new();
    while selected.len() < budget && !passing.is_empty() {
        let mut best_index = 0;
        let mut best_mmr = f32::NEG_INFINITY;
        for (index, candidate) in passing.iter().enumerate() {
            let source_count = per_source.get(&candidate.source).copied().unwrap_or(0);
            if source_count >= policy.per_source_budget {
                continue;
            }
            let candidate_vec = embedding_vectors.get(&candidate.memory.id().into_uuid());
            if selected.iter().any(|picked: &ScoredMemory| {
                contents_are_near_identical(
                    picked.memory.content(),
                    candidate.memory.content(),
                    embedding_vectors
                        .get(&picked.memory.id().into_uuid())
                        .map(Vec::as_slice),
                    candidate_vec.map(Vec::as_slice),
                    policy,
                )
            }) {
                continue;
            }
            let redundancy = selected
                .iter()
                .map(|picked: &ScoredMemory| {
                    idf.cosine(picked.memory.content(), candidate.memory.content())
                        .max(ngram_jaccard(
                            picked.memory.content(),
                            candidate.memory.content(),
                        ))
                })
                .fold(0.0_f32, f32::max);
            let mmr =
                policy.mmr_lambda * candidate.combined - (1.0 - policy.mmr_lambda) * redundancy;
            if mmr > best_mmr {
                best_mmr = mmr;
                best_index = index;
            }
        }
        if !best_mmr.is_finite() {
            break;
        }
        let chosen = passing.remove(best_index);
        *per_source.entry(chosen.source).or_insert(0) += 1;
        selected.push(chosen);
    }
    selected
}

fn legacy_rank(memory: &Memory, query: &str, now: DateTime<Utc>) -> (u16, u8, u16) {
    (
        legacy_text_relevance(memory.content(), memory.tags(), query),
        memory.importance(),
        {
            let age_days = now
                .signed_duration_since(memory.occurred_at())
                .num_days()
                .clamp(0, FRESHNESS_HORIZON_DAYS);
            u16::try_from(
                ((FRESHNESS_HORIZON_DAYS - age_days).saturating_mul(100)) / FRESHNESS_HORIZON_DAYS,
            )
            .unwrap_or(0)
        },
    )
}

fn legacy_text_relevance(content: &str, tags: &[String], query: &str) -> u16 {
    let query = normalize_space(query);
    if query.is_empty() {
        return 0;
    }
    let searchable = normalize_space(&format!("{content} {}", tags.join(" ")));
    let terms = crate::mind::lexical_terms(&query);
    let exact_bonus = if searchable.contains(&query) { 100 } else { 0 };
    if terms.is_empty() {
        return exact_bonus;
    }
    let matched = terms
        .iter()
        .filter(|term| searchable.contains(term.as_str()))
        .count();
    if matched == 0 {
        return 0;
    }
    let coverage = u16::try_from(matched.saturating_mul(100) / terms.len()).unwrap_or(100);
    exact_bonus.saturating_add(coverage)
}

fn normalize_space(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// IDF table over character n-grams / alphanumeric tokens. No stopword list:
/// common n-grams simply receive low IDF from the candidate set itself.
struct IdfTable {
    idf: HashMap<Term, f32>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Term(u64);

impl Term {
    fn from_str(value: &str) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        value.hash(&mut hasher);
        Self(hasher.finish())
    }
}

impl IdfTable {
    fn from_documents(documents: &[&str]) -> Self {
        let n = documents.len().max(1) as f32;
        let mut df: HashMap<Term, usize> = HashMap::new();
        for document in documents {
            let mut seen = HashSet::new();
            for term in information_terms(document) {
                if seen.insert(term.clone()) {
                    *df.entry(term).or_insert(0) += 1;
                }
            }
        }
        let mut idf = HashMap::new();
        for (term, count) in df {
            idf.insert(term, ((n + 1.0) / (count as f32 + 1.0)).ln() + 1.0);
        }
        Self { idf }
    }

    fn cosine(&self, left: &str, right: &str) -> f32 {
        let left_vec = self.tfidf(left);
        let right_vec = self.tfidf(right);
        if left_vec.is_empty() || right_vec.is_empty() {
            return 0.0;
        }
        let mut dot = 0.0_f32;
        let mut left_norm = 0.0_f32;
        let mut right_norm = 0.0_f32;
        for (term, weight) in &left_vec {
            left_norm += weight * weight;
            if let Some(other) = right_vec.get(term) {
                dot += weight * other;
            }
        }
        for weight in right_vec.values() {
            right_norm += weight * weight;
        }
        if left_norm == 0.0 || right_norm == 0.0 {
            0.0
        } else {
            (dot / (left_norm.sqrt() * right_norm.sqrt())).clamp(0.0, 1.0)
        }
    }

    fn tfidf(&self, text: &str) -> HashMap<Term, f32> {
        let terms = information_terms(text);
        if terms.is_empty() {
            return HashMap::new();
        }
        let mut tf: HashMap<Term, f32> = HashMap::new();
        let len = terms.len() as f32;
        for term in terms {
            *tf.entry(term).or_insert(0.0) += 1.0;
        }
        for weight in tf.values_mut() {
            *weight /= len;
        }
        let mut out = HashMap::new();
        for (term, tf_value) in tf {
            let idf = self.idf.get(&term).copied().unwrap_or(1.0);
            out.insert(term, tf_value * idf);
        }
        out
    }
}

fn information_terms(value: &str) -> Vec<Term> {
    lexical_terms(value, ASCII_MIN_TOKEN)
}

/// Near-duplicate Jaccard keeps single-character tokens so「schedule 0」
/// and「schedule 1」are distinct, while punctuation is still ignored.
fn duplicate_terms(value: &str) -> Vec<Term> {
    lexical_terms(value, 1)
}

fn lexical_terms(value: &str, ascii_min: usize) -> Vec<Term> {
    let mut terms = Vec::new();
    let mut ascii = String::new();
    let mut cjk = Vec::new();
    let flush_ascii = |buffer: &mut String, terms: &mut Vec<Term>| {
        if buffer.len() >= ascii_min {
            terms.push(Term::from_str(&std::mem::take(buffer)));
        } else {
            buffer.clear();
        }
    };
    let flush_cjk = |buffer: &mut Vec<char>, terms: &mut Vec<Term>| {
        if buffer.len() >= CJK_NGRAM {
            for window in buffer.windows(CJK_NGRAM) {
                terms.push(Term::from_str(&window.iter().collect::<String>()));
            }
        }
        buffer.clear();
    };
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk, &mut terms);
            ascii.push(character);
        } else if is_cjk(character) {
            flush_ascii(&mut ascii, &mut terms);
            cjk.push(character);
        } else {
            flush_ascii(&mut ascii, &mut terms);
            flush_cjk(&mut cjk, &mut terms);
        }
    }
    flush_ascii(&mut ascii, &mut terms);
    flush_cjk(&mut cjk, &mut terms);
    terms
}

fn contents_are_near_identical(
    left: &str,
    right: &str,
    left_vec: Option<&[f32]>,
    right_vec: Option<&[f32]>,
    policy: &RetrievalPolicy,
) -> bool {
    if ngram_jaccard(left, right) + f32::EPSILON >= policy.near_duplicate_jaccard {
        return true;
    }
    match (left_vec, right_vec) {
        (Some(left_vec), Some(right_vec))
            if !left_vec.is_empty() && left_vec.len() == right_vec.len() =>
        {
            vector_cosine(left_vec, right_vec) + f32::EPSILON >= policy.near_duplicate_cosine
        }
        _ => false,
    }
}

fn vector_cosine(left: &[f32], right: &[f32]) -> f32 {
    let mut dot = 0.0_f32;
    let mut left_norm = 0.0_f32;
    let mut right_norm = 0.0_f32;
    for (left_value, right_value) in left.iter().zip(right) {
        dot += left_value * right_value;
        left_norm += left_value * left_value;
        right_norm += right_value * right_value;
    }
    if left_norm <= f32::EPSILON || right_norm <= f32::EPSILON {
        return 0.0;
    }
    (dot / (left_norm.sqrt() * right_norm.sqrt())).clamp(-1.0, 1.0)
}

fn ngram_jaccard(left: &str, right: &str) -> f32 {
    let left_terms: HashSet<u64> = duplicate_terms(left)
        .into_iter()
        .map(|term| term.0)
        .collect();
    let right_terms: HashSet<u64> = duplicate_terms(right)
        .into_iter()
        .map(|term| term.0)
        .collect();
    if left_terms.is_empty() || right_terms.is_empty() {
        return 0.0;
    }
    let overlap = left_terms.intersection(&right_terms).count();
    let union = left_terms.union(&right_terms).count().max(1);
    overlap as f32 / union as f32
}

fn char_entropy(value: &str) -> f32 {
    let chars: Vec<char> = value.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.is_empty() {
        return 0.0;
    }
    let mut counts: HashMap<char, usize> = HashMap::new();
    for character in &chars {
        *counts.entry(*character).or_insert(0) += 1;
    }
    let len = chars.len() as f32;
    let entropy: f32 = counts
        .values()
        .map(|count| {
            let p = *count as f32 / len;
            if p > 0.0 { -p * p.log2() } else { 0.0 }
        })
        .sum();
    (entropy / 4.0).clamp(0.0, 1.0)
}

fn is_cjk(character: char) -> bool {
    matches!(
        character,
        '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{20000}'..='\u{2fa1f}'
    )
}

/// Offline eval numbers comparing legacy overlap ranking with semantic MMR.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetrievalEvalScores {
    pub precision_at_k: f32,
    pub recall: f32,
    pub injected: usize,
}

/// Score a labeled candidate set. `relevant` is the set of memory ids that
/// should have been retrieved.
#[must_use]
pub fn eval_selection(
    selected: &[Memory],
    relevant: &HashSet<MemoryId>,
    k: usize,
) -> RetrievalEvalScores {
    let injected = selected.len();
    let at_k = selected.iter().take(k.max(1));
    let hits = at_k
        .clone()
        .filter(|memory| relevant.contains(&memory.id()))
        .count();
    let taken = selected.iter().take(k.max(1)).count().max(1);
    let precision_at_k = hits as f32 / taken as f32;
    let recall = if relevant.is_empty() {
        if injected == 0 { 1.0 } else { 0.0 }
    } else {
        selected
            .iter()
            .filter(|memory| relevant.contains(&memory.id()))
            .count() as f32
            / relevant.len() as f32
    };
    RetrievalEvalScores {
        precision_at_k,
        recall,
        injected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{ConversationId, EventId, MemoryId};
    use crate::memory::{MemoryDraft, MemoryKind, MemoryScope};
    use crate::perception::attention::AttentionDisposition;
    use crate::perception::event::EventPriority;
    use chrono::Duration;

    fn memory(content: &str, importance: u8, days_ago: i64) -> Memory {
        let draft = MemoryDraft::new(
            MemoryScope::Person(PersonId::from_uuid(Uuid::from_u128(7))),
            MemoryKind::Fact,
            content,
            Utc::now() - Duration::days(days_ago),
        )
        .expect("draft")
        .with_importance(importance)
        .expect("importance");
        Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("memory")
    }

    fn ids(memories: &[Memory]) -> HashSet<MemoryId> {
        memories.iter().map(Memory::id).collect()
    }

    /// Production regression:「差一点」used to pull every memory containing「一点」.
    #[test]
    fn almost_missed_it_does_not_pull_dozens_of_yidian_memories() {
        let policy = RetrievalPolicy::semantic_default();
        let relevant = memory("那天你差一点没赶上末班地铁，我在站台等你", 70, 3);
        let mut pool = vec![relevant.clone()];
        for index in 0..40 {
            pool.push(memory(
                &format!("她随口说了一点日常琐事 {index}，天气还不错"),
                40,
                1,
            ));
        }
        let now = Utc::now();
        let semantic = HashMap::new();
        let decision = select_memories(&pool, "差一点", now, None, &semantic, &policy);
        assert!(
            decision.selected.len() <= 1,
            "short uninformative query must not inject the yidian pile: {}",
            decision.format_trace()
        );
        let legacy = legacy_select_memories(&pool, "差一点", now, 32);
        assert!(
            legacy.len() >= 20,
            "legacy overlap ranker is what produced the production incident"
        );
        let relevant_ids = ids(&[relevant]);
        let new = eval_selection(&decision.injected_memories(), &relevant_ids, 5);
        let old = eval_selection(&legacy, &relevant_ids, 5);
        assert!(
            new.injected < old.injected,
            "new injected={} old injected={}",
            new.injected,
            old.injected
        );
        if new.injected > 0 {
            assert!(
                new.precision_at_k + f32::EPSILON >= old.precision_at_k,
                "precision must not drop: new={} old={}",
                new.precision_at_k,
                old.precision_at_k
            );
        }
    }

    #[test]
    fn jazz_preference_is_retrieved_from_a_real_question() {
        let policy = RetrievalPolicy::semantic_default();
        let jazz = memory("他喜欢在夜里听爵士乐，尤其是萨克斯", 80, 10);
        let weather = memory("今天下了很大的雨，出门要带伞", 90, 1);
        let food = memory("中午吃了番茄炒蛋", 50, 2);
        let pool = vec![jazz.clone(), weather, food];
        let decision = select_memories(
            &pool,
            "你还记得我喜欢爵士吗",
            Utc::now(),
            None,
            &HashMap::new(),
            &policy,
        );
        assert!(
            decision
                .selected
                .iter()
                .any(|item| item.memory.id() == jazz.id()),
            "jazz preference should surface: {}",
            decision.format_trace()
        );
        assert!(
            decision.selected.len() <= 3,
            "budget must stay small: {}",
            decision.selected.len()
        );
    }

    #[test]
    fn embeddings_can_rescue_a_paraphrase_the_idf_path_would_miss() {
        let policy = RetrievalPolicy::semantic_default();
        let quiet = memory("他讨厌吵闹的环境", 40, 20);
        let books = memory("周末常去图书馆看书", 90, 1);
        let pool = vec![quiet.clone(), books];
        let mut semantic = HashMap::new();
        semantic.insert(quiet.id().into_uuid(), 0.82);
        semantic.insert(pool[1].id().into_uuid(), 0.12);
        let decision = select_memories(
            &pool,
            "有没有安静一点的地方",
            Utc::now(),
            None,
            &semantic,
            &policy,
        );
        assert_eq!(
            decision.selected.first().map(|item| item.memory.id()),
            Some(quiet.id()),
            "semantic score must beat importance: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn result_limit_caps_budgets_without_raising_them() {
        let policy = RetrievalPolicy::semantic_default();
        let tight = policy.with_result_limit(2);
        assert_eq!(tight.per_source_budget, 2);
        assert_eq!(tight.total_budget, 2);
        let wide = policy.with_result_limit(32);
        assert_eq!(wide.per_source_budget, policy.per_source_budget);
        assert_eq!(wide.total_budget, policy.total_budget);
    }

    #[test]
    fn rust_is_informative_but_almost_missed_it_is_not() {
        let policy = RetrievalPolicy::semantic_default();
        assert!(!query_is_uninformative("Rust", &policy));
        assert!(query_is_uninformative("差一点", &policy));
        assert!(query_is_uninformative("在吗", &policy));
    }

    #[test]
    fn discovery_terms_keep_topic_runs_and_never_emit_yidian_from_chayidian() {
        let yidian = discovery_terms("差一点");
        assert!(
            yidian.iter().any(|term| term == "差一点"),
            "whole run must stay: {yidian:?}"
        );
        assert!(
            !yidian.iter().any(|term| term == "一点" || term == "差一"),
            "CJK bigrams of「差一点」are the production incident: {yidian:?}"
        );

        let run = "aa11bb22cc33dd44ee55ff6677889900";
        let planted = discovery_terms(&format!("风铃草 {run}"));
        assert!(
            planted.iter().any(|term| term == "风铃草"),
            "topic run must be a discovery term: {planted:?}"
        );
        assert!(
            planted.iter().any(|term| term == run),
            "long ASCII marker must be a discovery term: {planted:?}"
        );

        let jazz = discovery_terms("你还记得我喜欢爵士吗");
        assert!(
            jazz.iter()
                .any(|term| "他喜欢爵士".contains(term.as_str()) && term.chars().count() >= 3),
            "a long question must still discover a shorter jazz memory: {jazz:?}"
        );
    }

    #[test]
    fn conversation_window_makes_a_short_reply_informative() {
        let speaker = PersonId::from_uuid(Uuid::from_u128(1));
        let event = |text: &str| CompactEvent {
            id: EventId::from_uuid(Uuid::from_u128(2)),
            occurred_at: Utc::now(),
            event_type: EventType::MessageReceived,
            priority: EventPriority::Normal,
            disposition: AttentionDisposition::ObserveOnly,
            person_id: Some(speaker),
            text: Some(text.to_owned()),
        };
        let window = [event("今天末班地铁差点没赶上"), event("我在站台等了很久")];
        let query = form_retrieval_query(RetrievalQueryParts {
            speaker: Some(speaker),
            topic: Some("通勤"),
            window: &window,
            current: "差一点",
            max_turns: 6,
        });
        assert!(query.contains("末班地铁"));
        assert!(query.contains("差一点"));
        assert!(!query.contains("speaker_id="), "{query}");
        assert!(!query.contains(&speaker.to_string()), "{query}");
        assert_eq!(query.speakers(), &[speaker]);
        let policy = RetrievalPolicy::semantic_default();
        assert!(
            !query_is_uninformative(&query, &policy),
            "windowed query should carry enough information: {query}"
        );
    }

    fn message_event(text: &str) -> CompactEvent {
        CompactEvent {
            id: EventId::from_uuid(Uuid::from_u128(2)),
            occurred_at: Utc::now(),
            event_type: EventType::MessageReceived,
            priority: EventPriority::Normal,
            disposition: AttentionDisposition::ObserveOnly,
            person_id: Some(PersonId::from_uuid(Uuid::from_u128(1))),
            text: Some(text.to_owned()),
        }
    }

    #[test]
    fn host_media_markers_keep_captions_and_drop_placeholders() {
        assert_eq!(
            history_for_retrieval("[图片：一只橘猫趴在键盘上]"),
            "一只橘猫趴在键盘上"
        );
        assert_eq!(history_for_retrieval("[图片，未查看]"), "");
        assert_eq!(history_for_retrieval("[转发消息]"), "");
        assert_eq!(history_for_retrieval("[语音]"), "");
        assert_eq!(history_for_retrieval("[视频]"), "");
        assert_eq!(history_for_retrieval("[文件]"), "");
        assert_eq!(history_for_retrieval("[卡片]"), "");
        assert_eq!(
            history_for_retrieval("[语音] 下午茶改到三点"),
            "下午茶改到三点"
        );
        assert_eq!(
            history_for_retrieval("[卡片：老登是什么意思]"),
            "老登是什么意思"
        );
        assert_eq!(
            history_for_retrieval("看这张 [图片：一只猫] 好可爱"),
            "看这张 一只猫 好可爱"
        );
        assert_eq!(history_for_retrieval("差一点 [图片，未查看]"), "差一点");
        assert_eq!(
            history_for_retrieval("代码里写 arr[0] 和 buf[offset]"),
            "代码里写 arr[0] 和 buf[offset]"
        );
        assert_eq!(
            history_for_retrieval("[转发消息：他说明天去听爵士]"),
            "他说明天去听爵士"
        );
    }

    #[test]
    fn retrieval_query_does_not_let_placeholders_drive_recall() {
        let speaker = PersonId::from_uuid(Uuid::from_u128(1));
        let placeholder_window = [
            message_event("[图片，未查看]"),
            message_event("[转发消息]"),
            message_event("[语音]"),
        ];
        let placeholder_query = form_retrieval_query(RetrievalQueryParts {
            speaker: Some(speaker),
            topic: None,
            window: &placeholder_window,
            current: "[图片，未查看]",
            max_turns: 6,
        });
        assert!(
            placeholder_query.is_empty(),
            "empty markers must not become query terms: {placeholder_query}"
        );
        assert!(!placeholder_query.contains("图片"));
        assert!(!placeholder_query.contains("未查看"));
        assert!(!placeholder_query.contains("转发"));
        assert!(!placeholder_query.contains("语音"));

        let caption_window = [
            message_event("[图片：一只橘猫趴在键盘上]"),
            message_event("好可爱"),
        ];
        let caption_query = form_retrieval_query(RetrievalQueryParts {
            speaker: Some(speaker),
            topic: None,
            window: &caption_window,
            current: "这是哪只猫",
            max_turns: 6,
        });
        assert!(
            caption_query.contains("一只橘猫趴在键盘上"),
            "caption text is usable: {caption_query}"
        );
        assert!(caption_query.contains("这是哪只猫"));
        assert!(!caption_query.contains("[图片"));
        assert!(!caption_query.contains("未查看"));

        let mixed = form_retrieval_query(RetrievalQueryParts {
            speaker: Some(speaker),
            topic: None,
            window: &[message_event("差一点 [图片，未查看]")],
            current: "[语音] 嗯",
            max_turns: 6,
        });
        assert_eq!(mixed.text(), "差一点\n嗯");
        assert!(!mixed.contains("speaker_id="), "{mixed}");
        assert!(!mixed.contains(&speaker.to_string()), "{mixed}");
        assert_eq!(mixed.speakers(), &[speaker]);
        let policy = RetrievalPolicy::semantic_default();
        assert!(
            query_is_uninformative("差一点", &policy),
            "utterance-only 差一点 stays uninformative"
        );
        assert!(
            query_is_uninformative("嗯", &policy),
            "utterance-only 嗯 stays uninformative"
        );
        assert!(
            query_is_uninformative(mixed.text().lines().next().unwrap_or_default(), &policy),
            "known speaker must not lift 差一点 over the floor"
        );
    }

    #[test]
    fn known_speaker_does_not_make_short_chinese_informative() {
        let speaker = PersonId::from_uuid(Uuid::from_u128(1));
        let policy = RetrievalPolicy::semantic_default();
        for current in ["差一点", "嗯"] {
            let formed = form_retrieval_query(RetrievalQueryParts {
                speaker: Some(speaker),
                topic: None,
                window: &[],
                current,
                max_turns: 6,
            });
            assert_eq!(formed.text(), current, "{current}");
            assert_eq!(formed.speakers(), &[speaker]);
            assert!(
                !formed.contains("speaker"),
                "speaker token must stay out of the query: {formed}"
            );
            assert!(
                !formed.contains(&speaker.to_string()),
                "uuid must stay out of the query: {formed}"
            );
            assert!(
                query_is_uninformative(&formed, &policy),
                "known speaker must not lift {current:?}: {formed}"
            );
            assert_eq!(
                discovery_terms(&formed),
                discovery_terms(current),
                "discovery must not see speaker tokens for {current}"
            );
        }
    }

    #[test]
    fn message_sent_is_dropped_from_the_lexical_query() {
        let speaker = PersonId::from_uuid(Uuid::from_u128(1));
        let inbound = message_event("差一点");
        let sent = CompactEvent {
            event_type: EventType::MessageSent,
            person_id: None,
            text: Some("芸汐: 我刚回过爵士那句".to_owned()),
            ..inbound.clone()
        };
        let formed = form_retrieval_query(RetrievalQueryParts {
            speaker: Some(speaker),
            topic: None,
            window: &[inbound, sent],
            current: "嗯",
            max_turns: 6,
        });
        assert_eq!(formed.text(), "差一点\n嗯");
        assert!(!formed.contains("芸汐"));
        assert!(!formed.contains("爵士"));
        assert_eq!(formed.speakers(), &[speaker]);
        let policy = RetrievalPolicy::semantic_default();
        assert!(query_is_uninformative("嗯", &policy));
    }

    #[test]
    fn retrieval_query_keeps_two_group_speakers_on_their_own_lines() {
        let alice = PersonId::from_uuid(Uuid::from_u128(11));
        let bob = PersonId::from_uuid(Uuid::from_u128(12));
        let event = |person: PersonId, text: &str| CompactEvent {
            id: EventId::from_uuid(Uuid::from_u128(person.into_uuid().as_u128() + 100)),
            occurred_at: Utc::now(),
            event_type: EventType::MessageReceived,
            priority: EventPriority::Normal,
            disposition: AttentionDisposition::ObserveOnly,
            person_id: Some(person),
            text: Some(text.to_owned()),
        };
        let query = form_retrieval_query(RetrievalQueryParts {
            speaker: Some(bob),
            topic: None,
            window: &[event(alice, "我喜欢爵士"), event(bob, "我明天考试")],
            current: "她刚才说喜欢什么来着",
            max_turns: 6,
        });
        assert!(query.contains("我喜欢爵士"), "{query}");
        assert!(query.contains("我明天考试"), "{query}");
        assert!(query.contains("她刚才说喜欢什么来着"), "{query}");
        assert!(
            !query.contains("speaker_id="),
            "speaker ids stay structured: {query}"
        );
        assert!(!query.contains(&alice.to_string()), "{query}");
        assert!(!query.contains(&bob.to_string()), "{query}");
        assert_eq!(query.speakers(), &[bob, alice]);
    }

    #[test]
    fn distinct_same_topic_jazz_facts_all_survive() {
        let policy = RetrievalPolicy::semantic_default();
        let likes = memory("他喜欢爵士", 80, 4);
        let piano = memory("他最近在学爵士钢琴", 75, 5);
        let show = memory("他去看了爵士演出", 70, 3);
        let other = memory("下周要交一份工作报告", 40, 2);
        let pool = vec![likes.clone(), piano.clone(), show.clone(), other.clone()];
        let mut semantic = HashMap::new();
        semantic.insert(likes.id().into_uuid(), 0.84);
        semantic.insert(piano.id().into_uuid(), 0.81);
        semantic.insert(show.id().into_uuid(), 0.79);
        semantic.insert(other.id().into_uuid(), 0.08);
        let decision = select_memories(
            &pool,
            "你还记得他和爵士的事吗",
            Utc::now(),
            None,
            &semantic,
            &policy,
        );
        let jazz = decision
            .selected
            .iter()
            .filter(|item| item.memory.content().contains("爵士"))
            .count();
        assert_eq!(
            jazz,
            3,
            "same-topic jazz facts must not collapse: {}",
            decision.format_trace()
        );
        let injected = apply_injection_budget(decision.injected_memories(), "爵士", &policy);
        assert_eq!(injected.len(), 3);
    }

    #[test]
    fn punctuation_twins_collapse_as_true_duplicates() {
        let policy = RetrievalPolicy::semantic_default();
        let first = memory("他喜欢爵士", 80, 4);
        let twin = memory("他喜欢爵士。", 75, 5);
        let other = memory("下周要交一份工作报告", 40, 2);
        let pool = vec![first.clone(), twin.clone(), other.clone()];
        let decision = select_memories(
            &pool,
            "你还记得他喜欢爵士吗",
            Utc::now(),
            None,
            &HashMap::new(),
            &policy,
        );
        let jazz = decision
            .selected
            .iter()
            .filter(|item| item.memory.content().contains("爵士"))
            .count();
        assert_eq!(
            jazz,
            1,
            "punctuation twins must collapse: {}",
            decision.format_trace()
        );
        let injected = apply_injection_budget(decision.injected_memories(), "爵士", &policy);
        assert_eq!(
            injected
                .iter()
                .filter(|memory| memory.content().contains("爵士"))
                .count(),
            1
        );
    }

    #[test]
    fn embedding_cosine_collapses_near_identical_vectors() {
        let policy = RetrievalPolicy::semantic_default();
        let first = memory("他讨厌吵闹的环境", 40, 20);
        let twin = memory("周末常去图书馆看书", 90, 1);
        let pool = vec![first.clone(), twin.clone()];
        let mut semantic = HashMap::new();
        semantic.insert(first.id().into_uuid(), 0.9);
        semantic.insert(twin.id().into_uuid(), 0.9);
        let mut vectors = HashMap::new();
        vectors.insert(first.id().into_uuid(), vec![1.0_f32, 0.0]);
        vectors.insert(twin.id().into_uuid(), vec![1.0_f32, 0.0]);
        let decision = select_memories_with_embeddings(
            &pool,
            "有没有安静一点的地方",
            Utc::now(),
            None,
            &semantic,
            &vectors,
            &policy,
        );
        assert_eq!(
            decision.selected.len(),
            1,
            "identical embeddings must hard-dedup: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn planted_topic_outranks_high_importance_chatter() {
        let policy = RetrievalPolicy::semantic_default();
        let run = "run-aa11bb22cc33dd44";
        let planted = memory(&format!("风铃草偏好记录 {run} 第 0 条"), 20, 200);
        let mut pool = vec![planted.clone()];
        for index in 0..12 {
            pool.push(memory(
                &format!("今天聊天记录 {run} 第 {index} 条 聊聊天气和吃饭"),
                95,
                1,
            ));
        }
        let decision = select_memories(
            &pool,
            &format!("风铃草 {run}"),
            Utc::now(),
            None,
            &HashMap::new(),
            &policy,
        );
        assert_eq!(
            decision.selected.first().map(|item| item.memory.id()),
            Some(planted.id()),
            "planted topic must beat high-importance chatter: {}",
            decision.format_trace()
        );
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.content().contains("风铃草")),
            "high-importance chatter must not fill the prompt: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn two_planted_paraphrases_of_one_topic_both_survive() {
        let policy = RetrievalPolicy::semantic_default();
        let run = "aa11bb22cc33dd44ee55ff6677889900";
        let first = memory(&format!("风铃草偏好记录 {run} 第 0 条"), 20, 200);
        let second = memory(&format!("风铃草偏好记录 {run} 第 1 条"), 20, 201);
        let mut pool = vec![first.clone(), second.clone()];
        for index in 0..12 {
            pool.push(memory(
                &format!("今天聊天记录 {run} 第 {index} 条 聊聊天气和吃饭"),
                95,
                1,
            ));
        }
        let decision = select_memories(
            &pool,
            &format!("风铃草 {run}"),
            Utc::now(),
            None,
            &HashMap::new(),
            &policy,
        );
        let hits = decision
            .selected
            .iter()
            .filter(|item| item.memory.content().contains("风铃草"))
            .count();
        assert_eq!(
            hits,
            2,
            "two same-topic paraphrases must both survive hard-dedup: {}",
            decision.format_trace()
        );
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.content().contains("风铃草")),
            "high-importance chatter must not fill the prompt: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn coverage_window_still_outranks_shared_marker_chatter() {
        let policy = RetrievalPolicy::semantic_default().with_result_limit(2);
        let run = "aa11bb22cc33dd44ee55ff6677889900";
        let first = memory(&format!("星野偏好记录 {run} 第 0 条"), 20, 200);
        let second = memory(&format!("星野偏好记录 {run} 第 1 条"), 20, 201);
        let mut pool = vec![first.clone(), second.clone()];
        for index in 0..8 {
            pool.push(memory(
                &format!("今天聊天记录 {run} 第 {index} 条 聊聊天气和吃饭"),
                95,
                1,
            ));
        }
        let decision = select_memories(
            &pool,
            &format!("星野 {run}"),
            Utc::now(),
            None,
            &HashMap::new(),
            &policy,
        );
        assert_eq!(decision.selected.len(), 2, "{}", decision.format_trace());
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.content().contains("星野")),
            "coverage-sized window leaked chatter: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn person_speaker_must_not_rescue_shared_marker_chatter() {
        let policy = RetrievalPolicy::semantic_default().with_result_limit(2);
        let speaker = PersonId::from_uuid(Uuid::from_u128(7));
        let run = "aa11bb22cc33dd44ee55ff6677889900";
        let first = memory(&format!("星野偏好记录 {run} 第 0 条"), 20, 200);
        let second = memory(&format!("星野偏好记录 {run} 第 1 条"), 20, 201);
        let mut pool = vec![first.clone(), second.clone()];
        for index in 0..12 {
            pool.push(memory(
                &format!("今天聊天记录 {run} 第 {index} 条 聊聊天气和吃饭"),
                95,
                1,
            ));
        }
        let decision = select_memories(
            &pool,
            &format!("星野 {run}"),
            Utc::now(),
            Some(speaker),
            &HashMap::new(),
            &policy,
        );
        assert_eq!(
            decision
                .selected
                .iter()
                .filter(|item| item.memory.content().contains("星野"))
                .count(),
            2,
            "participant=1.0 must not let chatter take the second slot: {}",
            decision.format_trace()
        );
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.content().contains("星野")),
            "shared-marker chatter leaked: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn five_topic_planted_probe_outranks_shared_marker_chatter() {
        let policy = RetrievalPolicy::semantic_default().with_result_limit(2);
        let run = "aa11bb22cc33dd44ee55ff6677889900";
        let topics = ["风铃草", "星野", "紫苏", "松果", "陶笛"];
        let mut planted: Vec<(String, Vec<Memory>)> = Vec::new();
        let mut pool = Vec::new();
        for topic in topics {
            let mut rows = Vec::new();
            for slot in 0..2 {
                let row = memory(&format!("{topic}偏好记录 {run} 第 {slot} 条"), 20, 200);
                rows.push(row.clone());
                pool.push(row);
            }
            planted.push(((*topic).to_owned(), rows));
        }
        for index in 0..12 {
            pool.push(memory(
                &format!("今天聊天记录 {run} 第 {index} 条 聊聊天气和吃饭"),
                95,
                1,
            ));
        }
        let mut recalled = 0usize;
        let mut retrieved = 0usize;
        let mut relevant = 0usize;
        for (topic, rows) in &planted {
            let decision = select_memories(
                &pool,
                &format!("{topic} {run}"),
                Utc::now(),
                None,
                &HashMap::new(),
                &policy,
            );
            let ids: HashSet<MemoryId> = rows.iter().map(Memory::id).collect();
            retrieved += decision.selected.len();
            recalled += decision
                .selected
                .iter()
                .filter(|item| ids.contains(&item.memory.id()))
                .count();
            relevant += decision
                .selected
                .iter()
                .filter(|item| ids.contains(&item.memory.id()))
                .count();
            assert!(
                decision
                    .selected
                    .iter()
                    .all(|item| item.memory.content().contains(topic.as_str())),
                "{topic} leaked shared-marker noise: {}",
                decision.format_trace()
            );
        }
        assert_eq!(recalled, 10, "all planted facts must be recalled");
        assert_eq!(retrieved, 10);
        assert_eq!(relevant, 10);
    }

    #[test]
    fn requested_k_keeps_topic_paraphrases_and_drops_shared_marker_noise() {
        let policy = RetrievalPolicy::semantic_default().with_result_limit(2);
        let run = "aa11bb22cc33dd44ee55ff6677889900";
        let first = memory(&format!("风铃草偏好记录 {run} 第 0 条"), 20, 200);
        let second = memory(&format!("风铃草偏好记录 {run} 第 1 条"), 20, 201);
        let other_topic = memory(&format!("星野偏好记录 {run} 第 0 条"), 20, 200);
        let mut pool = vec![first.clone(), second.clone(), other_topic];
        for index in 0..12 {
            pool.push(memory(
                &format!("今天聊天记录 {run} 第 {index} 条 聊聊天气和吃饭"),
                95,
                1,
            ));
        }
        let decision = select_memories(
            &pool,
            &format!("风铃草 {run}"),
            Utc::now(),
            None,
            &HashMap::new(),
            &policy,
        );
        assert_eq!(
            decision.selected.len(),
            2,
            "requested K=2 must be honored: {}",
            decision.format_trace()
        );
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.content().contains("风铃草")),
            "shared-marker noise must not occupy K: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn unique_token_hits_survive_mmr_without_background_fill() {
        let policy = RetrievalPolicy::semantic_default();
        let needle = "needle-aa11bb22cc33dd44ee55ff6677889900";
        let hits = [
            memory(&format!("user prefers {needle} schedule 0"), 30, 1),
            memory(&format!("user prefers {needle} schedule 1"), 30, 2),
            memory(&format!("user prefers {needle} schedule 2"), 30, 3),
        ];
        let mut pool = hits.to_vec();
        for index in 0..17 {
            pool.push(memory(&format!("unrelated background item {index}"), 50, 1));
        }
        let decision = select_memories(&pool, needle, Utc::now(), None, &HashMap::new(), &policy);
        let selected_ids: HashSet<MemoryId> = decision
            .selected
            .iter()
            .map(|item| item.memory.id())
            .collect();
        for hit in &hits {
            assert!(
                selected_ids.contains(&hit.id()),
                "relevant token hit dropped: {}",
                decision.format_trace()
            );
        }
        assert!(
            decision
                .selected
                .iter()
                .all(|item| !item.memory.content().contains("unrelated background")),
            "background fill returned: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn eval_harness_reports_old_versus_new_on_the_yidian_fixture() {
        let policy = RetrievalPolicy::semantic_default();
        let hit = memory("差一点没赶上那班车", 60, 2);
        let mut pool = vec![hit.clone()];
        for index in 0..30 {
            pool.push(memory(&format!("这一点都不重要 {index}"), 30, 1));
        }
        let relevant = ids(&[hit]);
        let now = Utc::now();
        let new = select_memories(&pool, "差一点", now, None, &HashMap::new(), &policy);
        let old = legacy_select_memories(&pool, "差一点", now, 32);
        let new_scores = eval_selection(&new.injected_memories(), &relevant, 5);
        let old_scores = eval_selection(&old, &relevant, 5);
        assert_eq!(
            new_scores.injected, 0,
            "uninformative 差一点 injects nothing without embeddings"
        );
        assert!(old_scores.injected >= 20);
        assert!(old_scores.precision_at_k <= 0.2);
        assert_eq!(new_scores.precision_at_k, 0.0);
        // Vacuous precision on an empty injection is defined as 0 at k with
        // empty selected.take(k) using taken.max(1); document the contract:
        // injected-count is the regression metric that must drop.
        assert!(new_scores.injected < old_scores.injected);
    }

    fn conversation_memory(content: &str, seconds_ago: i64, tag: Option<&str>) -> Memory {
        let mut draft = MemoryDraft::new(
            MemoryScope::Conversation(ConversationId::from_uuid(Uuid::from_u128(9))),
            MemoryKind::Conversation,
            content,
            Utc::now() - Duration::seconds(seconds_ago),
        )
        .expect("draft");
        if let Some(tag) = tag {
            draft = draft.with_tags([tag]).expect("tag");
        }
        Memory::from_draft(MemoryId::new(), &draft, Utc::now()).expect("memory")
    }

    #[test]
    fn own_recent_outgoing_is_excluded_from_conversation_recall() {
        let policy = RetrievalPolicy::semantic_default();
        let query = "刚才那句把我的名字叫错了";
        let own = conversation_memory(query, 8, Some(OWN_OUTGOING_TAG));
        let correction =
            conversation_memory("请按现在的群名片叫我，刚才那句把我的名字叫错了", 5, None);
        let pool = vec![own.clone(), correction.clone()];
        let decision = select_memories(&pool, query, Utc::now(), None, &HashMap::new(), &policy);
        assert!(
            decision
                .candidates
                .iter()
                .all(|item| item.memory.id() != own.id()),
            "her own just-sent reply must not re-enter recall: {}",
            decision.format_trace()
        );
        assert!(
            decision
                .candidates
                .iter()
                .any(|item| item.memory.id() == correction.id()),
            "the user's correction must remain recallable: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn ledger_rows_keep_above_cutoff_plus_top_n_and_honor_the_cap() {
        let mut candidates = Vec::new();
        for index in 0..40 {
            let item = memory(&format!("candidate {index}"), 20, 1);
            candidates.push(ScoredMemory {
                memory: item,
                source: RetrievalSource::Conversation,
                combined: if index < 3 { 0.8 } else { 0.1 },
                semantic: 0.0,
                idf: 0.0,
                evidence: 0.0,
                recency: 0.0,
                salience: 0.0,
                participant: 0.0,
            });
        }
        let kept = ledger_records_for_eval(&candidates, 0.35, 5, 8);
        assert_eq!(kept.len(), 5, "top N=5 already covers the 3 above cutoff");
        assert!(kept.iter().take(3).all(|item| item.combined >= 0.8));

        let capped = ledger_records_for_eval(&candidates, 0.35, 40, 6);
        assert_eq!(capped.len(), 6, "hard cap must bind");
        assert_eq!(ledger_records_for_eval(&candidates, 0.35, 16, 48).len(), 16);
    }

    fn person_scope() -> MemoryScope {
        MemoryScope::Person(PersonId::from_uuid(Uuid::from_u128(7)))
    }

    fn memory_at(
        kind: MemoryKind,
        content: &str,
        importance: u8,
        occurred_at: DateTime<Utc>,
    ) -> Memory {
        let draft = MemoryDraft::new(person_scope(), kind, content, occurred_at)
            .expect("draft")
            .with_importance(importance)
            .expect("importance");
        Memory::from_draft(MemoryId::new(), &draft, occurred_at).expect("memory")
    }

    fn with_subject(
        memory_draft_content: &str,
        subject: &str,
        occurred_at: DateTime<Utc>,
    ) -> Memory {
        let draft = MemoryDraft::new(
            person_scope(),
            MemoryKind::Profile,
            memory_draft_content,
            occurred_at,
        )
        .expect("draft")
        .with_subject(subject)
        .expect("subject")
        .with_importance(80)
        .expect("importance");
        Memory::from_draft(MemoryId::new(), &draft, occurred_at).expect("memory")
    }

    fn agreement(key: &str, content: &str, importance: u8, occurred_at: DateTime<Utc>) -> Memory {
        let draft = MemoryDraft::new(person_scope(), MemoryKind::Preference, content, occurred_at)
            .expect("draft")
            .with_tags([format!("{FACT_KEY_TAG_PREFIX}{key}")])
            .expect("tag")
            .with_importance(importance)
            .expect("importance");
        Memory::from_draft(MemoryId::new(), &draft, occurred_at).expect("memory")
    }

    fn common_chatter_pool(now: DateTime<Utc>) -> (Vec<Memory>, Memory) {
        let hot = memory_at(MemoryKind::Conversation, "今天中午吃了什么呀", 100, now);
        let mut pool = vec![hot.clone()];
        for index in 0..6 {
            pool.push(memory_at(
                MemoryKind::Conversation,
                &format!("今天中午吃了什么记录{index}"),
                80,
                now - Duration::days(1),
            ));
        }
        (pool, hot)
    }

    /// Common overlap is not evidence. Freshness and importance stay high and
    /// still do not open the gate.
    #[test]
    fn weak_common_word_match_is_rejected_even_when_fresh_and_important() {
        let policy = RetrievalPolicy::semantic_default();
        let now = Utc::now();
        let speaker = PersonId::from_uuid(Uuid::from_u128(7));
        let (pool, hot) = common_chatter_pool(now);
        let decision = select_memories(
            &pool,
            "今天中午吃了什么",
            now,
            Some(speaker),
            &HashMap::new(),
            &policy,
        );
        let hot_score = decision
            .candidates
            .iter()
            .find(|item| item.memory.id() == hot.id())
            .expect("the fresh row is still scored");
        assert!(
            hot_score.evidence < policy.evidence_min,
            "ubiquitous overlap must not count as evidence: {}",
            decision.format_trace()
        );
        assert!(
            hot_score.recency > 0.9,
            "freshness is present but not a gate"
        );
        assert!(
            hot_score.salience > 0.9,
            "importance is present but not a gate"
        );
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.id() != hot.id()),
            "time and importance must not pass a weak match: {}",
            decision.format_trace()
        );
        assert!(
            decision.selected.is_empty(),
            "a pool of the same common phrase injects nothing: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn rare_evidence_match_is_accepted_even_when_old_and_unimportant() {
        let policy = RetrievalPolicy::semantic_default();
        let now = Utc::now();
        let speaker = PersonId::from_uuid(Uuid::from_u128(7));
        let (mut pool, hot) = common_chatter_pool(now);
        let rare = memory_at(
            MemoryKind::Conversation,
            "他收藏着风铃草标本",
            12,
            now - Duration::days(200),
        );
        pool.push(rare.clone());
        let decision = select_memories(
            &pool,
            "风铃草标本",
            now,
            Some(speaker),
            &HashMap::new(),
            &policy,
        );
        assert!(
            decision
                .selected
                .iter()
                .any(|item| item.memory.id() == rare.id()),
            "a rare hit must pass even if it is old and unimportant: {}",
            decision.format_trace()
        );
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.id() != hot.id()),
            "the fresh important common-word row stays out: {}",
            decision.format_trace()
        );
        let rare_score = decision
            .candidates
            .iter()
            .find(|item| item.memory.id() == rare.id())
            .expect("rare row scored");
        assert!(rare_score.evidence + f32::EPSILON >= policy.evidence_min);
    }

    #[test]
    fn half_life_ranks_newer_chat_ahead_of_older_chat_and_spares_facts() {
        let policy = RetrievalPolicy::semantic_default();
        let now = Utc::now();
        let chat_new = memory_at(MemoryKind::Conversation, "风铃草琴备忘甲组记录", 40, now);
        let chat_old = memory_at(
            MemoryKind::Conversation,
            "风铃草琴备忘乙组记录",
            40,
            now - Duration::days(30),
        );
        let fact_old = memory_at(
            MemoryKind::Fact,
            "风铃草琴备忘丙组记录",
            40,
            now - Duration::days(180),
        );
        assert!((freshness_unit(&chat_old, now, &policy) - 0.5).abs() < 0.02);
        assert!(freshness_unit(&fact_old, now, &policy) > 0.9);
        let chat_older = memory_at(
            MemoryKind::Conversation,
            "另一段闲聊",
            40,
            now - Duration::days(60),
        );
        assert!((freshness_unit(&chat_older, now, &policy) - 0.25).abs() < 0.02);

        let (mut pool, hot) = common_chatter_pool(now);
        pool.extend([chat_new.clone(), chat_old.clone(), fact_old.clone()]);
        let decision = select_memories(
            &pool,
            "今天中午吃了什么 风铃草琴备忘",
            now,
            Some(PersonId::from_uuid(Uuid::from_u128(7))),
            &HashMap::new(),
            &policy,
        );
        let position = |id: MemoryId| {
            decision
                .selected
                .iter()
                .position(|item| item.memory.id() == id)
                .unwrap_or(usize::MAX)
        };
        assert!(
            position(chat_new.id()) < position(chat_old.id()),
            "30-day half-life must rank the newer chat first: {}",
            decision.format_trace()
        );
        assert!(
            position(fact_old.id()) < position(chat_old.id()),
            "a long-term fact must not fade like a 30-day chat line: {}",
            decision.format_trace()
        );
        let old_score = decision
            .candidates
            .iter()
            .find(|item| item.memory.id() == chat_old.id())
            .expect("old chat scored");
        let fact_score = decision
            .candidates
            .iter()
            .find(|item| item.memory.id() == fact_old.id())
            .expect("fact scored");
        assert!(
            (old_score.recency - 0.5).abs() < 0.02,
            "{}",
            old_score.recency
        );
        assert!(fact_score.recency > 0.9, "{}", fact_score.recency);
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.id() != hot.id()),
            "the fresh important common-word row is not ranked in: {}",
            decision.format_trace()
        );
    }

    #[test]
    fn fact_key_supersede_keeps_only_the_latest_profile_and_agreement() {
        let policy = RetrievalPolicy::semantic_default();
        let now = Utc::now();
        let older_name = with_subject("以后叫我小明", "称呼", now - Duration::days(10));
        let newer_name = with_subject("以后叫我阿明", "称呼", now - Duration::days(1));
        let taboo = with_subject("别提考试", "禁忌", now - Duration::days(2));
        let older_coffee = agreement("coffee", "约定喝美式", 90, now - Duration::days(20));
        let newer_coffee = agreement("coffee", "约定改喝拿铁", 30, now - Duration::days(2));
        let chatter_old = {
            let draft = MemoryDraft::new(
                person_scope(),
                MemoryKind::Conversation,
                "闲聊美式",
                now - Duration::days(3),
            )
            .expect("draft")
            .with_tags([format!("{FACT_KEY_TAG_PREFIX}coffee")])
            .expect("tag");
            Memory::from_draft(MemoryId::new(), &draft, now - Duration::days(3)).expect("memory")
        };
        let chatter_new = {
            let draft = MemoryDraft::new(person_scope(), MemoryKind::Conversation, "闲聊拿铁", now)
                .expect("draft")
                .with_tags([format!("{FACT_KEY_TAG_PREFIX}coffee")])
                .expect("tag");
            Memory::from_draft(MemoryId::new(), &draft, now).expect("memory")
        };
        let pool = vec![
            older_name.clone(),
            newer_name.clone(),
            taboo.clone(),
            older_coffee.clone(),
            newer_coffee.clone(),
            chatter_old.clone(),
            chatter_new.clone(),
        ];
        let mut semantic = HashMap::new();
        for item in &pool {
            semantic.insert(item.id().into_uuid(), 0.9);
        }
        let decision = select_memories(&pool, "称呼和咖啡约定改口", now, None, &semantic, &policy);
        let candidate_ids: HashSet<MemoryId> = decision
            .candidates
            .iter()
            .map(|item| item.memory.id())
            .collect();
        assert!(
            !candidate_ids.contains(&older_name.id()),
            "older profile subject must leave the pool"
        );
        assert!(candidate_ids.contains(&newer_name.id()));
        assert!(
            candidate_ids.contains(&taboo.id()),
            "a different fact key stays"
        );
        assert!(!candidate_ids.contains(&older_coffee.id()));
        assert!(candidate_ids.contains(&newer_coffee.id()));
        assert!(
            candidate_ids.contains(&chatter_old.id()) && candidate_ids.contains(&chatter_new.id()),
            "conversation rows are not fact-keyed, even with the tag"
        );
        assert!(
            decision
                .selected
                .iter()
                .any(|item| item.memory.id() == newer_name.id())
        );
        assert!(
            decision
                .selected
                .iter()
                .all(|item| item.memory.id() != older_name.id())
        );

        let lines = crate::profile_lines(&[older_name, newer_name.clone(), taboo.clone()]);
        assert!(lines.iter().any(|line| line.contains("阿明")));
        assert!(lines.iter().all(|line| !line.contains("小明")));
        assert!(lines.iter().any(|line| line.contains("别提考试")));

        let collapsed = latest_by_fact_key(&pool);
        assert!(
            collapsed
                .iter()
                .any(|memory| memory.id() == newer_coffee.id())
        );
        assert!(
            collapsed
                .iter()
                .all(|memory| memory.id() != older_coffee.id())
        );
        assert_eq!(
            collapsed
                .iter()
                .filter(|memory| memory.kind() == MemoryKind::Conversation)
                .count(),
            2
        );
    }
}
