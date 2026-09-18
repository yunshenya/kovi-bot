//! 编码判定：这一轮经历值不值得变成长期记忆。
//!
//! v2 记忆链的第二格（`memory_trace → encoding → …`）。它**不写库**——记忆的写入仍走
//! 宿主那条 `remember` 通道——但"记不记、记多重"从模型手里拿了回来：算出来的
//! [`EncodingStrength`] 进 `PlannerInput.encoding`，`None` 就是"这次不值得记"。
//!
//! 这一格住在记忆层是因为它答的是记忆的问题：新颖度不是"重不重要"，而是"这件事有没有
//! 给她新信息"——她已经等了很久、这话正好接上、或者刚刚原样说过一遍，三种都说明它不新。

use crate::expression::ExpressionAssessment;
use crate::memory::EncodingEvidence;
use crate::perception::attention::AttentionResult;
use crate::{OpenLoopActivation, PlannerInput, WorldEvent, WorldEventKind};

const MAX_REPEATS_FOR_ENCODING: usize = 3;

/// Core 对这一轮经历的编码判定：**这件事值不值得变成长期记忆。**
///
/// 它不写库——记忆的写入仍然走宿主那条 `remember` 通道——但"记不记、记多重"
/// 从模型手里拿了回来：`PlannerInput.encoding` 里那个数字是这里算的，
/// `None` 就是"这次不值得记"。
pub(crate) fn encoding_evidence(
    event: &WorldEvent,
    attention: AttentionResult,
    input: &PlannerInput,
    assessment: &ExpressionAssessment,
    prediction_error: f32,
) -> EncodingEvidence {
    let repetition = repeated_in_conversation(input, event);
    let repeat_signal = (repetition as f32 / MAX_REPEATS_FOR_ENCODING as f32).clamp(0.0, 1.0);
    let activation = input
        .activated_open_loops
        .first()
        .map_or(0.0, OpenLoopActivation::activation);
    let relation = input.relation;
    EncodingEvidence {
        attention: f32::from(attention.salience) / 100.0,
        // 她已经等了很久、这话正好接上，或者刚刚原样说过一遍——三种都
        // 说明它不新。新颖度不是"重不重要"，是"这件事有没有给她新信息"。
        novelty: (1.0 - activation.max(repeat_signal)).clamp(0.0, 1.0),
        emotional_intensity: (input.affect.valence.abs() * 0.6
            + input.affect.arousal.max(0.0) * 0.4)
            .clamp(0.0, 1.0),
        relevance: assessment.impulse().drive().relevance,
        prediction_error,
        // 关系重要性取绝对值与张力：**让她难受的人同样值得记住**，
        // 只按"好关系"算会让她忘掉每一次冲突。
        relationship_weight: relation.map_or(0.0, |state| {
            ((state.familiarity.max(0.0) + state.affinity.abs() + state.tension.clamp(0.0, 1.0))
                / 3.0)
                .clamp(0.0, 1.0)
        }),
        repetition,
    }
}

/// 这一轮的话在这个会话里最近原样出现过几次。
///
/// 重复是**她自己的**工作状态里已经有的信号（有界的历史窗口），不需要再查一次库。
fn repeated_in_conversation(input: &PlannerInput, event: &WorldEvent) -> u32 {
    let Some(message) = (match event.kind() {
        WorldEventKind::MessageReceived(message) => Some(message),
        _ => None,
    }) else {
        return 0;
    };
    let Some(conversation) = input.state.conversation.as_ref() else {
        return 0;
    };
    let text = message.content.as_text().trim();
    if text.is_empty() {
        return 0;
    }
    u32::try_from(
        conversation
            .recent_events
            .iter()
            .filter(|compact| compact.event_type == crate::EventType::MessageReceived)
            .filter(|compact| {
                compact
                    .text
                    .as_deref()
                    .is_some_and(|line| line.trim() == text)
            })
            .count(),
    )
    .unwrap_or(u32::MAX)
}
