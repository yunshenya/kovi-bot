//! Model-based feeling extraction and host-side scale queries.
//!
//! Parsing lives here so the shared post-turn JSON call in [`crate::own_promise`]
//! only grows by a defaulted `feelings` field beside open threads. No keyword /
//! lexical detection: only structured JSON.

use crate::quiet_commitment;
use yunxi_core::{
    FeelingBrief, FeelingKind, FeelingScaleParams, QuietScopeKind, combine_interjection_scales,
    feeling_hard_gates_block, feeling_proactive_scale, feeling_scale_reason, feeling_speak_scale,
    modulate_gated_percent,
};

const MAX_FEELINGS_PER_TURN: usize = 3;
const MAX_SUMMARY_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExtractedFeeling {
    pub kind: FeelingKind,
    pub scope: QuietScopeKind,
    pub valence: f32,
    pub intensity: f32,
    pub summary: String,
    pub confidence: f32,
}

#[derive(serde::Deserialize)]
pub(crate) struct RawExtractedFeeling {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    valence: f32,
    #[serde(default)]
    intensity: f32,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    confidence: f32,
}

#[must_use]
pub(crate) fn parse_feelings(
    raw: Vec<RawExtractedFeeling>,
    min_confidence: f32,
) -> Vec<ExtractedFeeling> {
    raw.into_iter()
        .filter_map(|item| validate_extracted(item, min_confidence))
        .take(MAX_FEELINGS_PER_TURN.min(yunxi_core::MAX_FEELINGS_PER_TARGET))
        .collect()
}

fn validate_extracted(raw: RawExtractedFeeling, min_confidence: f32) -> Option<ExtractedFeeling> {
    if !raw.confidence.is_finite() || raw.confidence < min_confidence {
        return None;
    }
    if !raw.valence.is_finite() || !(-1.0..=1.0).contains(&raw.valence) {
        return None;
    }
    if !raw.intensity.is_finite() || !(0.0..=1.0).contains(&raw.intensity) {
        return None;
    }
    let kind: FeelingKind = raw.kind.trim().parse().ok()?;
    let sign = kind.expected_valence_sign();
    if sign > 0 && raw.valence <= 0.0 {
        return None;
    }
    if sign < 0 && raw.valence >= 0.0 {
        return None;
    }
    let summary = truncate(raw.summary.trim(), MAX_SUMMARY_CHARS);
    if summary.is_empty() {
        return None;
    }
    let scope = match raw.scope.trim() {
        "group" | "conversation" => QuietScopeKind::Group,
        "person" | "self" | "" => QuietScopeKind::Person,
        _ => return None,
    };
    Some(ExtractedFeeling {
        kind,
        scope,
        valence: raw.valence.clamp(-1.0, 1.0),
        intensity: raw.intensity.clamp(0.0, 1.0),
        summary,
        confidence: raw.confidence.clamp(0.0, 1.0),
    })
}

/// Extra JSON field the shared post-turn judge fills beside promises and
/// open threads. Same 8s call; output cap is 480 when threads or feelings
/// are enabled.
#[must_use]
pub(crate) fn judge_schema_hint() -> &'static str {
    "feelings: her lasting feeling toward this person or this group's atmosphere from this turn only. \
     Empty array if nothing lasting changed. Do not invent from a single joke.\n\
     {\"feelings\":[{\"kind\":\"warmth|hurt|annoyance|awkwardness|missing\",\"scope\":\"person|group\",\
     \"valence\":0.0,\"intensity\":0.0,\"summary\":\"\",\"confidence\":0.0}]}\n\
     - kind: warmth after a kind exchange; hurt / annoyance after being scolded or pushed away; \
     awkwardness after being told off; missing when they have been away and she would want them back.\n\
     - valence -1..1 and must match the kind (warmth > 0; hurt/annoyance/awkwardness < 0; missing any).\n\
     - intensity 0..1 how strong it is now. summary: short third-person reason, not a user-facing line.\n\
     - scope person = this speaker; group = this group's atmosphere. Never global.\n\
     - confidence 0..1. Below 0.6 the host ignores the item.\n"
}

pub(crate) fn scale_params() -> FeelingScaleParams {
    crate::config::get().feeling().scale_params()
}

pub(crate) fn feelings_for(
    person_id: Option<yunxi_core::PersonId>,
    conversation_id: Option<yunxi_core::ConversationId>,
) -> Vec<FeelingBrief> {
    quiet_commitment::feelings_for(person_id, conversation_id, &scale_params())
}

pub(crate) fn feelings_for_qq(user_id: i64, group_id: i64) -> Vec<FeelingBrief> {
    quiet_commitment::feelings_for_qq(user_id, group_id, &scale_params())
}

