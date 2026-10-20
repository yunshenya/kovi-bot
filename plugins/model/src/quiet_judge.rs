//! Same-turn quiet classification: a short model judgement before the speak gate.
//!
//! Keyword lists cannot tell a stop-request from a complaint, a joke, or a
//! request aimed at someone else. This module asks the existing model gateway
//! (fast/cheap profile, tiny JSON, recent lines of context) and writes the
//! overlay only when the model is confident. Timeout and error fail open to
//! `none`; the async relation-evidence path still confirms or lifts later.

use crate::model::semantic::{crosses_reply_or_tool_protocol, internal_judgement_json};
use crate::model::{BotMemory, ModelGateway, Roles};
use crate::quiet_commitment::{QuietRequest, parse_model_quiet_request};
use kovi::tokio::time::{Duration, timeout};

/// Purpose tag for `#llm-trace` / gateway logs.
pub(crate) const JUDGE_PURPOSE: &str = "quiet_commitment_judge";

/// Structured JSON contract. The model must emit exactly this object.
pub(crate) const JUDGE_SCHEMA: &str = r#"{"kind":"quiet_request|quiet_release|none","ask_whom":"her|other|unspecified","scope":"person|group","duration_secs":null,"confidence":0.0}"#;

/// Short classifier prompt. Categories are decided from context, never by
/// matching a fixed phrase list.
pub(crate) const JUDGE_PROMPT: &str = "\
You are 芸汐's internal quiet-boundary classifier. Judge only whether this inbound \
message is about 芸汐 (the bot) stopping or resuming replies. Do not write a user-facing reply.\n\
Decide from conversational context, not from isolated words. Jokes, teasing, quoting others, \
role-play, and telling a human (not 芸汐) to be quiet are none.\n\
- quiet_request: someone wants 芸汐 herself to stop replying / stay quiet. A complaint that she \
kept talking after already being asked to stop is still quiet_request, not a release.\n\
- quiet_release: they clearly invite her to talk again (a new direct question to her, or an \
explicit 'you can speak'). Complaints are not a release.\n\
- none: everything else, including jokes and requests aimed at someone other than her.\n\
ask_whom is 'her' only when the request targets 芸汐. If it targets anyone else, kind must be none.\n\
scope: person = this speaker; group = the whole group should stay quiet.\n\
duration_secs: a stated duration in seconds, otherwise null.\n\
confidence: 0..1 how sure you are. Lower it when the utterance is ambiguous.\n\
Output one JSON object only, no markdown, no extra keys:\n";

