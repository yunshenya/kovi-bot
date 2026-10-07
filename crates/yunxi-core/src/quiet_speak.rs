//! Host-owned quiet commitment, consulted **after** planning and **before**
//! speak intents dispatch.
//!
//! A stop-replying request is not a relation-tone datapoint. Once the host has
//! stored a commitment, this gate is what actually drops the speak — including
//! Continue directives and initiative aimed at the same person.

use crate::PersonId;
use crate::action::intent::CognitiveIntent;
use crate::action::types::SpeakTarget;
use crate::executive::plan::{ConversationTurnDirective, DecisionPlan, StateUpdateProposal};
use crate::perception::event::WorldEvent;

/// Reason string written to `yunxi_turn_replays.decision_reason`.
pub const QUIET_COMMITMENT_REASON: &str = "quiet_commitment";

/// Host check for "this turn must not speak".
pub trait QuietSpeakGate: Send + Sync {
    fn consult(&self, event: &WorldEvent) -> QuietConsult;
}

/// What the quiet gate wants done to an already-planned turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuietConsult {
    /// Drop every speak intent and demote a Continue directive.
    pub suppress_turn: bool,
    /// Drop initiative aimed at these people, even when the turn itself may
    /// still reply to someone else.
    pub drop_people: Vec<PersonId>,
    /// Demote Continue even when one acknowledgement speak is still allowed.
    pub cancel_continue: bool,
}

impl QuietConsult {
    #[must_use]
    pub fn allow() -> Self {
        Self {
            suppress_turn: false,
            drop_people: Vec::new(),
            cancel_continue: false,
        }
    }

    #[must_use]
    pub fn suppress_turn() -> Self {
        Self {
            suppress_turn: true,
            drop_people: Vec::new(),
            cancel_continue: true,
        }
    }

    #[must_use]
    pub fn applies(&self) -> bool {
        self.suppress_turn || !self.drop_people.is_empty() || self.cancel_continue
    }
}

/// Apply a quiet consult to a plan: drop speak intents and Continue directives.
#[must_use]
pub(crate) fn apply_quiet_consult(plan: DecisionPlan, consult: &QuietConsult) -> DecisionPlan {
    if !consult.applies() {
        return plan;
    }
    let mut plan = if consult.suppress_turn {
        suppress_quiet_speak(plan)
    } else if !consult.drop_people.is_empty() {
        suppress_people_speak(plan, &consult.drop_people)
    } else {
        plan
    };
    if consult.cancel_continue {
        demote_continue(&mut plan);
    }
    plan
}

#[must_use]
pub(crate) fn suppress_quiet_speak(mut plan: DecisionPlan) -> DecisionPlan {
    plan.intents
        .retain(|intent| !matches!(intent, CognitiveIntent::Speak { .. }));
    demote_continue(&mut plan);
    silence_if_empty(&mut plan);
    plan
}

#[must_use]
fn suppress_people_speak(mut plan: DecisionPlan, people: &[PersonId]) -> DecisionPlan {
    plan.intents.retain(|intent| match intent {
        CognitiveIntent::Speak {
            target: SpeakTarget::Person(person),
            ..
        } => !people.contains(person),
        _ => true,
    });
    if !plan
        .intents
        .iter()
        .any(|intent| matches!(intent, CognitiveIntent::Speak { .. }))
    {
        demote_continue(&mut plan);
    }
    silence_if_empty(&mut plan);
    plan
}

fn demote_continue(plan: &mut DecisionPlan) {
    for update in &mut plan.state_updates {
        if let StateUpdateProposal::ConversationDirective { directive, .. } = update
            && *directive == ConversationTurnDirective::Continue
        {
            *directive = ConversationTurnDirective::Wait;
        }
    }
}

fn silence_if_empty(plan: &mut DecisionPlan) {
    if !plan
        .intents
        .iter()
        .any(|intent| !matches!(intent, CognitiveIntent::Noop))
    {
        plan.disposition = crate::DecisionDisposition::Silent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ConversationId, MessageContent, ProactiveMotive, SpeakMedium};

    #[test]
    fn suppress_turn_drops_reply_initiative_and_continue() {
        let conversation_id = ConversationId::new();
        let person_id = PersonId::new();
        let plan = DecisionPlan::new(crate::DecisionDisposition::Reply)
            .with_intent(CognitiveIntent::reply(
                conversation_id,
                MessageContent::text("好，那我不回你了。"),
            ))
            .with_intent(CognitiveIntent::proactive(
                person_id,
                MessageContent::text("在吗"),
                ProactiveMotive::CheckIn,
                SpeakMedium::Message,
            ))
            .with_state_update(StateUpdateProposal::ConversationDirective {
                conversation_id,
                directive: ConversationTurnDirective::Continue,
            });
        let silenced = apply_quiet_consult(plan, &QuietConsult::suppress_turn());
        assert!(
            silenced
                .intents
                .iter()
                .all(|intent| matches!(intent, CognitiveIntent::Noop))
                || silenced.intents.is_empty()
        );
        assert_eq!(silenced.disposition, crate::DecisionDisposition::Silent);
        assert!(silenced.state_updates.iter().any(|update| matches!(
            update,
            StateUpdateProposal::ConversationDirective {
                directive: ConversationTurnDirective::Wait,
                ..
            }
        )));
    }

    #[test]
    fn dropping_one_person_leaves_a_reply_to_someone_else() {
        let conversation_id = ConversationId::new();
        let quiet = PersonId::new();
        let plan = DecisionPlan::new(crate::DecisionDisposition::Reply)
            .with_intent(CognitiveIntent::reply(
                conversation_id,
                MessageContent::text("嗯"),
            ))
            .with_intent(CognitiveIntent::proactive(
                quiet,
                MessageContent::text("在吗"),
                ProactiveMotive::CheckIn,
                SpeakMedium::Message,
            ));
        let consult = QuietConsult {
            suppress_turn: false,
            drop_people: vec![quiet],
            cancel_continue: false,
        };
        let kept = apply_quiet_consult(plan, &consult);
        assert_eq!(kept.intents.len(), 1);
        assert!(matches!(
            kept.intents[0],
            CognitiveIntent::Speak {
                is_turn_output: true,
                ..
            }
        ));
        assert_eq!(kept.disposition, crate::DecisionDisposition::Reply);
    }
}
