//! 交互信号：宿主那一次语义理解的结果。
//!
//! v2 的认知状态层聚合里，情绪与关系是被**改动**的那两个格子；这个模块是改动它们的
//! 一双手：宿主已经理解出来的语义证据（谁对谁、什么语气、有没有在答她的话）在这里折成
//! 情绪与关系上的有界变化。结构化信号（长短、标点、私聊还是群聊）走另一条路，见
//! `executive::plan::structural_message_signals`。

use crate::identity::ConversationKind;
use crate::identity::PersonId;
use crate::perception::event::MessageReceivedEvent;
use crate::state::affect::{AffectInfluence, AffectState, AffectTransition};
use crate::state::relation::{RelationState, blend_bounded};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Optional semantic evidence supplied by a host that already performed
/// message understanding. The values are fixed-size and platform-neutral;
/// Core never calls another model to populate them.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InteractionCues {
    /// User sentiment valence in `[-1, 1]`.
    pub sentiment_valence: f32,
    /// User sentiment activation in `[-1, 1]`.
    pub sentiment_arousal: f32,
    /// Confidence for the sentiment fields in `[0, 1]`.
    pub sentiment_confidence: f32,
    /// Strength of explicit gratitude directed at the agent in `[0, 1]`.
    pub gratitude_strength: f32,
}

impl Default for InteractionCues {
    fn default() -> Self {
        Self {
            sentiment_valence: 0.0,
            sentiment_arousal: 0.0,
            sentiment_confidence: 0.0,
            gratitude_strength: 0.0,
        }
    }
}