const MAX_OUTPUT_TOKENS: u32 = 120;
const MAX_INPUT_CHARS: usize = 400;
const MAX_CONTEXT_CHARS: usize = 800;
const CONTEXT_LINE_LIMIT: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum QuietJudgeKind {
    QuietRequest,
    QuietRelease,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct QuietJudgeDecision {
    pub(crate) kind: QuietJudgeKind,
    pub(crate) request: Option<QuietRequest>,
    pub(crate) confidence: f32,
}

impl QuietJudgeDecision {
    fn none() -> Self {
        Self {
            kind: QuietJudgeKind::None,
            request: None,
            confidence: 0.0,
        }
    }
}

#[derive(serde::Deserialize)]
struct RawJudge {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    ask_whom: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    duration_secs: Option<f64>,
    #[serde(default)]
    confidence: f32,
}

/// Skip the gateway when the utterance cannot be about silencing her.
pub(crate) fn should_skip_judge(addressed_to_her: bool, recent_bot_turn: bool, text: &str) -> bool {
    text.trim().is_empty() || (!addressed_to_her && !recent_bot_turn)
}

/// 群聊点名、并且回复间隔还没走完时，quiet judge 和识图都等到这段间隔结束再做。
///
/// 私聊不走这里。没点名、管理员、带图、明确要发好几条、频率窗口已满、
/// 间隔已经是 0 或还没有过回复，都不推迟。频率满了仍立刻判定，免得
/// 「别说了」跟被丢掉的那一轮一起消失。
pub(crate) fn addressed_group_side_work_waits_for_the_gap(
    in_private_chat: bool,
    addressed: bool,
    sender_is_admin: bool,
    has_image: bool,
    explicit_message_count: bool,
    gap_remaining_ms: Option<u64>,
    rate_window_full: bool,
) -> bool {
    if in_private_chat
        || !addressed
        || sender_is_admin
        || has_image
        || explicit_message_count
        || rate_window_full
    {
        return false;
    }
    gap_remaining_ms.is_some_and(|remaining| remaining > 0)
}

/// 入站立刻判定一条群消息。私聊不走这个入口。
pub(crate) async fn judge_group_inbound_now(
    group_id: i64,
    user_id: i64,
    text: &str,
    addressed_to_her: bool,
) -> bool {
    judge_inbound_text(
        Some(group_id),
        user_id,
        text,
        addressed_to_her,
        crate::model::conversation_continuation_active_now(group_id),
    )
    .await
}

/// Same-turn overlay write, run before the speak gate / Host interjection.
///
/// Fail-open: timeout, parse failure, low confidence, and skip all leave the
/// overlay unchanged (`none`). Returns whether this conversation is quiet
/// after the judgement (including an already-live overlay).
pub(crate) async fn judge_inbound_text(
    group_id: Option<i64>,
    user_id: i64,
    text: &str,
    addressed_to_her: bool,
    recent_bot_turn: bool,
) -> bool {
    let policy = crate::quiet_commitment::QuietPolicy::from_config();
    if !policy.enabled() {
        return crate::quiet_commitment::conversation_overlay_quiet(group_id, user_id);
    }
    let (judge_enabled, profile, min_confidence) = {
        let config = crate::config::get();
        let judge = config.silence();
        (
            judge.quiet_commitment_judge_enabled(),
            judge.quiet_commitment_judge_profile().to_string(),
            judge.quiet_commitment_judge_min_confidence(),
        )
    };
    if !judge_enabled {
        kovi::log::info!(
            "Yunxi quiet judge skipped: judge disabled group_id={group_id:?} user_id={user_id}"
        );
        return crate::quiet_commitment::conversation_overlay_quiet(group_id, user_id);
    }
    if should_skip_judge(addressed_to_her, recent_bot_turn, text) {
        kovi::log::info!(
            "Yunxi quiet judge skipped: no recent bot turn and not addressed group_id={group_id:?} user_id={user_id}"
        );
        return crate::quiet_commitment::conversation_overlay_quiet(group_id, user_id);
    }

    let context = recent_context(group_id);
    let decision = classify(text, &context, &profile).await;
    let Some(decision) = decision else {
        return crate::quiet_commitment::conversation_overlay_quiet(group_id, user_id);
    };
    if !decision.confidence.is_finite() || decision.confidence < min_confidence {
        kovi::log::info!(
            "Yunxi quiet judge below confidence threshold: confidence={} min={} group_id={:?} user_id={}",
            decision.confidence,
            min_confidence,
            group_id,
            user_id
        );
        return crate::quiet_commitment::conversation_overlay_quiet(group_id, user_id);
    }

    match decision.kind {
        QuietJudgeKind::QuietRequest => {
            if let Some(request) = decision.request {
                crate::quiet_commitment::apply_same_turn_request(
                    group_id,
                    user_id,
                    request,
                    decision.confidence,
                );
            }
        }
        QuietJudgeKind::QuietRelease => {
            crate::quiet_commitment::apply_same_turn_release(group_id, user_id);
        }
        QuietJudgeKind::None => {}
    }
    crate::quiet_commitment::conversation_overlay_quiet(group_id, user_id)
}

async fn classify(text: &str, context: &str, profile: &str) -> Option<QuietJudgeDecision> {
    let timeout_ms = {
        let config = crate::config::get();
        config.silence().quiet_commitment_judge_timeout_ms().max(1)
    };
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: format!(
                "{JUDGE_PROMPT}{JUDGE_SCHEMA}\n\
                 You output JSON only."
            ),
        },
        BotMemory {
            role: Roles::User,
            content: format!(
                "recent_context:\n{}\n\ncurrent_message:\n{}",
                truncate(context, MAX_CONTEXT_CHARS),
                truncate(text, MAX_INPUT_CHARS)
            ),
        },
    ];
    let model_override = model_override_from_profile(profile);
    let response = crate::model::llm_trace::with_purpose(
        JUDGE_PURPOSE,
        crate::model::llm_trace::with_model_override(model_override, async {
            timeout(
                Duration::from_millis(timeout_ms),
                ModelGateway::complete_detached(&mut messages, MAX_OUTPUT_TOKENS),
            )
            .await
        }),
    )
    .await;
    match response {
        Ok(Some(memory)) => parse_decision(&memory.content),
        Ok(None) => {
            kovi::log::info!("Yunxi quiet judge error, fail-open none");
            None
        }
        Err(_) => {
            kovi::log::info!("Yunxi quiet judge timeout, fail-open none timeout_ms={timeout_ms}");
            None
        }
    }
}

fn model_override_from_profile(profile: &str) -> Option<String> {
    let trimmed = profile.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "fast" | "cheap" | "default" | "live" => None,
        _ => Some(trimmed.to_string()),
    }
}

