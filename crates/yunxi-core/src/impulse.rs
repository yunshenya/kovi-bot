//! 冲动层：把驱动层算出来的六项折成"这一次有多想说"。
//!
//! v2 的驱动层有两格：`expression_drive`（六项来源）与 `impulse`（折出来的强度，
//! 以及它与决定合起来落在哪一种处置上）。第二格单独成一层，是因为它是**唯一**
//! 把"想说的理由"变成一个数的地方——判定读的是这个数，不是那六项。
//!
//! 风险不在这条链上：它是压住冲动的力，不是第七个理由。把它折进来，
//! "她为什么想说"与"她为什么没说"就再也分不开了。

use crate::expression_drive::{
    CognitiveParameters, ExpressionDrive, ExpressionInput, ExpressionWeights, urgency_of,
};
use serde::{Deserialize, Serialize};

/// 把一次判定折成冲动。
///
/// 顺序与搬家前逐字一致：先按权重折出强度，再算紧迫度，最后连同风险与人格影响
/// 一起装进 [`ExpressionImpulse`]。驱动层负责算那六项与风险，这里只负责折。
#[must_use]
pub(crate) fn impulse_of(
    input: &ExpressionInput<'_>,
    params: CognitiveParameters,
    drive: ExpressionDrive,
    social_risk: f32,
    attention_escalation: f32,
) -> ExpressionImpulse {
    let strength = drive.impulse(params.drive_weights);
    let urgency = urgency_of(input, params);

    ExpressionImpulse::new(
        drive,
        params.drive_weights,
        strength,
        social_risk,
        urgency,
        attention_escalation,
        if input.personality.is_some() {
            params.trait_influence
        } else {
            0.0
        },
    )
}

/// **四段链的第二段：她有多想说，以及这个"想说"是从哪来的。**
///
/// ```text
/// ExpressionDrive（六个理由，各自 0..=1）
///        ↓  按 ExpressionWeights 折
/// ExpressionImpulse（一个强度 + 压住它的风险 + 紧急度 + 被未结之事抬高多少）
///        ↓  Executive 评估
/// ExpressionDecision（Speak / Wait / Silence）
/// ```
///
/// 这一层只回答"她想不想说"，**不回答"该不该说"**——后者是 executive 与 decision
/// 的事。分成两层是因为它们会给出相反答案：一个社交电量满格、情绪高涨，但她根本
/// 没被搭理的场合，冲动可以很高而结论仍然是沉默。
///
/// 权重随冲动一起带着（[`Self::weights`]），所以"为什么是 0.42"永远能当场算出来：
/// 六个理由与那张折表都在手上，不必去别处找一句话解释。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExpressionImpulse {
    drive: ExpressionDrive,
    weights: ExpressionWeights,
    /// 六项按 [`Self::weights`] 折出来的强度，`0..=1`。
    strength: f32,
    social_risk: f32,
    urgency: f32,
    /// 未结之事把这一条观察抬到多扎眼（0 = 没有抬高）。
    attention_escalation: f32,
    /// 这一次判定里人格倾向实际起了多大作用（没有自模型时为 0）。
    personality_influence: f32,
}

impl ExpressionImpulse {
    #[must_use]
    const fn new(
        drive: ExpressionDrive,
        weights: ExpressionWeights,
        strength: f32,
        social_risk: f32,
        urgency: f32,
        attention_escalation: f32,
        personality_influence: f32,
    ) -> Self {
        Self {
            drive,
            weights,
            strength,
            social_risk,
            urgency,
            attention_escalation,
            personality_influence,
        }
    }

    #[must_use]
    pub const fn drive(&self) -> ExpressionDrive {
        self.drive
    }

    /// 折出这个强度用的那张权重表。
    #[must_use]
    pub const fn weights(&self) -> ExpressionWeights {
        self.weights
    }

    /// 冲动的强度（六个理由按 [`Self::weights`] 折出来的结果）。
    #[must_use]
    pub const fn strength(&self) -> f32 {
        self.strength
    }

    /// 压住她的那份风险。
    ///
    /// 它**不是**冲动的第七个理由：风险高不构成"想说"，只构成"不该说"。
    /// 把它并进 Drive 会让"她为什么想说"与"她为什么没说"混成一个数。
    #[must_use]
    pub const fn social_risk(&self) -> f32 {
        self.social_risk
    }

    #[must_use]
    pub const fn urgency(&self) -> f32 {
        self.urgency
    }

    #[must_use]
    pub const fn attention_escalation(&self) -> f32 {
        self.attention_escalation
    }

    /// 人格倾向对这次判定的影响（`0` = 她这次只是按当下状态反应）。
    #[must_use]
    pub const fn personality_influence(&self) -> f32 {
        self.personality_influence
    }

    /// 她到底有没有产生表达冲动。这是"想说"与"压根没想接"的分界。
    #[must_use]
    pub fn had_impulse(&self, params: CognitiveParameters) -> bool {
        self.strength >= params.expression_threshold
    }

    /// 想说是真的，但风险压过了它。这是"想说"与"应该说"的分界。
    #[must_use]
    pub fn is_suppressed(&self, params: CognitiveParameters) -> bool {
        self.social_risk >= self.strength + params.silence_risk_margin
    }
}

/// 冲动与决定合起来落在**四种组合**里的哪一种。
///
/// 前三种在外人看来都是"她没说话"，成因却完全不同：
///
/// - [`Self::NoImpulse`]：她压根没想接——省下的模型调用就是这一类的；
/// - [`Self::Silenced`]：她想说，但判断这一轮不该说；
/// - [`Self::Waited`]：她想说、也该说，但不是现在（会落成一件未结之事）；
/// - [`Self::Spoken`]：她想说，而且说了。
///
/// 压成一个布尔值，运维侧就再也答不出"她今天为什么这么安静"——而那正是这条链
/// 最常被问的问题。
///
/// 它是一份**投影**（由 [`ExpressionAssessment::disposition`] 当场从冲动与决定
/// 算出来），不是第二套决策：这里没有独立状态，也就没有第二个真相。名字不叫
/// `ExpressionOutcome` 是因为那个名字已经归 [`crate::executive::arbiter::ExpressionOutcome`]
/// ——"这条表达最后投出去了没有"，是下游的另一个问题。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpulseDisposition {
    NoImpulse,
    Silenced,
    Waited,
    Spoken,
}

impl ImpulseDisposition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoImpulse => "no_impulse",
            Self::Silenced => "impulse_silenced",
            Self::Waited => "impulse_waited",
            Self::Spoken => "impulse_spoken",
        }
    }

    /// 有没有产生过表达冲动。
    #[must_use]
    pub const fn has_impulse(self) -> bool {
        !matches!(self, Self::NoImpulse)
    }
}
