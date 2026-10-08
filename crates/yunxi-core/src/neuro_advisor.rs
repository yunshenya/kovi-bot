//! Neural turn decision advisor trait.
//!
//! Provides ML-based speak/silent advice to complement or override rule-based
//! turn classification. Injected as `Option<Arc<dyn TurnDecisionAdvisor>>`
//! into Core runtime, allowing pure-rule operation when None.
//!
//! Core consults the advisor **after** the rule speak/silent decision is known
//! from the plan and **before** speak intents are dispatched, so a neuro
//! `silent` actually suppresses the reply and a neuro `speak` allows the
//! already-planned one. Features on the preliminary replay are decision-time
//! only: event type, salience, attention, priority, scope, pre-decision state
//! delta, and the event's own hour. Post-decision outcomes (`action_results`,
//! `delivered`, `recall_hits`) are not inputs.

use crate::CognitiveIntent;
use crate::executive::plan::DecisionPlan;
use crate::replay::{ReplayAction, TurnReplay};

/// Advice from a neural turn decision model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnAdvice {
    /// Probability that this turn should speak (0.0 = definitely silent, 1.0 = definitely speak)
    pub speak_probability: f32,
    /// Whether the advisor recommends speaking (speak_probability >= threshold)
    pub should_speak: bool,
}

/// Recorded source of the speak/silent decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NeuroDecisionRecord {
    pub source: NeuroDecisionSource,
    pub reason: NeuroDecisionReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NeuroDecisionSource {
    Rules,
    Neuro,
}

impl NeuroDecisionSource {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Rules => "rules",
            Self::Neuro => "neuro",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NeuroDecisionReason {
    NoAdvisor,
    AdvisorUnavailable,
    NonSpeakSilentAction,
    AdvisorOverrodeSpeak,
    AdvisorConfirmedSpeak,
    AdvisorConfirmedSilent,
    AdvisorSpokeWithoutGeneration,
    QuietCommitment,
}

impl NeuroDecisionReason {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NoAdvisor => "no_advisor",
            Self::AdvisorUnavailable => "advisor_unavailable",
            Self::NonSpeakSilentAction => "non_speak_silent_action",
            Self::AdvisorOverrodeSpeak => "advisor_overrode_speak",
            Self::AdvisorConfirmedSpeak => "advisor_confirmed_speak",
            Self::AdvisorConfirmedSilent => "advisor_confirmed_silent",
            Self::AdvisorSpokeWithoutGeneration => "advisor_spoke_without_generation",
            Self::QuietCommitment => crate::quiet_speak::QUIET_COMMITMENT_REASON,
        }
    }
}

/// Neural turn decision advisor.
///
/// Implementations wrap lightweight ML models (e.g. CPU-local MLPs) that predict
/// speak/silent from **pre-decision** turn features. Core calls this after the
/// rule decision is known from the plan and before action generation/execution.
/// `None` (killswitch, missing model, circuit breaker, extraction error) falls
/// back to the rule decision.
pub trait TurnDecisionAdvisor: Send + Sync {
    /// Advise whether this turn should speak based on its replay features.
    ///
    /// Returns None if the advisor cannot provide advice (model not loaded,
    /// circuit breaker tripped, feature extraction failed, etc.). Core uses
    /// the rule-based decision when None.
    ///
    /// The replay must contain only features known at decision time:
    /// event type, salience, attention, priority, scope, pre-decision state
    /// delta lines, and the event hour. `action_results` / `delivered` on the
    /// struct are leftover bookkeeping and must not be read as inputs.
    fn advise(&self, replay: &TurnReplay) -> Option<TurnAdvice>;
}

/// Rule speak/silent/act/initiative label implied by the **plan**, not by
/// executed action results.
#[must_use]
pub(crate) fn rule_replay_action_from_plan(plan: &DecisionPlan) -> ReplayAction {
    let mut has_initiative = false;
    let mut has_speak = false;
    let mut has_act = false;
    for intent in &plan.intents {
        match intent {
            CognitiveIntent::Speak {
                is_turn_output: false,
                ..
            } => has_initiative = true,
            CognitiveIntent::Speak {
                is_turn_output: true,
                ..
            } => has_speak = true,
            CognitiveIntent::Act { .. } => has_act = true,
            CognitiveIntent::Noop => {}
        }
    }
    if has_initiative {
        ReplayAction::Initiative
    } else if has_speak {
        ReplayAction::Speak
    } else if has_act {
        ReplayAction::Act
    } else {
        ReplayAction::Silent
    }
}

/// Drop turn-output speak intents so a neuro `silent` actually suppresses the reply.
#[must_use]
pub(crate) fn suppress_turn_output_speak(mut plan: DecisionPlan) -> DecisionPlan {
    plan.intents.retain(|intent| {
        !matches!(
            intent,
            CognitiveIntent::Speak {
                is_turn_output: true,
                ..
            }
        )
    });
    if !plan
        .intents
        .iter()
        .any(|intent| !matches!(intent, CognitiveIntent::Noop))
    {
        plan.disposition = crate::DecisionDisposition::Silent;
    }
    plan
}