pub(crate) fn parse_decision(content: &str) -> Option<QuietJudgeDecision> {
    if crosses_reply_or_tool_protocol(content) {
        return None;
    }
    let value = internal_judgement_json(content)?;
    let raw: RawJudge = serde_json::from_str(value).ok()?;
    if !raw.confidence.is_finite() {
        return None;
    }
    let confidence = raw.confidence.clamp(0.0, 1.0);
    let kind = match raw.kind.trim().to_ascii_lowercase().as_str() {
        "quiet_request" => QuietJudgeKind::QuietRequest,
        "quiet_release" => QuietJudgeKind::QuietRelease,
        "none" => QuietJudgeKind::None,
        _ => return None,
    };
    if kind == QuietJudgeKind::QuietRequest {
        let whom = raw.ask_whom.trim().to_ascii_lowercase();
        if whom != "her" && !whom.is_empty() && whom != "yunxi" && whom != "芸汐" {
            return Some(QuietJudgeDecision::none());
        }
        if whom.is_empty() {
            return Some(QuietJudgeDecision {
                kind: QuietJudgeKind::None,
                request: None,
                confidence,
            });
        }
        let request = parse_model_quiet_request(
            if raw.scope.trim().is_empty() {
                "person"
            } else {
                raw.scope.trim()
            },
            raw.duration_secs,
        )?;
        return Some(QuietJudgeDecision {
            kind,
            request: Some(request),
            confidence,
        });
    }
    Some(QuietJudgeDecision {
        kind,
        request: None,
        confidence,
    })
}

fn recent_context(group_id: Option<i64>) -> String {
    let Some(group_id) = group_id else {
        return String::new();
    };
    crate::model::recent_lines_for_quiet_judge(group_id, CONTEXT_LINE_LIMIT)
}

