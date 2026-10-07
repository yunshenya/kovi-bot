//! Extract, fulfill, and release **her own** promises off the hot path.
//!
//! After a reply is delivered, a cheap model gateway call judges the turn: did
//! she just commit to something, did she do it, did the other person release
//! her. A silent turn cannot create a new promise; the only useful question is
//! whether an existing open own-promise was released. That judgement runs only
//! when the in-process behavioral index already has one in person or
//! conversation scope — no DB round-trip, no phrase list, no lexical
//! prefilter. Empty text and silent turns with nothing open are skipped.
//! Fail-soft: timeout, parse failure, and protocol leakage all drop the
//! judgement.

use crate::model::semantic::{crosses_reply_or_tool_protocol, internal_judgement_json};
use crate::model::utils::params_model_without_reply_guidance;
use crate::model::{BotMemory, Roles};
use crate::quiet_commitment;
use chrono::{DateTime, Duration, Local, Timelike, Utc};
use kovi::tokio::time::timeout;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use yunxi_core::{
    BehavioralItem, BehavioralItemId, ConversationId, MAX_FOLLOWUPS_DUE, OwnPromiseBrief, PersonId,
    QuietScopeKind,
};

const JUDGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
const MAX_OUTPUT_TOKENS: u32 = 280;
const MAX_INPUT_CHARS: usize = 400;
const MAX_OPEN_PROMISE_CHARS: usize = 160;
const MIN_CONFIDENCE: f32 = 0.6;
const MAX_PENDING_TURNS: usize = 256;
const MAX_PROMISES_PER_TURN: usize = 3;
const MAX_DUE_OFFSET_MINUTES: i64 = 30 * 24 * 60;
const DEFAULT_TTL: Duration = Duration::days(7);
const DUE_GRACE: Duration = Duration::days(1);
const FOLLOWUP_RETRY: std::time::Duration = std::time::Duration::from_secs(3_600);
const NIGHT_START_MINUTE: u32 = 23 * 60;
const NIGHT_END_MINUTE: u32 = 8 * 60;

#[derive(Debug, Clone)]
struct PendingTurn {
    person_id: PersonId,
    conversation_id: ConversationId,
    qq_group_id: Option<i64>,
    qq_user_id: i64,
    inbound: String,
    sequence: u64,
}

#[derive(Default)]
struct PendingTurns {
    entries: HashMap<yunxi_core::EventId, PendingTurn>,
    sequence: u64,
}

static PENDING: OnceLock<Mutex<PendingTurns>> = OnceLock::new();
static FOLLOWUP_ATTEMPTS: OnceLock<Mutex<HashMap<BehavioralItemId, Instant>>> = OnceLock::new();

fn pending() -> &'static Mutex<PendingTurns> {
    PENDING.get_or_init(|| Mutex::new(PendingTurns::default()))
}

fn followup_attempts() -> &'static Mutex<HashMap<BehavioralItemId, Instant>> {
    FOLLOWUP_ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Ingress: remember the inbound line so extraction can run after delivery.
pub(crate) fn stash_turn(
    event_id: yunxi_core::EventId,
    person_id: PersonId,
    conversation_id: ConversationId,
    qq_group_id: Option<i64>,
    qq_user_id: i64,
    inbound: &str,
) {
    let Ok(mut pending) = pending().lock() else {
        return;
    };
    if pending.entries.len() >= MAX_PENDING_TURNS
        && let Some(oldest) = pending
            .entries
            .iter()
            .min_by_key(|(_, turn)| turn.sequence)
            .map(|(id, _)| *id)
    {
        pending.entries.remove(&oldest);
    }
    pending.sequence = pending.sequence.saturating_add(1);
    let sequence = pending.sequence;
    pending.entries.insert(
        event_id,
        PendingTurn {
            person_id,
            conversation_id,
            qq_group_id,
            qq_user_id,
            inbound: truncate(inbound, MAX_INPUT_CHARS),
            sequence,
        },
    );
}

/// After a visible reply is sent: extract / fulfill / release. Fire-and-forget.
pub(crate) fn observe_delivered_reply(event_id: yunxi_core::EventId, reply: &str) {
    let reply = truncate(reply, MAX_INPUT_CHARS);
    if reply.trim().is_empty() {
        return;
    }
    let Some(turn) = take_pending(event_id) else {
        return;
    };
    kovi::tokio::spawn(async move {
        judge_turn(turn, Some(reply)).await;
    });
}