/// Consult the advisor for a Speak/Silent rule decision.
///
/// Initiative and Act are not in this gate. A neuro `speak` cannot invent a
/// reply when the plan has none (no template text).
#[must_use]
pub(crate) fn consult_speak_gate(
    advisor: Option<&dyn TurnDecisionAdvisor>,
    preliminary: &TurnReplay,
    rule_chosen: ReplayAction,
) -> (bool, NeuroDecisionRecord) {
    if !matches!(rule_chosen, ReplayAction::Speak | ReplayAction::Silent) {
        return (
            false,
            NeuroDecisionRecord {
                source: NeuroDecisionSource::Rules,
                reason: NeuroDecisionReason::NonSpeakSilentAction,
            },
        );
    }
    let Some(advisor) = advisor else {
        return (
            false,
            NeuroDecisionRecord {
                source: NeuroDecisionSource::Rules,
                reason: NeuroDecisionReason::NoAdvisor,
            },
        );
    };
    match advisor.advise(preliminary) {
        Some(advice) => {
            if rule_chosen == ReplayAction::Speak && !advice.should_speak {
                tracing::debug!(
                    speak_probability = advice.speak_probability,
                    "Neuro advisor suppressed a planned reply"
                );
                (
                    true,
                    NeuroDecisionRecord {
                        source: NeuroDecisionSource::Neuro,
                        reason: NeuroDecisionReason::AdvisorOverrodeSpeak,
                    },
                )
            } else if rule_chosen == ReplayAction::Silent && advice.should_speak {
                tracing::debug!(
                    speak_probability = advice.speak_probability,
                    "Neuro advisor recommended speak without a planned reply; not inventing text"
                );
                (
                    false,
                    NeuroDecisionRecord {
                        source: NeuroDecisionSource::Rules,
                        reason: NeuroDecisionReason::AdvisorSpokeWithoutGeneration,
                    },
                )
            } else {
                tracing::debug!(
                    rule_decision = rule_chosen.as_str(),
                    speak_probability = advice.speak_probability,
                    "Neuro advisor confirmed rule-based decision"
                );
                let reason = if rule_chosen == ReplayAction::Speak {
                    NeuroDecisionReason::AdvisorConfirmedSpeak
                } else {
                    NeuroDecisionReason::AdvisorConfirmedSilent
                };
                (
                    false,
                    NeuroDecisionRecord {
                        source: NeuroDecisionSource::Neuro,
                        reason,
                    },
                )
            }
        }
        None => {
            tracing::debug!(
                rule_decision = rule_chosen.as_str(),
                "Neuro advisor unavailable, using rule-based decision"
            );
            (
                false,
                NeuroDecisionRecord {
                    source: NeuroDecisionSource::Rules,
                    reason: NeuroDecisionReason::AdvisorUnavailable,
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{DETERMINISTIC_PROPENSITY, REPLAY_POLICY_VERSION};

    struct StubAdvisor {
        should_speak: bool,
    }
    impl TurnDecisionAdvisor for StubAdvisor {
        fn advise(&self, _replay: &TurnReplay) -> Option<TurnAdvice> {
            Some(TurnAdvice {
                speak_probability: if self.should_speak { 0.9 } else { 0.1 },
                should_speak: self.should_speak,
            })
        }
    }

    struct UnavailableAdvisor;
    impl TurnDecisionAdvisor for UnavailableAdvisor {
        fn advise(&self, _replay: &TurnReplay) -> Option<TurnAdvice> {
            None
        }
    }

    fn replay() -> TurnReplay {
        TurnReplay {
            policy_version: REPLAY_POLICY_VERSION.to_owned(),
            propensity: DETERMINISTIC_PROPENSITY,
            action_set: vec!["speak".to_owned()],
            chosen_action: "speak".to_owned(),
            event_type: "message_received".to_owned(),
            scope_kind: "conversation".to_owned(),
            priority: "normal".to_owned(),
            attention: "attend".to_owned(),
            attention_reason: "addressed_to_agent".to_owned(),
            salience: 70,
            state_delta: String::new(),
            delivered: false,
            action_results: 0,
            expression_disposition: None,
            decision_source: None,
            decision_reason: None,
            hour_of_day: Some(12),
            pre_decision: None,
        }
    }

    #[test]
    fn no_advisor_keeps_rules() {
        let (suppress, record) = consult_speak_gate(None, &replay(), ReplayAction::Speak);
        assert!(!suppress);
        assert_eq!(record.source, NeuroDecisionSource::Rules);
        assert_eq!(record.reason, NeuroDecisionReason::NoAdvisor);
    }

    #[test]
    fn unavailable_advisor_keeps_rules() {
        let (suppress, record) =
            consult_speak_gate(Some(&UnavailableAdvisor), &replay(), ReplayAction::Speak);
        assert!(!suppress);
        assert_eq!(record.source, NeuroDecisionSource::Rules);
        assert_eq!(record.reason, NeuroDecisionReason::AdvisorUnavailable);
    }

    #[test]
    fn neuro_silent_suppresses_planned_speak() {
        let (suppress, record) = consult_speak_gate(
            Some(&StubAdvisor {
                should_speak: false,
            }),
            &replay(),
            ReplayAction::Speak,
        );
        assert!(suppress);
        assert_eq!(record.source, NeuroDecisionSource::Neuro);
        assert_eq!(record.reason, NeuroDecisionReason::AdvisorOverrodeSpeak);
    }

    #[test]
    fn neuro_speak_does_not_invent_a_reply() {
        let (suppress, record) = consult_speak_gate(
            Some(&StubAdvisor { should_speak: true }),
            &replay(),
            ReplayAction::Silent,
        );
        assert!(!suppress);
        assert_eq!(record.source, NeuroDecisionSource::Rules);
        assert_eq!(
            record.reason,
            NeuroDecisionReason::AdvisorSpokeWithoutGeneration
        );
    }

    #[test]
    fn initiative_is_not_gated() {
        let (suppress, record) = consult_speak_gate(
            Some(&StubAdvisor {
                should_speak: false,
            }),
            &replay(),
            ReplayAction::Initiative,
        );
        assert!(!suppress);
        assert_eq!(record.reason, NeuroDecisionReason::NonSpeakSilentAction);
    }
}
