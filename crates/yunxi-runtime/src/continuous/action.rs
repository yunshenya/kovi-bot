// SPDX-License-Identifier: GPL-3.0-only
//! 双层动作模型与程序级硬约束分发器。
//!
//! - 一轮思考允许 **0–2 次内部认知动作**（查记忆、查资料、记/结内心便签）+ **最多 1 个外部动作**；
//! - 默认动作为 [`ExternalAction::Silent`]；
//! - 硬约束（代次围栏、紧急停止、特权 Grant、未点名插话上限、主动私聊连续未回复停线、
//!   防舞台说明/工具名泄漏、安静时段）全部在程序层强校验，绝不依赖提示词自觉。

use serde::{Deserialize, Serialize};
use yunxi_contracts::identity::{
    GenerationFence, GrantLedger, GrantScope, Principal, Space, SpaceId, SpaceKind,
};

use super::self_state::shanghai_minute_of_day;

pub const MAX_INTERNAL_ACTIONS_PER_THOUGHT: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InternalAction {
    RecallMemory {
        query: String,
    },
    SearchInfo {
        query: String,
    },
    JotNote {
        text: String,
        space_scoped: bool,
        ttl_ms: i64,
    },
    ResolveNote {
        note_id: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactKind {
    Sticker,
    Poke,
    Voice,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalAction {
    Say {
        space_id: SpaceId,
        text: String,
        reply_to: Option<String>,
    },
    React {
        space_id: SpaceId,
        kind: ReactKind,
        detail: String,
    },
    Wait {
        space_id: SpaceId,
        wait_ms: u64,
        reason: String,
    },
    DomainTool {
        tool: String,
        payload: String,
        required_grant: Option<GrantScope>,
    },
    Silent,
}

/// 一次思考产出的动作提案（允许先查后说，但外部动作最多一个）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThoughtProposal {
    pub internal: Vec<InternalAction>,
    pub external: ExternalAction,
}

impl Default for ThoughtProposal {
    fn default() -> Self {
        Self {
            internal: Vec::new(),
            external: ExternalAction::Silent,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardConstraintConfig {
    pub small_group_unaddressed_per_hour: u32,
    pub large_group_unaddressed_per_hour: u32,
    pub large_group_member_threshold: u32,
    pub max_unanswered_outreach: u32,
    pub max_group_reply_chars: usize,
}

impl Default for HardConstraintConfig {
    fn default() -> Self {
        Self {
            small_group_unaddressed_per_hour: 4,
            large_group_unaddressed_per_hour: 1,
            large_group_member_threshold: 50,
            max_unanswered_outreach: 3,
            max_group_reply_chars: 140,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchContext<'a> {
    pub generation: u64,
    pub halted: bool,
    pub space: &'a Space,
    pub actor: Option<&'a Principal>,
    pub is_direct_reflex: bool,
    pub is_proactive_outreach: bool,
    pub unaddressed_speaks_last_hour: u32,
    pub unanswered_outreach_streak: u32,
    pub now_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchRejection {
    StaleGeneration { attempted: u64, active: u64 },
    EmergencyHalted,
    MissingGrant(GrantScope),
    UnaddressedCapReached,
    UnansweredOutreachStopped,
    QuietHoursBlocked,
    LeakedStageDirectionOrTool,
    EmptySpeech,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchOutcome {
    pub accepted_internal: Vec<InternalAction>,
    pub dropped_internal_count: usize,
    pub accepted_external: ExternalAction,
    pub rejection: Option<DispatchRejection>,
}

pub struct HardConstraintDispatcher {
    pub cfg: HardConstraintConfig,
}

impl HardConstraintDispatcher {
    pub fn new(cfg: HardConstraintConfig) -> Self {
        Self { cfg }
    }

    pub fn validate(
        &self,
        proposal: ThoughtProposal,
        ctx: &DispatchContext<'_>,
        fence: &GenerationFence,
        grants: &GrantLedger,
    ) -> DispatchOutcome {
        // 1. WP-C 代次围栏：旧代次一律拒绝一切内部写入与外部动作。
        if let Err(err) = fence.verify_write(ctx.generation) {
            return DispatchOutcome {
                accepted_internal: Vec::new(),
                dropped_internal_count: proposal.internal.len(),
                accepted_external: ExternalAction::Silent,
                rejection: Some(DispatchRejection::StaleGeneration {
                    attempted: err.attempted,
                    active: err.active,
                }),
            };
        }

        // 2. 紧急停止反射：彻底禁止外发与领域动作。
        if ctx.halted {
            return DispatchOutcome {
                accepted_internal: Vec::new(),
                dropped_internal_count: proposal.internal.len(),
                accepted_external: ExternalAction::Silent,
                rejection: Some(DispatchRejection::EmergencyHalted),
            };
        }

        // 3. 内部认知动作硬上限：最多 2 步。
        let dropped_internal_count = proposal
            .internal
            .len()
            .saturating_sub(MAX_INTERNAL_ACTIONS_PER_THOUGHT);
        let accepted_internal: Vec<InternalAction> = proposal
            .internal
            .into_iter()
            .take(MAX_INTERNAL_ACTIONS_PER_THOUGHT)
            .collect();

        // 4. 外部动作硬约束核查。
        let mut rejection = None;
        let accepted_external = match proposal.external {
            ExternalAction::Silent => ExternalAction::Silent,
            ExternalAction::Wait {
                space_id,
                wait_ms,
                reason,
            } => ExternalAction::Wait {
                space_id,
                wait_ms: wait_ms.clamp(2_000, 120_000),
                reason,
            },
            ExternalAction::DomainTool {
                tool,
                payload,
                required_grant,
            } => {
                if let Some(scope) = required_grant {
                    let ok = ctx.actor.is_some_and(|p| {
                        grants.is_authorized(p, scope, Some(&ctx.space.id), ctx.now_ms)
                            || grants.is_authorized(p, scope, None, ctx.now_ms)
                    });
                    if !ok {
                        rejection = Some(DispatchRejection::MissingGrant(scope));
                        ExternalAction::Silent
                    } else {
                        ExternalAction::DomainTool {
                            tool,
                            payload,
                            required_grant,
                        }
                    }
                } else {
                    ExternalAction::DomainTool {
                        tool,
                        payload,
                        required_grant,
                    }
                }
            }
            ExternalAction::Say {
                space_id,
                text,
                reply_to,
            } => {
                if let Some(reason) = self.check_speaking_gates(ctx, Some(&text)) {
                    rejection = Some(reason);
                    ExternalAction::Silent
                } else {
                    let clean = if ctx.space.kind == SpaceKind::Group {
                        text.trim()
                            .chars()
                            .take(self.cfg.max_group_reply_chars)
                            .collect()
                    } else {
                        text.trim().to_string()
                    };
                    ExternalAction::Say {
                        space_id,
                        text: clean,
                        reply_to,
                    }
                }
            }
            ExternalAction::React {
                space_id,
                kind,
                detail,
            } => {
                if let Some(reason) = self.check_speaking_gates(ctx, None) {
                    rejection = Some(reason);
                    ExternalAction::Silent
                } else {
                    ExternalAction::React {
                        space_id,
                        kind,
                        detail,
                    }
                }
            }
        };

        DispatchOutcome {
            accepted_internal,
            dropped_internal_count,
            accepted_external,
            rejection,
        }
    }

    fn check_speaking_gates(
        &self,
        ctx: &DispatchContext<'_>,
        text: Option<&str>,
    ) -> Option<DispatchRejection> {
        if let Some(raw) = text {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Some(DispatchRejection::EmptySpeech);
            }
            if is_stage_direction_or_tool_leak(trimmed) {
                return Some(DispatchRejection::LeakedStageDirectionOrTool);
            }
        }
        // 非主人私聊的安静时段硬约束（主人私聊直呼反射不拦截）。
        if !ctx.is_direct_reflex
            && let Some((start, end)) = ctx.space.quiet_hours
            && in_minute_window(shanghai_minute_of_day(ctx.now_ms), start, end)
        {
            return Some(DispatchRejection::QuietHoursBlocked);
        }
        // 连续未回应主动私聊停线（outreach.rs 同口径）。
        if ctx.is_proactive_outreach
            && ctx.unanswered_outreach_streak >= self.cfg.max_unanswered_outreach
        {
            return Some(DispatchRejection::UnansweredOutreachStopped);
        }
        // 群聊未点名插话每小时上限。
        if ctx.space.kind == SpaceKind::Group && !ctx.is_direct_reflex {
            let is_large = ctx
                .space
                .member_count
                .is_some_and(|m| m >= self.cfg.large_group_member_threshold);
            let cap = if is_large {
                self.cfg.large_group_unaddressed_per_hour
            } else {
                self.cfg.small_group_unaddressed_per_hour
            };
            if ctx.unaddressed_speaks_last_hour >= cap {
                return Some(DispatchRejection::UnaddressedCapReached);
            }
        }
        None
    }
}

pub fn in_minute_window(minute: u16, start: u16, end: u16) -> bool {
    if start == end {
        return false;
    }
    if start < end {
        minute >= start && minute < end
    } else {
        minute >= start || minute < end
    }
}

/// 拦截纯括号舞台说明、方括号动作说明或内部工具名泄漏。
pub fn is_stage_direction_or_tool_leak(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let first = trimmed.chars().next();
    let last = trimmed.chars().next_back();
    let wrapped = matches!(
        (first, last),
        (Some('（'), Some('）')) | (Some('('), Some(')')) | (Some('['), Some(']'))
    );
    if wrapped {
        return true;
    }
    for prefix in [
        "qq_",
        "mc_bot_",
        "workshop_",
        "mcp__",
        "我先潜水了",
        "这段已经收尾",
    ] {
        if trimmed.starts_with(prefix) {
            return true;
        }
    }
    false
}
