use crate::{ConversationId, PersonId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const SCHEMA_VERSION: u16 = 1;
pub(crate) const MAX_LABEL_BYTES: usize = 128;
pub(crate) const MAX_LABEL_CHARS: usize = 64;
pub(crate) const MAX_MIND_TEXT_BYTES: usize = 2 * 1_024;
pub(crate) const MAX_MIND_TEXT_CHARS: usize = 1_024;
pub(crate) const MAX_SUMMARY_BYTES: usize = 8 * 1_024;
pub(crate) const MAX_SUMMARY_CHARS: usize = 4_096;
pub(crate) const MAX_EVIDENCE_REFS: usize = 16;
pub(crate) const MAX_RELATED_IDS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MindInfluenceMode {
    #[default]
    Disabled,
    Shadow,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MindScope {
    Global,
    Person { person_id: PersonId },
    Conversation { conversation_id: ConversationId },
}

impl MindScope {
    #[must_use]
    pub const fn person_id(self) -> Option<PersonId> {
        match self {
            Self::Person { person_id } => Some(person_id),
            Self::Global | Self::Conversation { .. } => None,
        }
    }

    #[must_use]
    pub const fn conversation_id(self) -> Option<ConversationId> {
        match self {
            Self::Conversation { conversation_id } => Some(conversation_id),
            Self::Global | Self::Person { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MindSource {
    Seed,
    Experience,
    Conversation,
    ToolResult,
    Reflection,
    Inference,
    Admin,
}

impl MindSource {
    /// 每一种来源。
    ///
    /// 需要**穷举**的地方（记忆表的 CHECK 白名单、迁移）都从这里取，而不是各写一份
    /// 字符串表：抄漏一份的后果是"第一次写入被拒"，而编译与测试都不会报错。
    /// `MemoryKind::ALL` 那边写着同一条理由。
    pub const ALL: [Self; 7] = [
        Self::Seed,
        Self::Experience,
        Self::Conversation,
        Self::ToolResult,
        Self::Reflection,
        Self::Inference,
        Self::Admin,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Seed => "seed",
            Self::Experience => "experience",
            Self::Conversation => "conversation",
            Self::ToolResult => "tool_result",
            Self::Reflection => "reflection",
            Self::Inference => "inference",
            Self::Admin => "admin",
        }
    }
}

impl std::str::FromStr for MindSource {
    type Err = MindValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|source| source.as_str() == value)
            .ok_or(MindValidationError::InvalidProposal {
                reason: "unknown mind source",
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MindReasonTag {
    RelatedOpenLoop,
    ActiveInterest,
    BeliefConflict,
    CuriosityTriggered,
    AgendaResume,
    RelationContext,
    LowSocialValue,
    StaleEvent,
    ExplicitCorrection,
    ReflectionConsolidation,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MindValidationError {
    #[error("{field} must not be empty")]
    EmptyText { field: &'static str },
    #[error("{field} is {length} bytes, above maximum {maximum}")]
    TextTooLong {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("{field} is {length} characters, above maximum {maximum}")]
    TextTooManyCharacters {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("{field} must not contain NUL")]
    TextContainsNul { field: &'static str },
    #[error("{field} contains a non-finite value")]
    NonFinite { field: &'static str },
    #[error("{field} is outside [{minimum}, {maximum}]")]
    OutOfRange {
        field: &'static str,
        minimum: i8,
        maximum: i8,
    },
    #[error("{field} contains too many items: {length}, maximum {maximum}")]
    TooManyItems {
        field: &'static str,
        length: usize,
        maximum: usize,
    },
    #[error("invalid state transition from {from} to {to}")]
    InvalidTransition {
        from: &'static str,
        to: &'static str,
    },
    #[error("timestamps are inconsistent: {reason}")]
    InvalidTimestamp { reason: &'static str },
    #[error("scope is invalid: {reason}")]
    InvalidScope { reason: &'static str },
    #[error("version must be non-zero")]
    ZeroVersion,
    #[error("duplicate item: {field}")]
    Duplicate { field: &'static str },
    #[error("sensitive person inference is not allowed")]
    SensitivePersonInference,
    #[error("proposal is invalid: {reason}")]
    InvalidProposal { reason: &'static str },
}

pub(crate) fn validate_text(
    value: impl Into<String>,
    field: &'static str,
    max_bytes: usize,
    max_chars: usize,
) -> Result<String, MindValidationError> {
    let value = value.into();
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(MindValidationError::EmptyText { field });
    }
    if value.contains('\0') {
        return Err(MindValidationError::TextContainsNul { field });
    }
    if value.len() > max_bytes {
        return Err(MindValidationError::TextTooLong {
            field,
            length: value.len(),
            maximum: max_bytes,
        });
    }
    let chars = value.chars().count();
    if chars > max_chars {
        return Err(MindValidationError::TextTooManyCharacters {
            field,
            length: chars,
            maximum: max_chars,
        });
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_label(
    value: impl Into<String>,
    field: &'static str,
) -> Result<String, MindValidationError> {
    validate_text(value, field, MAX_LABEL_BYTES, MAX_LABEL_CHARS)
}

pub(crate) fn validate_mind_text(
    value: impl Into<String>,
    field: &'static str,
) -> Result<String, MindValidationError> {
    validate_text(value, field, MAX_MIND_TEXT_BYTES, MAX_MIND_TEXT_CHARS)
}

pub(crate) fn validate_summary(
    value: impl Into<String>,
    field: &'static str,
) -> Result<String, MindValidationError> {
    validate_text(value, field, MAX_SUMMARY_BYTES, MAX_SUMMARY_CHARS)
}

pub(crate) fn validate_unit(value: f32, field: &'static str) -> Result<f32, MindValidationError> {
    validate_range(value, 0.0, 1.0, field)
}

pub(crate) fn validate_signed_unit(
    value: f32,
    field: &'static str,
) -> Result<f32, MindValidationError> {
    validate_range(value, -1.0, 1.0, field)
}

fn validate_range(
    value: f32,
    minimum: f32,
    maximum: f32,
    field: &'static str,
) -> Result<f32, MindValidationError> {
    if !value.is_finite() {
        return Err(MindValidationError::NonFinite { field });
    }
    if !(minimum..=maximum).contains(&value) {
        return Err(MindValidationError::OutOfRange {
            field,
            minimum: minimum as i8,
            maximum: maximum as i8,
        });
    }
    Ok(value)
}

/// 命题的归一化键：去多余空白 + 转小写。
///
/// 外面对照已有 belief 时必须用**同一个**函数算键，自己写一套迟早会漂移
/// （少一个空格就认不出是同一条看法），所以它是公开 API 的一部分。
pub fn normalized_key(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Hard safety filter: digit/account shapes that look like a phone number or ID.
/// Meaning (politics, religion, medical labels) is not inferred here.
pub fn contains_structural_account_id(value: &str) -> bool {
    let mut digit_run = 0_usize;
    for character in value.chars() {
        if character.is_ascii_digit() {
            digit_run += 1;
            if digit_run >= 11 {
                return true;
            }
        } else if matches!(character, 'X' | 'x') && digit_run >= 17 {
            return true;
        } else {
            digit_run = 0;
        }
    }
    false
}

pub(crate) fn looks_sensitive(value: &str) -> bool {
    contains_structural_account_id(value)
}
