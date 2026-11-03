pub(crate) mod chat_style;
pub(crate) mod chinese_time;
pub(crate) mod coalesce;
mod consent;
mod conversation_coordinator;
mod conversation_state;
mod gag_commands;
mod group;
mod group_context;
pub(crate) mod group_reply_shape;
pub(crate) mod interrupt;
pub(crate) mod judgment;
pub(crate) mod later_followup;
#[cfg(test)]
pub(crate) mod llm_mock;
// 用量归属与 trace 已搬到 `host::llm::trace`；这里保留原名给 legacy 调用点。
pub(crate) use crate::host::llm::trace as llm_trace;
mod memory_query;
mod message_actions;
mod message_transport;
mod model_gateway;
mod private;
pub(crate) mod prompt_prefix;
// 供应商健康计数已搬到 `host::llm::health`；这里保留原名给 legacy 调用点。
pub(crate) use crate::host::llm::health as provider_health;
mod recall;
pub(crate) mod relevance;
pub(crate) mod reply;
mod reply_disposition;
pub(crate) mod reply_pacing;
mod self_config;
pub(crate) mod semantic;
pub(crate) mod send_guard;
pub(crate) mod thinking;
pub(crate) mod tool_access;
mod tracked_send;
mod traffic;
pub(crate) mod turn_failure;
pub(crate) mod utils;
pub(crate) mod waiting_room;
mod world_commands;

pub(crate) use interrupt::{
    OutgoingCommitRejection, OutgoingSource, OutgoingToken, ReplyScope, ReplyTicket,
    action_outgoing_fingerprint, begin_outgoing_commit, begin_protected_outgoing_commit,
    contextual_outgoing_fingerprint, find_prepared_outgoing, find_prepared_outgoing_by_fingerprint,
    finish, interrupt, is_active, is_current, mark_active, mark_outgoing_failed,
    outgoing_fingerprint, prepare_outgoing_batch_with_semantic_preview,
    prepare_proactive_outgoing_if_idle_with_semantic_preview, reclaim_must_handle_ticket,
    restore_message_collisions, take_message_collisions,
};
#[cfg(test)]
pub(crate) use interrupt::{
    OutgoingState, clear_reply_state_locked, commit_outgoing, mark_outgoing_sent, prepare_outgoing,
    scope_mutex, test_outgoing_state,
};
pub(crate) use message_actions::{
    LEGACY_FOLLOW_UP_MARKER, MessageDestination, ReplyPlan, bubbles_are_near_duplicates,
};
pub(crate) use message_transport::{MessageTransport, MessageTransportError};
pub(crate) use model_gateway::{DetachedOutcome, ModelGateway};
pub(crate) use recall::record_standalone_bot_message;
pub(crate) use reply_disposition::LEGACY_SILENCE_MARKER;
pub(crate) use semantic::{REPLY_OR_TOOL_PROTOCOL_MARKERS, UnderstandingRequest, understand};
pub(crate) use thinking::{strip_prompt_echo, strip_thinking_notices};
pub(crate) use tool_access::{ToolExecutionContext, tool_registry};
pub(crate) use tracked_send::{
    send_tracked_message_with_revalidation, send_tracked_message_with_revalidation_guard,
    send_tracked_unrecorded_plain_text,
};
pub(crate) use utils::{BotMemory, Roles, learn_user_profile_from_message};

#[cfg(test)]
pub(crate) use crate::model::conversation_coordinator::OutgoingExecutiveDecision;
pub(crate) use crate::model::conversation_coordinator::{
    ConversationCoordinator, IncomingAdmission, IncomingTurnImpact, OutgoingExecutiveContext,
};
pub(crate) use crate::model::group::{
    GroupReplyBudgetSnapshot, ReplyBudgetClass, addressing_evidence,
    clear_group_conversation_focus, clear_group_conversation_focus_user,
    conversation_continuation_active_now, group_conversation_focus_state_now,
    group_conversation_focus_user_now, group_message_event_after_ingress,
    group_reply_budget_available_for, group_reply_budget_available_now,
    group_reply_budget_snapshot, note_group_conversation_focus, record_group_continuation_cooling,
    record_group_message_observation, record_group_quoted_experience,
    record_group_target_experience, release_group_reply_slot, reply_budget_class,
    reserve_group_chat_reply_slot, should_suppress_core_group_message,
    suppress_repeat_direct_trigger, sweep_group_window_queues, visible_reply_gap_secs,
};

/// **只给用例**：造"她刚在本群说过话"这个状态（晋升那条链子的接续判据要用）。
///
/// 单独一条而不是并进上面那一串：它在非测试构建里**没有任何调用者**
/// （线上那条路由 `delivery` 那边直接调 `group::` 里的原函数），
/// 并进去会让 `clippy -D warnings` 报 unused import——这一类"只给用例的出口"
/// 本来就该长得和别的出口不一样，免得下一个人以为它有人用。
#[cfg(test)]
pub(crate) use crate::model::group::{mark_group_reply_sent, note_confirmed_reply_age_for_test};

pub(crate) use crate::model::group_context::{
    attach_group_context, note_group_message, qq_reply_notice, recent_lines_for_quiet_judge,
};

pub(crate) use crate::model::private::{
    private_message_event_after_ingress, record_private_target_experience,
    sweep_private_window_queues,
};
pub(crate) use crate::model::recall::{
    core_turn_blocked_by_recall, core_turn_source_ids_for_scope, is_recent_bot_message,
    recall_notice_event, record_core_reply_linkage, remember_core_turn_sources,
    send_tracked_private_message, source_messages_already_answered, take_core_turn_sources,
};