#[must_use]
pub(crate) fn speak_scale_for_qq(user_id: i64, group_id: i64) -> (f32, String) {
    let params = scale_params();
    let feelings = feelings_for_qq(user_id, group_id);
    let scale = feeling_speak_scale(&feelings, &params);
    (scale, feeling_scale_reason(&feelings, scale))
}

#[must_use]
pub(crate) fn proactive_scale_for_qq(user_id: Option<i64>, group_id: Option<i64>) -> (f32, String) {
    let params = scale_params();
    let feelings = match (user_id, group_id) {
        (Some(user), Some(group)) => feelings_for_qq(user, group),
        (Some(user), None) => feelings_for_qq(user, 0),
        (None, Some(group)) => feelings_for_qq(0, group),
        (None, None) => Vec::new(),
    };
    let scale = feeling_proactive_scale(&feelings, &params);
    (scale, feeling_scale_reason(&feelings, scale))
}

/// Multiplier for proactive eligibility. Night hours can only prevent a raise,
/// never reopen a blocked gate. Caller still enforces quiet / cooldown / limit.
#[must_use]
pub(crate) fn proactive_multiplier(
    user_id: Option<i64>,
    group_id: Option<i64>,
    night: bool,
) -> f32 {
    let (scale, reason) = proactive_scale_for_qq(user_id, group_id);
    let effective = if night { scale.min(1.0) } else { scale };
    if (effective - 1.0).abs() > 1e-4 {
        kovi::log::debug!("Yunxi feeling proactive {reason} night={night} scale={effective:.2}");
    }
    effective
}

#[must_use]
pub(crate) fn combine_with_tension_cooling(
    tension_cooling: f32,
    user_id: i64,
    group_id: i64,
) -> f32 {
    let (feeling, reason) = speak_scale_for_qq(user_id, group_id);
    let combined = combine_interjection_scales(tension_cooling, feeling);
    if (feeling - 1.0).abs() > 1e-4 {
        kovi::log::debug!(
            "Yunxi feeling interjection {reason} tension_cooling={tension_cooling:.2} combined={combined:.2}"
        );
    }
    combined
}

fn truncate(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_utterances_are_not_feelings() {
        assert!(parse_feelings(Vec::new(), 0.6).is_empty());
        let raw = RawExtractedFeeling {
            kind: "我讨厌你".to_owned(),
            scope: "person".to_owned(),
            valence: -0.8,
            intensity: 0.7,
            summary: "被骂了".to_owned(),
            confidence: 0.9,
        };
        assert!(
            parse_feelings(vec![raw], 0.6).is_empty(),
            "kind must be a closed enum, not the source line"
        );
    }

    #[test]
    fn model_json_keeps_a_confident_hurt_and_drops_low_confidence() {
        let parsed = parse_feelings(
            vec![
                RawExtractedFeeling {
                    kind: "hurt".to_owned(),
                    scope: "person".to_owned(),
                    valence: -0.7,
                    intensity: 0.6,
                    summary: "被当众说别插嘴".to_owned(),
                    confidence: 0.88,
                },
                RawExtractedFeeling {
                    kind: "warmth".to_owned(),
                    scope: "person".to_owned(),
                    valence: 0.5,
                    intensity: 0.4,
                    summary: "x".to_owned(),
                    confidence: 0.2,
                },
            ],
            0.6,
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].kind, FeelingKind::Hurt);
        assert_eq!(parsed[0].summary, "被当众说别插嘴");
    }

    #[test]
    fn valence_must_match_the_kind() {
        assert!(
            parse_feelings(
                vec![RawExtractedFeeling {
                    kind: "warmth".to_owned(),
                    scope: "person".to_owned(),
                    valence: -0.4,
                    intensity: 0.5,
                    summary: "不对".to_owned(),
                    confidence: 0.9,
                }],
                0.6,
            )
            .is_empty()
        );
        assert!(
            parse_feelings(
                vec![RawExtractedFeeling {
                    kind: "hurt".to_owned(),
                    scope: "person".to_owned(),
                    valence: 0.4,
                    intensity: 0.5,
                    summary: "不对".to_owned(),
                    confidence: 0.9,
                }],
                0.6,
            )
            .is_empty()
        );
    }

    #[test]
    fn hard_gates_stay_closed_even_when_warmth_or_missing_is_high() {
        assert!(feeling_hard_gates_block(true, false, false, false));
        assert_eq!(
            modulate_gated_percent(80.0, 1.12, true, false, false, false),
            0.0
        );
        assert_eq!(
            modulate_gated_percent(80.0, 1.12, false, true, false, false),
            0.0
        );
        assert_eq!(
            modulate_gated_percent(80.0, 1.12, false, false, true, false),
            0.0
        );
        assert_eq!(
            modulate_gated_percent(80.0, 1.12, false, false, false, true),
            0.0
        );
        assert!(modulate_gated_percent(80.0, 1.12, false, false, false, false) > 80.0);
        assert!(feelings_for(None, None).is_empty());
    }
}