/// After a silent turn: ask whether the inbound released an existing
/// own-promise. She did not speak, so a new promise is impossible; skip the
/// gateway unless the in-process index already has one in scope.
pub(crate) fn observe_silent_turn(event_id: yunxi_core::EventId) {
    let Some(turn) = take_pending(event_id) else {
        return;
    };
    if turn.inbound.trim().is_empty() {
        return;
    }
    let open = open_own_promises_in_scope(&turn);
    if skip_silent_without_open_promises(None, &open) {
        log_silent_skip(&turn);
        return;
    }
    kovi::tokio::spawn(async move {
        judge_turn(turn, None).await;
    });
}

fn take_pending(event_id: yunxi_core::EventId) -> Option<PendingTurn> {
    pending().lock().ok()?.entries.remove(&event_id)
}

fn open_own_promises_in_scope(turn: &PendingTurn) -> Vec<OwnPromiseBrief> {
    quiet_commitment::open_promises_for(Some(turn.person_id), Some(turn.conversation_id))
}

fn skip_silent_without_open_promises(reply: Option<&str>, open: &[OwnPromiseBrief]) -> bool {
    reply.is_none() && open.is_empty()
}

fn log_silent_skip(turn: &PendingTurn) {
    kovi::log::debug!(
        "Yunxi own-promise judgement skipped: silent turn with no open own-promises person_id={} conversation_id={}",
        turn.person_id,
        turn.conversation_id
    );
}

async fn judge_turn(turn: PendingTurn, reply: Option<String>) {
    let open = open_own_promises_in_scope(&turn);
    if skip_silent_without_open_promises(reply.as_deref(), &open) {
        log_silent_skip(&turn);
        return;
    }
    let Some(judgement) = ask_model(&turn, reply.as_deref(), &open).await else {
        return;
    };
    apply_judgement(&turn, judgement);
}

#[derive(Debug, Clone, PartialEq)]
struct ExtractedPromise {
    summary: String,
    source_line: String,
    scope: QuietScopeKind,
    due_offset_minutes: Option<i64>,
    confidence: f32,
}

#[derive(Debug, Clone, PartialEq)]
struct TurnJudgement {
    promises: Vec<ExtractedPromise>,
    fulfilled: Vec<BehavioralItemId>,
    released: Vec<BehavioralItemId>,
}

#[derive(serde::Deserialize)]
struct RawExtractedPromise {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    source_line: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    due_offset_minutes: Option<f64>,
    #[serde(default)]
    confidence: f32,
}

#[derive(serde::Deserialize)]
struct RawTurnJudgement {
    #[serde(default)]
    promises: Vec<RawExtractedPromise>,
    #[serde(default)]
    fulfilled: Vec<String>,
    #[serde(default)]
    released: Vec<String>,
}

fn parse_judgement(content: &str, open: &[OwnPromiseBrief]) -> Option<TurnJudgement> {
    if crosses_reply_or_tool_protocol(content) {
        return None;
    }
    let value = internal_judgement_json(content)?;
    let raw: RawTurnJudgement = serde_json::from_str(value).ok()?;
    let promises = raw
        .promises
        .into_iter()
        .filter_map(validate_extracted)
        .take(MAX_PROMISES_PER_TURN)
        .collect();
    Some(TurnJudgement {
        promises,
        fulfilled: resolve_ids(&raw.fulfilled, open),
        released: resolve_ids(&raw.released, open),
    })
}

fn validate_extracted(raw: RawExtractedPromise) -> Option<ExtractedPromise> {
    if !raw.confidence.is_finite() || raw.confidence < MIN_CONFIDENCE {
        return None;
    }
    let summary = truncate(raw.summary.trim(), 120);
    let source_line = truncate(raw.source_line.trim(), 200);
    if summary.is_empty() || source_line.is_empty() {
        return None;
    }
    let scope = match raw.scope.trim() {
        "group" | "conversation" => QuietScopeKind::Group,
        "person" | "self" | "" => QuietScopeKind::Person,
        _ => return None,
    };
    let due_offset_minutes = raw.due_offset_minutes.and_then(|value| {
        if !value.is_finite() {
            return None;
        }
        let minutes = value.round() as i64;
        (1..=MAX_DUE_OFFSET_MINUTES)
            .contains(&minutes)
            .then_some(minutes)
    });
    Some(ExtractedPromise {
        summary,
        source_line,
        scope,
        due_offset_minutes,
        confidence: raw.confidence.clamp(0.0, 1.0),
    })
}