fn truncate(value: &str, max_chars: usize) -> String {
    value.trim().chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quiet_commitment::{erase_qq_group, erase_qq_user, qq_inbound_is_quiet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn isolate(group_id: i64, user_id: i64) {
        erase_qq_user(user_id);
        erase_qq_group(group_id);
    }

    #[test]
    fn production_quiet_path_has_no_string_matching_fallback() {
        let production = [
            include_str!("quiet_commitment.rs"),
            include_str!("quiet_judge.rs"),
        ]
        .into_iter()
        .map(|src| src.split("mod tests {").next().unwrap_or(src))
        .collect::<Vec<_>>();
        for src in production {
            for needle in ["别回我", "你闭嘴", "不是让你", "别回复我", "别理我"] {
                assert!(
                    !src.contains(needle),
                    "quiet detection must not keep a keyword fallback for {needle:?}"
                );
            }
            assert!(
                !src.contains("const COMPLAINT")
                    && !src.contains("lexical_quiet_hint")
                    && !src.contains("text.contains(marker)"),
                "quiet detection must not keep a phrase-list matcher"
            );
        }
    }

    #[test]
    fn skip_when_not_addressed_and_no_recent_bot_turn() {
        assert!(should_skip_judge(false, false, "随便说一句"));
        assert!(!should_skip_judge(true, false, "随便说一句"));
        assert!(!should_skip_judge(false, true, "随便说一句"));
        assert!(should_skip_judge(true, true, "   "));
    }

    #[test]
    fn parse_accepts_quiet_request_aimed_at_her() {
        let parsed = parse_decision(
            r#"{"kind":"quiet_request","ask_whom":"her","scope":"person","duration_secs":3600,"confidence":0.9}"#,
        )
        .expect("valid JSON");
        assert_eq!(parsed.kind, QuietJudgeKind::QuietRequest);
        assert!(parsed.request.is_some());
    }

    #[test]
    fn parse_treats_other_targets_and_jokes_as_none() {
        let other = parse_decision(
            r#"{"kind":"quiet_request","ask_whom":"other","scope":"person","duration_secs":null,"confidence":0.95}"#,
        )
        .expect("valid JSON");
        assert_eq!(other.kind, QuietJudgeKind::None);
        assert!(other.request.is_none());

        let joke = parse_decision(
            r#"{"kind":"none","ask_whom":"unspecified","scope":"person","duration_secs":null,"confidence":0.8}"#,
        )
        .expect("valid JSON");
        assert_eq!(joke.kind, QuietJudgeKind::None);
    }

    #[test]
    fn parse_keeps_complaints_as_requests_not_releases() {
        let complaint = parse_decision(
            r#"{"kind":"quiet_request","ask_whom":"her","scope":"person","duration_secs":null,"confidence":0.88}"#,
        )
        .expect("valid JSON");
        assert_eq!(complaint.kind, QuietJudgeKind::QuietRequest);
        assert_ne!(complaint.kind, QuietJudgeKind::QuietRelease);
    }

    #[test]
    fn keyword_phrases_do_not_write_overlay_without_a_model_decision() {
        let group_id = 41_414_141_i64;
        let user_id = 51_515_151_i64;
        isolate(group_id, user_id);
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                crate::model::llm_mock::with_mock_model(
                    "quiet judge none",
                    |_| {
                        r#"{"kind":"none","ask_whom":"unspecified","scope":"person","duration_secs":null,"confidence":0.99}"#
                            .to_string()
                    },
                    async {
                        for text in ["别回我", "你闭嘴", "不是让你别回复我了吗"] {
                            let quiet = judge_inbound_text(
                                Some(group_id),
                                user_id,
                                text,
                                true,
                                true,
                            )
                            .await;
                            assert!(
                                !quiet && !qq_inbound_is_quiet(group_id, user_id),
                                "phrase {text:?} must not plant quiet without a model request"
                            );
                        }
                    },
                )
                .await;
            });
        isolate(group_id, user_id);
    }

    #[test]
    fn model_quiet_request_plants_the_same_turn_overlay() {
        let group_id = 61_616_161_i64;
        let user_id = 71_717_171_i64;
        isolate(group_id, user_id);
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                crate::model::llm_mock::with_mock_model(
                    "quiet judge request",
                    |_| {
                        r#"{"kind":"quiet_request","ask_whom":"her","scope":"person","duration_secs":null,"confidence":0.92}"#
                            .to_string()
                    },
                    async {
                        let quiet = judge_inbound_text(
                            Some(group_id),
                            user_id,
                            "please stop answering me for a bit",
                            true,
                            true,
                        )
                        .await;
                        assert!(quiet, "confident quiet_request must write the overlay");
                        assert!(qq_inbound_is_quiet(group_id, user_id));
                    },
                )
                .await;
            });
        isolate(group_id, user_id);
    }

    #[test]
    fn skipped_calls_do_not_hit_the_gateway() {
        let group_id = 81_818_181_i64;
        let user_id = 91_919_191_i64;
        isolate(group_id, user_id);
        let called = Arc::new(AtomicBool::new(false));
        let called_flag = Arc::clone(&called);
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                crate::model::llm_mock::with_mock_model(
                    "quiet judge must not run",
                    move |_| {
                        called_flag.store(true, Ordering::SeqCst);
                        r#"{"kind":"quiet_request","ask_whom":"her","scope":"person","duration_secs":null,"confidence":1.0}"#
                            .to_string()
                    },
                    async {
                        let quiet = judge_inbound_text(
                            Some(group_id),
                            user_id,
                            "hello there",
                            false,
                            false,
                        )
                        .await;
                        assert!(!quiet);
                    },
                )
                .await;
            });
        assert!(
            !called.load(Ordering::SeqCst),
            "skip path must not call the model gateway"
        );
        isolate(group_id, user_id);
    }

    #[test]
    fn addressed_group_side_work_waits_only_while_a_gap_remains() {
        let waits = addressed_group_side_work_waits_for_the_gap;
        assert!(
            waits(false, true, false, false, false, Some(12_000), false),
            "点名、还差间隔、频率没满，才推迟"
        );
        assert!(!waits(true, true, false, false, false, Some(12_000), false));
        assert!(!waits(
            false,
            false,
            false,
            false,
            false,
            Some(12_000),
            false
        ));
        assert!(!waits(false, true, true, false, false, Some(12_000), false));
        assert!(!waits(false, true, false, true, false, Some(12_000), false));
        assert!(!waits(false, true, false, false, true, Some(12_000), false));
        assert!(
            !waits(false, true, false, false, false, Some(12_000), true),
            "频率窗口满了就立刻判定，不能把这一轮的安静请求一起丢掉"
        );
        assert!(!waits(false, true, false, false, false, Some(0), false));
        assert!(!waits(false, true, false, false, false, None, false));
    }

    #[test]
    fn invalid_gateway_payload_fails_open() {
        let group_id = 12_121_212_i64;
        let user_id = 13_131_313_i64;
        isolate(group_id, user_id);
        kovi::tokio::runtime::Runtime::new()
            .expect("test runtime")
            .block_on(async {
                crate::model::llm_mock::with_mock_model(
                    "quiet judge garbage",
                    |_| "not json at all".to_string(),
                    async {
                        let quiet =
                            judge_inbound_text(Some(group_id), user_id, "stop talking", true, true)
                                .await;
                        assert!(!quiet && !qq_inbound_is_quiet(group_id, user_id));
                    },
                )
                .await;
            });
        isolate(group_id, user_id);
    }
}