impl InteractionCues {
    pub fn validate(self) -> Result<(), InteractionCueValidationError> {
        for (field, value) in [
            ("sentiment_valence", self.sentiment_valence),
            ("sentiment_arousal", self.sentiment_arousal),
            ("sentiment_confidence", self.sentiment_confidence),
            ("gratitude_strength", self.gratitude_strength),
        ] {
            if !value.is_finite() {
                return Err(InteractionCueValidationError::NonFinite { field });
            }
        }
        for (field, value) in [
            ("sentiment_valence", self.sentiment_valence),
            ("sentiment_arousal", self.sentiment_arousal),
        ] {
            if !(-1.0..=1.0).contains(&value) {
                return Err(InteractionCueValidationError::OutOfRange { field });
            }
        }
        for (field, value) in [
            ("sentiment_confidence", self.sentiment_confidence),
            ("gratitude_strength", self.gratitude_strength),
        ] {
            if !(0.0..=1.0).contains(&value) {
                return Err(InteractionCueValidationError::OutOfRange { field });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InteractionCueValidationError {
    #[error("interaction cue `{field}` must be finite")]
    NonFinite { field: &'static str },
    #[error("interaction cue `{field}` is outside its supported range")]
    OutOfRange { field: &'static str },
}

/// A deterministic, platform-neutral state transition for one attended
/// message. These are deliberately slow contextual signals, not sentiment
/// analysis: richer semantic cues can be added by a host without making Core
/// invoke another model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InteractionStateEvolution {
    pub affect: AffectState,
    pub relation: RelationState,
}

/// Evolve the sender-scoped affect and relation state from the message's own
/// structural signals. The transition scans at most a bounded prefix of the
/// message and never accepts a relation belonging to another person.
///
/// This is the structural half of a turn; the semantic half is
/// [`apply_interaction_cues`]. Core applies structure on receipt, before reply
/// gates; a host supplies cues without precomputing the resulting state.
#[must_use]
pub fn evolve_interaction_state(
    message: &MessageReceivedEvent,
    relation: Option<RelationState>,
    affect: AffectState,
) -> InteractionStateEvolution {
    evolve_interaction_state_inner(message, relation, affect)
}

/// Apply semantic evidence after the structural message event has already
/// been observed. This lets a host project the result of an existing
/// understanding pass without counting the same interaction twice.
pub fn apply_interaction_cues(
    person_id: PersonId,
    relation: Option<RelationState>,
    affect: AffectState,
    cues: InteractionCues,
) -> Result<InteractionStateEvolution, InteractionCueValidationError> {
    cues.validate()?;
    let relation = relation
        .filter(|state| state.person_id == person_id && state.validate().is_ok())
        .unwrap_or_else(|| RelationState::new(person_id));
    let affect = AffectTransition::default().evolve(affect, &[AffectInfluence::Cues(cues)]);

    // **这条通道只改情绪，不改关系。** `affect` 是小时级的当下状态，由这一轮
    // 语义理解直接写；而 `relation` 的五个维度各自只有一个写者，由两条
    // 通道负责（见 `relation_evidence_nudge`）：
    //
    // - `familiarity` / `comfort`：Core 收到消息时的结构演化（本文件的
    //   `evolve_interaction_state_inner`）。
    // - `tension` / `affinity` / `trust`：相处证据的 delta 通道。
    //
    // 为什么把关系挡在这条通道之外：历史上的回合收尾写回使用**回合开始时的快照**，
    // 它同时携带 tension，于是在回合进行中到账的相处证据会被旧快照覆盖
    // （2026-09-14 实测：证据写 0.0256、回合收尾写回 0）。同一个坑对 affinity /
    // trust 一样成立，所以三者一起交给 delta 通道，整行回写不再写它们。
    //
    // 善意因此仍然会让关系变好：`gratitude_strength` 由宿主折算成一条正向
    // evidence 送进 delta 通道（`relation_evidence_nudge`），字段本身留在
    // `InteractionCues` 里没有变，只是换了落库的那条路。

    Ok(InteractionStateEvolution { affect, relation })
}

/// Structural evolution only: it reads the message's own deterministic shape
/// (conversation kind, whether it answers her, length, punctuation) and never
/// the semantic cues. Cue-driven affect lives in [`apply_interaction_cues`],
/// which Core applies once per understanding pass.
fn evolve_interaction_state_inner(
    message: &MessageReceivedEvent,
    relation: Option<RelationState>,
    affect: AffectState,
) -> InteractionStateEvolution {
    let mut relation = relation
        .filter(|state| state.person_id == message.sender && state.validate().is_ok())
        .unwrap_or_else(|| RelationState::new(message.sender));

    let base_familiarity = match message.conversation_kind {
        ConversationKind::Direct => 0.012,
        ConversationKind::Group => 0.005,
        ConversationKind::System => 0.0,
    };
    let familiarity_rate = base_familiarity
        + if message.replies_to_agent { 0.004 } else { 0.0 }
        + if message.addressed_to_agent {
            0.002
        } else {
            0.0
        }
        + if message.explicit_request { 0.002 } else { 0.0 };
    relation.familiarity =
        (relation.familiarity + familiarity_rate * (1.0 - relation.familiarity)).clamp(-1.0, 1.0);

    let comfort_target = if message.stop_requested {
        -0.3
    } else if message.replies_to_agent {
        0.22
    } else if message.conversation_kind == ConversationKind::Direct {
        0.12
    } else if message.addressed_to_agent {
        0.05
    } else {
        relation.comfort
    };
    relation.comfort = blend_bounded(
        relation.comfort,
        comfort_target,
        if message.stop_requested { 0.08 } else { 0.025 },
        -1.0,
        1.0,
    );
    // 结构演化只碰 familiarity（这次互动本身让她更熟悉对方）与 comfort（这次互动
    // 的相处口径）。tension / affinity / trust 由证据 delta 通道独占：结构快照
    // 一旦也写这三列，就会覆盖掉读取之后到账的证据。

    // 没有语义 cues 时，情绪只被结构信号往基线拉。语义那部分由
    // `apply_interaction_cues` 在同一次理解里补上，两边各写一次，不重复计入。
    let affect = AffectTransition::default().evolve(affect, &[AffectInfluence::Message(message)]);

    InteractionStateEvolution { affect, relation }
}