fn resolve_ids(values: &[String], open: &[OwnPromiseBrief]) -> Vec<BehavioralItemId> {
    let mut ids = Vec::new();
    for value in values {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if let Ok(uuid) = value.parse::<uuid::Uuid>() {
            let id = BehavioralItemId::from_uuid(uuid);
            if open.iter().any(|item| item.id == id) {
                ids.push(id);
            }
            continue;
        }
        if let Some(item) = open.iter().find(|item| item.summary == value) {
            ids.push(item.id);
        }
    }
    ids
}

fn prompt(turn: &PendingTurn, reply: Option<&str>, open: &[OwnPromiseBrief]) -> String {
    let mut open_block = String::new();
    for item in open.iter().take(MAX_FOLLOWUPS_DUE.saturating_add(4)) {
        let due = item
            .due_at
            .map(|due| due.to_rfc3339())
            .unwrap_or_else(|| "none".to_owned());
        open_block.push_str(&format!(
            "- id={} summary={} due={due}\n",
            item.id.as_uuid(),
            truncate(&item.summary, MAX_OPEN_PROMISE_CHARS)
        ));
    }
    if open_block.is_empty() {
        open_block = "(none)\n".to_owned();
    }
    let her = reply.unwrap_or("(she did not send a visible reply this turn)");
    format!(
        "You are judging 芸汐's own commitments. Do not write a user-facing reply.\n\
         Decide from the full turn (what the other person said, what she said, and any open promises).\n\
         A promise is something SHE committed to do, tell, remind, check, or change — including agreeing to a request.\n\
         Do not treat a promise to stop talking / not reply as an own-promise; that is a different gate.\n\
         Jokes, hypotheticals, and narrating someone else's plan are not promises.\n\
         fulfilled = she just did an open promise in this reply.\n\
         released = the other person clearly freed her from an open promise this turn.\n\
         Only output one JSON object, no Markdown:\n\
         {{\"promises\":[{{\"summary\":\"\",\"source_line\":\"\",\"scope\":\"person|group\",\"due_offset_minutes\":null,\"confidence\":0.0}}],\"fulfilled\":[],\"released\":[]}}\n\
         - summary: short, third-person, what she committed to do or keep doing.\n\
         - source_line: the exact sentence she sent that is the commitment. Empty if she did not speak.\n\
         - scope: person = this speaker; group = this group. Never global.\n\
         - due_offset_minutes: minutes from now until she should follow up, or null if it is only a consistency commitment.\n\
         - fulfilled/released: ids from the open list (UUID strings). Empty arrays if none.\n\
         - confidence 0..1. Below 0.6 the host ignores the item.\n\n\
         Open promises:\n{open_block}\n\
         Other person: {}\n\
         芸汐: {her}",
        turn.inbound
    )
}

async fn ask_model(
    turn: &PendingTurn,
    reply: Option<&str>,
    open: &[OwnPromiseBrief],
) -> Option<TurnJudgement> {
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: "你是芸汐的内部承诺判据层，只做判断，不回复用户，也不生成任何发送内容。"
                .to_string(),
        },
        BotMemory {
            role: Roles::User,
            content: prompt(turn, reply, open),
        },
    ];
    let response = crate::model::llm_trace::with_purpose(
        "own_promise",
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
        kovi::log::info!("Yunxi own-promise judgement timed out; skipped");
        return None;
    };
    if crate::model::utils::is_model_error_response(&response.content) {
        kovi::log::info!("Yunxi own-promise judgement failed; skipped");
        return None;
    }
    let judgement = parse_judgement(&response.content, open);
    if judgement.is_none() {
        kovi::log::info!(
            "Yunxi own-promise judgement unparsed; skipped chars={}",
            response.content.chars().count()
        );
    }
    judgement
}

fn apply_judgement(turn: &PendingTurn, judgement: TurnJudgement) {
    let now = Utc::now();
    for extracted in judgement.promises {
        let scope = match (extracted.scope, turn.qq_group_id) {
            (QuietScopeKind::Group, None) => QuietScopeKind::Person,
            (scope, _) => scope,
        };
        let person_id = (scope == QuietScopeKind::Person).then_some(turn.person_id);
        let conversation_id = match scope {
            QuietScopeKind::Group => Some(turn.conversation_id),
            QuietScopeKind::Person => Some(turn.conversation_id),
            QuietScopeKind::Global => None,
        };
        let due_at = extracted
            .due_offset_minutes
            .map(|minutes| now + Duration::minutes(minutes));
        let expires_at = Some(due_at.map_or(now + DEFAULT_TTL, |due| due + DUE_GRACE));
        let item = BehavioralItem::own_promise(
            scope,
            person_id,
            conversation_id,
            extracted.summary,
            extracted.source_line,
            now,
            due_at,
            expires_at,
            extracted.confidence,
        );
        quiet_commitment::record_own_promise(item, turn.qq_group_id, Some(turn.qq_user_id));
    }
    for id in judgement.fulfilled {
        quiet_commitment::fulfill_own_promise(id);
    }
    for id in judgement.released {
        quiet_commitment::release_own_promise(id);
    }
}

/// Night hours for unsolicited own-promise follow-ups (23:00–08:00 local),
/// unioned with configured outgoing call quiet hours when set.
#[must_use]
pub(crate) fn in_night_hours(now: DateTime<Local>) -> bool {
    let minute = now.hour() * 60 + now.minute();
    let in_default_night = !(NIGHT_END_MINUTE..NIGHT_START_MINUTE).contains(&minute);
    let in_configured = crate::config::get()
        .qq_call()
        .outgoing_quiet_hours()
        .is_some_and(|hours| hours.contains_minute(minute));
    in_default_night || in_configured
}

#[must_use]
pub(crate) fn followups_ready(now: DateTime<Utc>) -> Vec<quiet_commitment::DuePromiseFollowup> {
    if in_night_hours(now.with_timezone(&Local)) {
        return Vec::new();
    }
    let mut due = quiet_commitment::due_promise_followups();
    let Ok(mut attempts) = followup_attempts().lock() else {
        return due;
    };
    attempts.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(86_400));
    due.retain(|item| {
        attempts
            .get(&item.brief.id)
            .is_none_or(|at| at.elapsed() >= FOLLOWUP_RETRY)
    });
    due.truncate(MAX_FOLLOWUPS_DUE);
    due
}

pub(crate) fn mark_followup_attempted(id: BehavioralItemId) {
    if let Ok(mut attempts) = followup_attempts().lock() {
        attempts.insert(id, Instant::now());
    }
}

pub(crate) fn mark_followup_delivered(id: BehavioralItemId) {
    quiet_commitment::fulfill_own_promise(id);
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

    fn person_promise(summary: &str) -> OwnPromiseBrief {
        let item = BehavioralItem::own_promise(
            QuietScopeKind::Person,
            Some(PersonId::new()),
            None,
            summary.to_owned(),
            summary.to_owned(),
            Utc::now(),
            None,
            None,
            0.9,
        );
        assert!(
            item.is_active_now(Utc::now()),
            "a freshly extracted own promise must still be active"
        );
        item.as_brief()
    }

    #[test]
    fn a_bare_utterance_is_not_a_promise_without_model_json() {
        assert!(
            parse_judgement("明天提醒你", &[]).is_none(),
            "extraction must not string-match the source line"
        );
        assert!(parse_judgement("等我查一下再告诉你", &[]).is_none());
        assert!(parse_judgement("好，我下次不叫你小笨蛋了", &[]).is_none());
    }

    #[test]
    fn model_json_records_a_due_promise_and_ignores_low_confidence() {
        let parsed = parse_judgement(
            r#"{"promises":[{"summary":"明天提醒对方","source_line":"明天提醒你","scope":"person","due_offset_minutes":720,"confidence":0.9},{"summary":"x","source_line":"x","scope":"person","due_offset_minutes":null,"confidence":0.2}],"fulfilled":[],"released":[]}"#,
            &[],
        )
        .expect("json");
        assert_eq!(parsed.promises.len(), 1);
        assert_eq!(parsed.promises[0].summary, "明天提醒对方");
        assert_eq!(parsed.promises[0].due_offset_minutes, Some(720));
        assert!(parsed.fulfilled.is_empty());
    }

    #[test]
    fn fulfillment_and_release_resolve_open_ids() {
        let open = person_promise("下次不叫小笨蛋");
        let parsed = parse_judgement(
            &format!(
                r#"{{"promises":[],"fulfilled":["{}"],"released":[]}}"#,
                open.id.as_uuid()
            ),
            std::slice::from_ref(&open),
        )
        .expect("json");
        assert_eq!(parsed.fulfilled, vec![open.id]);
        let by_summary = parse_judgement(
            r#"{"promises":[],"fulfilled":[],"released":["下次不叫小笨蛋"]}"#,
            std::slice::from_ref(&open),
        )
        .expect("json");
        assert_eq!(by_summary.released, vec![open.id]);
    }

    #[test]
    fn night_hours_cover_late_evening_and_early_morning() {
        let evening = Local::now()
            .date_naive()
            .and_hms_opt(23, 30, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .or_else(|| {
                Local::now()
                    .date_naive()
                    .and_hms_opt(23, 30, 0)
                    .unwrap()
                    .and_local_timezone(Local)
                    .earliest()
            });
        if let Some(evening) = evening {
            assert!(in_night_hours(evening));
        }
        let afternoon = Local::now()
            .date_naive()
            .and_hms_opt(15, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .or_else(|| {
                Local::now()
                    .date_naive()
                    .and_hms_opt(15, 0, 0)
                    .unwrap()
                    .and_local_timezone(Local)
                    .earliest()
            });
        if let Some(afternoon) = afternoon {
            assert!(!in_night_hours(afternoon));
        }
    }

    #[test]
    fn protocol_marked_output_is_dropped() {
        assert!(
            parse_judgement(
                "[[REPLY_ACTION]]{\"promises\":[{\"summary\":\"x\",\"source_line\":\"x\",\"scope\":\"person\",\"confidence\":1.0}]}",
                &[]
            )
            .is_none()
        );
    }

    fn sample_turn() -> PendingTurn {
        PendingTurn {
            person_id: PersonId::new(),
            conversation_id: ConversationId::new(),
            qq_group_id: None,
            qq_user_id: 88_888_888,
            inbound: "那你不用记了".to_owned(),
            sequence: 1,
        }
    }

    fn plant_open_promise(turn: &PendingTurn) -> BehavioralItemId {
        let now = Utc::now();
        let item = BehavioralItem::own_promise(
            QuietScopeKind::Person,
            Some(turn.person_id),
            Some(turn.conversation_id),
            "明天提醒对方".to_owned(),
            "明天提醒你".to_owned(),
            now,
            None,
            None,
            0.9,
        );
        let id = item.id;
        quiet_commitment::record_own_promise(item, turn.qq_group_id, Some(turn.qq_user_id));
        id
    }

    async fn gateway_calls_for(
        turn: PendingTurn,
        reply: Option<String>,
        label: &'static str,
    ) -> usize {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let called = Arc::new(AtomicUsize::new(0));
        let flag = Arc::clone(&called);
        crate::model::llm_mock::with_mock_model(
            label,
            move |_| {
                flag.fetch_add(1, Ordering::SeqCst);
                r#"{"promises":[],"fulfilled":[],"released":[]}"#.to_string()
            },
            async move {
                judge_turn(turn, reply).await;
            },
        )
        .await;
        called.load(Ordering::SeqCst)
    }

    #[test]
    fn silent_turn_without_open_promises_does_not_call_the_gateway() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                use std::sync::Arc;
                use std::sync::atomic::{AtomicUsize, Ordering};

                let called = Arc::new(AtomicUsize::new(0));
                let flag = Arc::clone(&called);
                crate::model::llm_mock::with_mock_model(
                    "own-promise silent skip observe",
                    move |_| {
                        flag.fetch_add(1, Ordering::SeqCst);
                        r#"{"promises":[],"fulfilled":[],"released":[]}"#.to_string()
                    },
                    async {
                        let event_id = yunxi_core::EventId::new();
                        let turn = sample_turn();
                        stash_turn(
                            event_id,
                            turn.person_id,
                            turn.conversation_id,
                            turn.qq_group_id,
                            turn.qq_user_id,
                            &turn.inbound,
                        );
                        observe_silent_turn(event_id);
                    },
                )
                .await;
                assert_eq!(
                    called.load(Ordering::SeqCst),
                    0,
                    "silent turn with no open own-promises must not call the gateway"
                );
                assert_eq!(
                    gateway_calls_for(sample_turn(), None, "own-promise silent skip judge").await,
                    0,
                    "judge_turn must also skip a silent turn with no open own-promises"
                );
            });
    }

    #[test]
    fn silent_turn_with_an_open_promise_calls_the_gateway() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let turn = sample_turn();
                let id = plant_open_promise(&turn);
                let calls = gateway_calls_for(turn, None, "own-promise silent with open").await;
                quiet_commitment::fulfill_own_promise(id);
                assert_eq!(
                    calls, 1,
                    "silent turn with an open own-promise must still judge release"
                );
            });
    }

    #[test]
    fn visible_turn_calls_the_gateway_even_without_open_promises() {
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                let calls = gateway_calls_for(
                    sample_turn(),
                    Some("好，明天提醒你".to_owned()),
                    "own-promise visible turn",
                )
                .await;
                assert_eq!(
                    calls, 1,
                    "visible turns must still extract even when nothing is already open"
                );
            });
    }
}
