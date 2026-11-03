use crate::agent_tasks;
use crate::config;
use crate::group_access;
use crate::model::coalesce::{MessageCoalescer, MessagePart};
use crate::model::conversation_coordinator::{
    ConversationCoordinator, IncomingAdmission, PendingTurn, WindowClaim, WindowQueueDecision,
    window_queue_decision,
};
use crate::model::group::WindowDrainWait;
use crate::model::interrupt::{
    ReplyScope, ReplyTicket, clear_reply_state_locked, is_active, is_current, scope_mutex,
};
use crate::model::recall::{
    clear_reply_scope_locked, has_recalled_messages, is_recent_bot_message,
    recent_bot_message_for_reaction, send_tracked_private_message,
};
use crate::model::reply::{clear_reply_targets, record_reply_target};
use crate::model::semantic::{
    ImageReferenceIntent, MessageUnderstanding, SemanticImageIntent, UnderstandingRequest,
    understand,
};
use crate::model::traffic::{InboundScope, bounded_input, clear_private_traffic, should_suppress};
use crate::model::utils::{
    clear_private_runtime_data, command_help, is_bot_admin, is_group_admin_command,
    is_help_command, is_main_admin, is_restricted_command, private_chat_claimed,
    report_vision_failure, send_sys_info_private,
};
use crate::model::waiting_room::{self, QueueView};
use crate::private_image_memory::{
    RecentPrivateImage, forget_private_user_images, recent_private_images, remember_private_images,
};
use crate::reminders;
use crate::sticker_memory;
use crate::sticker_memory::{
    StickerCandidateCommand, StickerScope, confirm_candidate, dismiss_candidate, extract_stickers,
    format_candidate_list, has_reply, has_usage, known_labels, parse_candidate_command,
    pending_candidates, quoted_message_context, stickers_for_teaching, teach, teaching_label,
    with_quoted_context, with_sticker_context, with_sticker_reaction_context,
    with_unknown_sticker_context,
};
use crate::vision::{
    ImageRequestScope, VisionImage, clear_user_pending_image_requests,
    consume_pending_image_request, default_vision_prompt, extract_image_attachments,
    is_vision_command, merge_image_attachments, resolve_image_urls, strip_vision_command,
    with_social_image_context,
};
use kovi::event::PrivateMsgEvent;
use kovi::tokio::sync::Mutex;
use kovi::{Message, RuntimeBot};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tracing::{error, info};

static PRIVATE_MESSAGE_BATCHES: LazyLock<MessageCoalescer<i64>> = LazyLock::new(Default::default);

type PendingPrivateMessage = PendingTurn;

/// 控制命令回执在会话占线时的重试间隔（毫秒）。
///
/// 撞上在途回复时直发会立刻失败而不是等待；控制命令是确定性操作，短暂重试
/// 能让管理员的 #授权群 / #通话帮助 之类命令稳定拿到回执。
/// 控制命令回执在会话占线时的重试等待（毫秒）：首次立即尝试，之后按这些间隔各重试一次。
///
/// 撞上在途回复时直发会立刻失败而不是等待。控制命令是确定性操作，短暂重试能让
/// 管理员的 #授权群 / #通话帮助 之类命令稳定拿到回执。
const DIRECT_RESPONSE_RETRY_DELAYS_MS: [u64; 3] = [200, 500, 1000];

/// 当前私聊回复期间保存有界 FIFO，完整保留每个 turn 的正文、附件和消息 ID。
static PENDING_PRIVATE_MESSAGES: LazyLock<Mutex<HashMap<i64, VecDeque<PendingPrivateMessage>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) async fn private_message_event_after_ingress(
    event: Arc<PrivateMsgEvent>,
    bot: Arc<RuntimeBot>,
    initial_admission: IncomingAdmission,
) {
    let ingress = initial_admission.ticket;
    let user_id = event.user_id;
    let reply_scope = ReplyScope::Private(user_id);
    if event.user_id == event.self_id {
        println!(
            "[INFO] 忽略私聊自发消息回流 (用户: {}, 消息: {})",
            user_id, event.message_id
        );
        return;
    }
    let bounded_message = bounded_input(event.borrow_text().unwrap_or_default());
    let message = bounded_message.as_str();
    let sender_is_admin = is_bot_admin(&bot, user_id);
    // Shadow-mode World Model direct-conversation scene feed (no-op when
    // disabled; deterministic; never influences the reply itself).
    // 影子作用域 id = `ShadowScope`（`yunxi/world_model.rs`）派生的确定性 UUIDv5；
    // 擦除侧调的是同一个入口，所以这里不能就地拼种子。
    let shadow_person = crate::yunxi::world_model::ShadowScope::Person(user_id).person_id();
    let shadow_direct = crate::yunxi::world_model::ShadowScope::Direct(user_id).conversation_id();
    crate::yunxi::world_model::record_direct_scene(shadow_direct, shadow_person, true);
    // Shadow-mode World Model: the user's own words, not an inference
    // (v4 §10), plus deterministic situation derivation.
    crate::yunxi::world_model::record_private_message(shadow_direct, shadow_person, message);
    if is_restricted_command(message) && !sender_is_admin {
        // 这一刀切是**规则**，不是疏漏：**命令只由管理员下达**。授权好友能和她聊天、
        // 能打进来，但不能指挥她做事——`#打给我` 和 `#系统信息` 是同一条规则，不是特例。
        // 所以 `#打给我` 的实现里虽然另有一道"通话授权名单"判据，那管的是"谁能打进来"，
        // 不是"谁能下命令"：两道判据语义不同、串起来用，长得像矛盾而已。
        // 真机 2026-09-12：名单里的非管理员发 `#打给我` 被静默，确认过这是期望行为。
        info!("私聊未授权命令已静默 (用户: {})", user_id);
        return;
    }
    if is_help_command(message) {
        send_private_direct_response(&bot, user_id, initial_admission, command_help()).await;
        return;
    }
    if crate::model::consent::is_confirmation_command(message) {
        // 只签发同意，不执行动作。跨群发言 / 私聊 / 外呼仍要等模型再调一次工具。
        let reply = if !is_main_admin(&bot, user_id) {
            "只有主人能签发这次同意。副管理员确认不会放行。".to_string()
        } else {
            match crate::model::consent::resolve_owner(Some(&bot)) {
                Err(error) => error.to_string(),
                Ok(owner) if owner.qq != user_id => "只有主人能签发这次同意。".to_string(),
                Ok(owner) => crate::model::consent::handle_owner_confirmation(&owner, message),
            }
        };
        send_private_direct_response(&bot, user_id, initial_admission, reply).await;
        return;
    }
    if crate::model::self_config::is_config_confirmation_command(message) {
        // 确认本身才落盘。没确认、过期、非主人都不会写覆盖配置。
        let reply = if !is_main_admin(&bot, user_id) {
            "只有主人能确认配置提案。这次没有写入。".to_string()
        } else {
            match crate::model::consent::resolve_owner(Some(&bot)) {
                Err(error) => error.to_string(),
                Ok(owner) if owner.qq != user_id => {
                    "只有主人能确认配置提案。这次没有写入。".to_string()
                }
                Ok(_owner) => crate::model::self_config::handle_owner_confirmation(message),
            }
        };
        send_private_direct_response(&bot, user_id, initial_admission, reply).await;
        return;
    }
    if group_access::is_authorization_command(message) {
        let reply = group_access::handle_command(&bot, message, None, user_id)
            .await
            .unwrap_or_else(|| group_access::command_help().to_string());
        send_private_direct_response(&bot, user_id, initial_admission, &reply).await;
        return;
    }
    if let Some(command) = parse_agent_task_command(message) {
        if !is_main_admin(&bot, user_id) {
            info!("私聊跨群任务命令未授权 (用户: {})", user_id);
            return;
        }
        let stopped_for_cancel = if matches!(command, AgentTaskCommand::Cancel(_)) {
            stop_private_reply(user_id, ingress).await
        } else {
            false
        };
        let reply = match command {
            AgentTaskCommand::List => agent_tasks::task_status_report(user_id, None).await,
            AgentTaskCommand::Status(task_id) => {
                agent_tasks::task_status_report(user_id, task_id).await
            }
            AgentTaskCommand::Cancel(task_id) => agent_tasks::cancel_task(user_id, task_id).await,
            AgentTaskCommand::Help => Ok(agent_tasks::task_command_help().to_string()),
            AgentTaskCommand::Invalid => Ok(agent_tasks::task_command_help().to_string()),
        }
        .unwrap_or_else(|error| {
            error!("处理私聊跨群任务命令失败: {}", error);
            "这次没能读取跨群问答任务，请稍后再试。".to_string()
        });
        if stopped_for_cancel {
            let _ = send_tracked_private_message(&bot, user_id, reply).await;
            // 取消旧回复后，控制回复会创建一个新的代数；把该代数交给
            // drainer，避免取消窗口内后来入队的 turn 无人消费。
            drain_pending_private_messages_from_current(user_id, &bot).await;
        } else {
            send_private_direct_response(&bot, user_id, initial_admission, reply).await;
        }
        return;
    }
    if crate::model::gag_commands::parse_gag_command(message).is_some() {
        if !is_main_admin(&bot, user_id) {
            info!("私聊账本命令未授权 (用户: {})", user_id);
            return;
        }
        if let Some(reply) =
            crate::model::gag_commands::handle_gag_command(user_id.to_string(), message).await
        {
            send_private_direct_response(&bot, user_id, initial_admission, &reply).await;
        }
        return;
    }
    if message.trim() == "#系统信息" && sender_is_admin {
        if ConversationCoordinator::resolve_active_reply_for_direct_response(initial_admission)
            .await
        {
            send_sys_info_private(Arc::clone(&bot), user_id).await;
        }
        drain_pending_private_messages_from_current(user_id, &bot).await;
        return;
    }
    if message.trim() == "#mind-status" && sender_is_admin {
        let report = crate::yunxi::mind_status_report()
            .await
            .unwrap_or_else(|error| {
                error!("读取 Yunxi Mind 状态失败: {}", error);
                "暂时读取不到 Yunxi Mind 状态，请稍后再试。".to_string()
            });
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if crate::model::world_commands::parse_world_command(message).is_some() {
        // Read-only World Model v4 observability: admin-only, counts/summary
        // only, never message content (v4 §155, §245).
        if !sender_is_admin {
            info!("私聊世界模型命令未授权 (用户: {})", user_id);
            return;
        }
        if let Some(reply) = crate::model::world_commands::handle_world_command(message) {
            // The same control-reply semantics as agent-task cancel: the
            // message's own pending admission counts as an "active reply" to
            // the tracked sender, so cancel it first, then send (v4 §155).
            let stopped = stop_private_reply(user_id, initial_admission.ticket).await;
            let _ = send_tracked_private_message(&bot, user_id, reply).await;
            if stopped {
                drain_pending_private_messages_from_current(user_id, &bot).await;
            }
        }
        return;
    }
    if message.trim() == "#intrinsic-status" && sender_is_admin {
        let report = crate::yunxi::intrinsic_status_report();
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if message.trim() == "#executive-status" && sender_is_admin {
        let report = crate::yunxi::executive_status_report();
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if let Some(args) = message.trim().strip_prefix("#llm-trace")
        && sender_is_admin
    {
        // 模型调用轨迹：哪条管线跑过、哪条从未跑过，以及最近几次发了什么、回了什么。
        let args = args.trim();
        let report = if let Some(index) = args.strip_prefix("详情") {
            match index.trim().parse::<usize>() {
                Ok(index) if index > 0 => crate::model::llm_trace::report(0, Some(index)),
                _ => "用法：#llm-trace 详情 <序号>（序号从 1 开始，1 是最近一次）".to_string(),
            }
        } else if args.is_empty() {
            crate::model::llm_trace::report(10, None)
        } else {
            match args.parse::<usize>() {
                Ok(limit) if limit > 0 => crate::model::llm_trace::report(limit.min(50), None),
                _ => "用法：#llm-trace [条数] 或 #llm-trace 详情 <序号>".to_string(),
            }
        };
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if matches!(message.trim(), "#立场" | "#信念") && sender_is_admin {
        let report = crate::yunxi::stances_report()
            .await
            .unwrap_or_else(|error| {
                error!("读取芸汐立场失败: {}", error);
                "暂时读取不到她的立场，请稍后再试。".to_string()
            });
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if message.trim() == "#turn-gate-status" && sender_is_admin {
        let report = crate::yunxi::turn_gate_runtime::turn_gate_status_report();
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if matches!(message.trim(), "#通话状态" | "#通话诊断") && sender_is_admin {
        let config = crate::config::get().qq_call().clone();
        let report = crate::qq_call::diagnostics::status_report(&bot, &config).await;
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if matches!(message.trim(), "#打给我" | "#打电话给我") {
        let report = crate::qq_call::request_outgoing_call(&bot, user_id).await;
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if let Some(question) = message
        .trim()
        .strip_prefix("#通话自检")
        .or_else(|| message.trim().strip_prefix("#电话自检"))
    {
        // 不通话也能验证电话里的工具链路：同样的模型调用、同样的工具清单；
        // 只读工具真跑，有副作用的只记录不执行。
        let report = crate::qq_call::run_tool_self_test(&bot, user_id, question).await;
        send_private_direct_response(&bot, user_id, initial_admission, report).await;
        return;
    }
    if is_group_admin_command(message) {
        println!(
            "[INFO] 私聊群聊专用命令已忽略 (用户: {}, 命令: {})",
            user_id,
            message.trim()
        );
        return;
    }
    if let Some(command) = parse_candidate_command(message) {
        let reply = match command {
            StickerCandidateCommand::List => match pending_candidates(None, 20).await {
                Ok(candidates) => format_candidate_list(&candidates),
                Err(error) => {
                    error!("读取私聊表情包候选失败: {}", error);
                    "暂时读取不到待确认表情候选，请稍后再试。".to_string()
                }
            },
            StickerCandidateCommand::Confirm {
                candidate_id,
                label,
            } => match confirm_candidate(candidate_id, &label, user_id, None).await {
                Ok(true) => format!("已确认候选 {}，以后这个表情表示“{}”。", candidate_id, label),
                Ok(false) => "找不到这个待确认候选，可能已经处理过。".to_string(),
                Err(error) => {
                    error!("确认私聊表情包候选失败: {}", error);
                    "这次没能确认这个表情候选，请稍后再试。".to_string()
                }
            },
            StickerCandidateCommand::Reject { candidate_id } => {
                match dismiss_candidate(candidate_id, user_id, None, false, 30).await {
                    Ok(true) => format!("已驳回候选 {}，近期不会重复提醒。", candidate_id),
                    Ok(false) => "找不到这个待确认候选，可能已经处理过。".to_string(),
                    Err(error) => {
                        error!("驳回私聊表情包候选失败: {}", error);
                        "这次没能驳回这个表情候选，请稍后再试。".to_string()
                    }
                }
            }
            StickerCandidateCommand::Ignore { candidate_id, days } => {
                match dismiss_candidate(candidate_id, user_id, None, true, days).await {
                    Ok(true) => format!("已忽略候选 {}，{} 天内不会重复提醒。", candidate_id, days),
                    Ok(false) => "找不到这个待确认候选，可能已经处理过。".to_string(),
                    Err(error) => {
                        error!("忽略私聊表情包候选失败: {}", error);
                        "这次没能忽略这个表情候选，请稍后再试。".to_string()
                    }
                }
            }
            StickerCandidateCommand::Invalid => {
                "格式：#待确认表情、#确认表情 编号 含义、#驳回表情 编号、#忽略表情 编号 [天数]。"
                    .to_string()
            }
        };
        send_private_direct_response(&bot, user_id, initial_admission, reply).await;
        return;
    }
    // 素材库命令：她发表情包走的那条出口，管理员可以在 QQ 里直接验收，不经过模型。
    if let Some(command) = crate::sticker_library::parse_command(message) {
        println!(
            "[INFO] 私聊表情包素材库命令进入处理分支 (用户: {}, 命令: {})",
            user_id,
            message.trim()
        );
        handle_sticker_library_command(&bot, user_id, initial_admission, command).await;
        return;
    }
    match message.trim() {
        "#删除我的数据" => {
            send_private_direct_response(
                &bot,
                user_id,
                initial_admission,
                "这会删除你的私聊记忆、用户档案、摘要、近期图片、与你关联的表情记忆、角色动作记录，以及 Yunxi Core 中的身份映射、关系、情绪、待办和目标。若确认，请发送：#删除我的数据 确认",
            )
            .await;
            return;
        }
        "#删除我的数据 确认" => {
            delete_private_user_data(user_id, event.self_id, &bot).await;
            return;
        }
        _ => {}
    }
    if should_suppress(InboundScope::Private(user_id), sender_is_admin).await {
        info!("私聊入站流量已抑制 (用户: {})", user_id);
        return;
    }
    if is_recent_bot_message(reply_scope, event.message_id).await {
        println!(
            "[INFO] 忽略私聊已记录消息回流 (用户: {}, 消息: {})",
            user_id, event.message_id
        );
        return;
    }
    let nick_name = normalized_private_sender_name(&event.get_sender_nickname());
    let stickers = extract_stickers(&event.message);
    let current_images = extract_image_attachments(&event.message);
    let vision_command = is_vision_command(message);
    record_reply_target(
        reply_scope,
        event.message_id,
        Some(user_id),
        nick_name.clone(),
        &event.human_text,
    )
    .await;
    if let Some(label) = teaching_label(message) {
        match stickers_for_teaching(&event.message, &bot, StickerScope::Private(user_id)).await {
            Ok(teaching_stickers) if !teaching_stickers.is_empty() => {
                match teach(
                    &teaching_stickers,
                    &label,
                    user_id,
                    StickerScope::Private(user_id),
                )
                .await
                {
                    Ok(count) => {
                        send_private_direct_response(
                            &bot,
                            user_id,
                            initial_admission,
                            format!("记住啦，这 {count} 个表情以后表示“{label}”。"),
                        )
                        .await;
                    }
                    Err(error) => {
                        error!("私聊保存表情包记忆失败: {}", error);
                        send_private_direct_response(
                            &bot,
                            user_id,
                            initial_admission,
                            "这次没能记住，稍后再教我一次吧。",
                        )
                        .await;
                    }
                }
            }
            Ok(_) => {
                send_private_direct_response(
                    &bot,
                    user_id,
                    initial_admission,
                    "请回复（引用）那张表情包，再发送 #教芸汐 这个表情是……哦。",
                )
                .await;
            }
            Err(error) => {
                error!("私聊读取被引用表情失败: {}", error);
                send_private_direct_response(
                    &bot,
                    user_id,
                    initial_admission,
                    "我没能读到被引用的表情，请重新引用后再试一次哦。",
                )
                .await;
            }
        }
        return;
    }

    let sticker_scope = StickerScope::Private(user_id);
    let sticker_teaching_message = (sender_is_admin
        && (!stickers.is_empty() || has_reply(&event.message)))
    .then(|| event.message.clone());
    let labels = match known_labels(&stickers, sticker_scope).await {
        Ok(labels) => labels,
        Err(error) => {
            error!("私聊读取表情包记忆失败: {}", error);
            Vec::new()
        }
    };
    let quoted = match quoted_message_context(&event.message, &bot, sticker_scope).await {
        Ok(quoted) => quoted,
        Err(error) => {
            error!("私聊读取引用消息失败: {}", error);
            None
        }
    };
    if let Some(quoted) = quoted.as_ref()
        && let Some(message_id) = quoted.message_id
    {
        record_reply_target(
            reply_scope,
            message_id,
            quoted.sender_id,
            quoted.sender_label.as_deref().unwrap_or("引用消息"),
            &quoted.content,
        )
        .await;
    }
    let quoted_images = quoted
        .as_ref()
        .map(|quoted| quoted.images.as_slice())
        .unwrap_or_default();
    let text_message = if vision_command {
        strip_vision_command(message)
    } else {
        message.to_string()
    };
    remember_private_images(user_id, event.message_id, &current_images, &text_message).await;
    if let Some(quoted) = quoted.as_ref()
        && let Some(message_id) = quoted.message_id
    {
        remember_private_images(user_id, message_id, &quoted.images, &quoted.content).await;
    }
    let mut excluded_recent_message_ids = vec![event.message_id];
    if let Some(message_id) = quoted.as_ref().and_then(|quoted| quoted.message_id) {
        excluded_recent_message_ids.push(message_id);
    }
    let recent_images = recent_private_images(user_id, &excluded_recent_message_ids).await;
    let mut images = merge_image_attachments(&current_images, quoted_images);
    let pending_image_request =
        consume_pending_image_request(ImageRequestScope::Private(user_id), !images.is_empty())
            .await;
    let recent_sticker_reaction =
        if !stickers.is_empty() && !vision_command && !pending_image_request {
            recent_bot_message_for_reaction(
                reply_scope,
                Duration::from_secs(
                    config::get()
                        .group_interjection()
                        .sticker_reaction_window_secs(),
                ),
            )
            .await
        } else {
            None
        };
    let sticker_reaction = recent_sticker_reaction.is_some();
    let initial_recent_reference = if vision_command && !text_message.trim().is_empty() {
        ImageReferenceIntent::Described
    } else if vision_command {
        ImageReferenceIntent::Recent
    } else {
        ImageReferenceIntent::None
    };
    let initial_recent_images = if images.is_empty() {
        select_recent_images(&recent_images, initial_recent_reference)
    } else {
        Vec::new()
    };
    if !initial_recent_images.is_empty() {
        images = merge_image_attachments(
            &images,
            &initial_recent_images
                .iter()
                .map(|image| image.attachment.clone())
                .collect::<Vec<_>>(),
        );
    }
    let conversational_image =
        !images.is_empty() && labels.is_empty() && !vision_command && !pending_image_request;
    // 合并前只做确定性判断；完整语义分析在批次完成后仅调用一次。
    let mut vision_requested = vision_command
        || pending_image_request
        || conversational_image
        || !initial_recent_images.is_empty();
    if vision_command && images.is_empty() {
        send_private_direct_response(
            &bot,
            user_id,
            initial_admission,
            "我没在最近的对话里找到可以看的图片，引用那张图或重新发一次给我吧。",
        )
        .await;
        return;
    }
    if message.trim().is_empty() && stickers.is_empty() && !has_reply(&event.message) {
        return;
    }

    let sticker_used_before = if stickers.is_empty() {
        false
    } else {
        match has_usage(&stickers, sticker_scope).await {
            Ok(used) => used,
            Err(error) => {
                error!("私聊读取表情包使用记录失败: {}", error);
                false
            }
        }
    };
    let current_message = if vision_requested && text_message.trim().is_empty() {
        if conversational_image {
            private_social_image_prompt().to_string()
        } else {
            default_vision_prompt().to_string()
        }
    } else if labels.is_empty() && !stickers.is_empty() {
        with_unknown_sticker_context(&text_message, stickers.len(), sticker_used_before, true)
    } else {
        with_sticker_context(&text_message, &labels)
    };
    let current_message = if sticker_reaction {
        recent_sticker_reaction
            .as_ref()
            .map_or(current_message.clone(), |bot_message| {
                with_sticker_reaction_context(&current_message, &bot_message.content)
            })
    } else {
        current_message
    };
    let mut model_message = quoted.as_ref().map_or(current_message.clone(), |quoted| {
        with_quoted_context(&current_message, quoted)
    });
    if !initial_recent_images.is_empty() {
        model_message = with_recent_image_context(
            &model_message,
            &initial_recent_images,
            initial_recent_reference,
        );
    }
    let mut turn_gate_response = None;
    let (
        model_message,
        plain_text,
        intent_text,
        batch_vision_requested,
        batch_sticker_reaction,
        mut images,
        source_message_ids,
    ) = if !message.trim_start().starts_with('#') {
        let turn_gate_context = crate::model::coalesce::TurnGateBatchContext {
            scope: yunxi_core::TurnScope::Private,
            conversation_active: crate::model::ConversationCoordinator::is_active_locked(
                crate::model::ReplyScope::Private(event.user_id),
            )
            .await,
            addressed_to_agent: false,
            replies_to_agent: quoted.is_some(),
            pending_task: false,
            pending_outgoing: false,
        };
        let Some(combined) = PRIVATE_MESSAGE_BATCHES
            .push_with_turn_gate(
                user_id,
                MessagePart {
                    text: model_message,
                    intent_text: text_message.clone(),
                    addressed: false,
                    plain_text: stickers.is_empty() && quoted.is_none(),
                    vision_requested,
                    sticker_reaction,
                    images,
                    message_ids: vec![event.message_id],
                },
                turn_gate_context,
                || async {
                    if let Some(runtime) = crate::yunxi::intrinsic_runtime::get() {
                        runtime.classify_input_completion(&text_message).await
                    } else {
                        yunxi_core::InputCompletion::Incomplete
                    }
                },
            )
            .await
        else {
            return;
        };
        turn_gate_response = combined.turn_gate_response;
        (
            combined.text,
            combined.plain_text,
            combined.intent_text,
            combined.vision_requested,
            combined.sticker_reaction,
            combined.images,
            combined.message_ids,
        )
    } else {
        (
            model_message,
            false,
            text_message.clone(),
            vision_requested,
            sticker_reaction,
            images,
            vec![event.message_id],
        )
    };
    if has_recalled_messages(reply_scope, &source_message_ids).await {
        println!(
            "[INFO] 私聊输入已撤回，丢弃尚未开始的回复 (用户: {})",
            user_id
        );
        return;
    }
    // Phase 3 影子:私聊批次真实走向与 response head 配对。
    let mut shadow_guard =
        crate::yunxi::turn_gate_shadow::OutcomeGuard::new(yunxi_core::TurnScope::Private);
    let batch_recent_images = recent_private_images(user_id, &source_message_ids).await;
    let batch_request = UnderstandingRequest {
        message: intent_text.clone(),
        context: "private_chat_batch".to_string(),
        quoted_message: quoted.as_ref().map(|value| value.content.clone()),
        has_images: !images.is_empty(),
        quoted_has_images: !quoted_images.is_empty(),
        has_recent_images: !batch_recent_images.is_empty(),
        explicit_vision_command: batch_vision_requested,
        pending_image_request: false,
        addressed_to_bot: false,
        conversation_active: is_active(reply_scope).await,
        conversation_context: String::new(),
        sticker_reaction: batch_sticker_reaction,
    };
    let understanding = if intent_text.trim_start().starts_with('#') {
        MessageUnderstanding::default()
    } else {
        understand(batch_request.clone()).await
    };
    // 判定调用失败时这份快照只是中性兜底：私聊照旧回复（对方在直接跟她说话），
    // 但不投影情绪/关系、不记将来安排、不学画像（见 `model::turn_failure`）。
    let understanding_usable = !understanding.model_unavailable;
    if understanding_usable {
        crate::yunxi::events::project_interaction_cues(user_id, understanding.interaction_cues());
        // 这一条是 **Host 自己的回复路径**（它不经过 Core 的回合），宿主手里只有 QQ 的
        // `ReplyScope`，没有 Core 侧的 `MessageId` / `ConversationId`，所以两个因果字段
        // 只能是 `None`：这条解释按人归属落进全局，只服务画像与关系，不进任何会话上下文。
        // 走 Core 的那条路（`yunxi::events::observe_core_owned_message`）带得出这两个字段。
        crate::yunxi::events::project_interpretation(
            user_id,
            None,
            None,
            understanding.interpretation(),
        );
        if understanding.future_event {
            let label = understanding.future_event_label.as_str();
            crate::yunxi::world_model::note_future_event(
                crate::yunxi::world_model::ShadowScope::Direct(user_id).conversation_id(),
                crate::yunxi::world_model::ShadowScope::Person(user_id).person_id(),
                (!label.is_empty()).then_some(label),
            );
        }
    }
    let asks_for_silence = plain_text && (understanding.wants_no_reply || understanding.wants_stop);
    if asks_for_silence {
        stop_private_reply(user_id, ingress).await;
        println!(
            "[INFO] 合并后的私聊消息请求停止当前回复 (用户: {})",
            user_id
        );
        return;
    }
    // Phase 4 门控(仅 response_mode=active 且 bundle 就绪):私聊批次被判
    // Ignore/Wait 时保持沉默;Abstain 不写入字段按原路径;命令类不经过此
    // 分支(见上文 # 前缀直通)。
    if crate::yunxi::turn_gate_runtime::response_gate_active_global()
        && matches!(
            turn_gate_response,
            Some(yunxi_core::TurnResponseDecision::Ignore | yunxi_core::TurnResponseDecision::Wait)
        )
    {
        info!("TurnGate 门控：私聊批次保持沉默 (用户: {})", user_id);
        return;
    }
    let selected_recent_images = if images.is_empty() {
        select_recent_images(&batch_recent_images, understanding.image_reference)
    } else {
        Vec::new()
    };
    if !selected_recent_images.is_empty() {
        images = merge_image_attachments(
            &images,
            &selected_recent_images
                .iter()
                .map(|image| image.attachment.clone())
                .collect::<Vec<_>>(),
        );
    }
    vision_requested = !config::get().vision().disabled()
        && (batch_vision_requested
            || understanding.should_understand_image(&batch_request)
            || !selected_recent_images.is_empty());
    let social_vision_requested = vision_requested
        && batch_vision_requested
        && !vision_command
        && !pending_image_request
        && understanding.image_intent != SemanticImageIntent::Understand;
    if intent_text.trim().is_empty()
        && !vision_requested
        && model_message.trim().is_empty()
        && (!images.is_empty() || !stickers.is_empty())
    {
        info!("收到私聊纯图片状态，保持静默 (用户: {})", user_id);
        return;
    }
    let model_message = if !selected_recent_images.is_empty() {
        with_recent_image_context(
            &model_message,
            &selected_recent_images,
            understanding.image_reference,
        )
    } else if understanding.image_reference != ImageReferenceIntent::None && images.is_empty() {
        with_missing_recent_image_context(&model_message)
    } else if (!images.is_empty() && !vision_requested && !intent_text.trim().is_empty())
        || (vision_requested && understanding.image_intent == SemanticImageIntent::Conversational)
        || social_vision_requested
    {
        with_social_image_context(&model_message)
    } else {
        model_message
    };
    // Gag-ledger injection: remind the model of open promises/gags/grudges in
    // the reply context (bounded, host-side, never replaces user content).
    let model_message = if let Some(ledger) =
        crate::model::gag_commands::ledger_context_for(&user_id.to_string()).await
        && !model_message.trim().is_empty()
    {
        format!("{model_message}\n\n{ledger}")
    } else {
        model_message
    };
    let explicit_vision_request =
        vision_command || pending_image_request || message.trim().is_empty();
    let vision_images = if vision_requested {
        match resolve_image_urls(&images, &bot).await {
            Ok(images) if !images.is_empty() => images,
            Ok(_) => {
                report_vision_failure(
                    &bot,
                    &format!("私聊 {}", user_id),
                    message,
                    "未解析到可用图片地址",
                )
                .await;
                if explicit_vision_request
                    && is_current(ingress).await
                    && !has_recalled_messages(reply_scope, &source_message_ids).await
                {
                    let _ = send_private_direct_response(
                        &bot,
                        user_id,
                        initial_admission,
                        crate::model::utils::VISION_FAILURE_USER_MESSAGE,
                    )
                    .await;
                }
                return;
            }
            Err(error) => {
                report_vision_failure(
                    &bot,
                    &format!("私聊 {}", user_id),
                    message,
                    &error.to_string(),
                )
                .await;
                if explicit_vision_request
                    && is_current(ingress).await
                    && !has_recalled_messages(reply_scope, &source_message_ids).await
                {
                    let _ = send_private_direct_response(
                        &bot,
                        user_id,
                        initial_admission,
                        crate::model::utils::VISION_FAILURE_USER_MESSAGE,
                    )
                    .await;
                }
                return;
            }
        }
    } else {
        Vec::new()
    };
    if !stickers.is_empty()
        && let Err(error) = sticker_memory::record_usage(
            &stickers,
            sticker_scope,
            event.message_id,
            &text_message,
            recent_sticker_reaction
                .as_ref()
                .map(|message| message.content.as_str())
                .unwrap_or_default(),
            Arc::clone(&bot),
        )
        .await
    {
        error!("私聊保存表情包使用记录失败: {}", error);
    }
    let Some(admission) =
        admit_understood_private_turn(initial_admission, &understanding, message.trim().is_empty())
            .await
    else {
        println!(
            "[INFO] 私聊语义决定已过期，丢弃旧批次 (用户: {}, 消息: {:?})",
            user_id, source_message_ids
        );
        return;
    };
    let reply_ticket = match claim_or_queue_private_reply(
        reply_scope,
        admission,
        user_id,
        nick_name.clone(),
        model_message.clone(),
        vision_images.clone(),
        source_message_ids.clone(),
        sticker_teaching_message.clone(),
        understanding.clone(),
    )
    .await
    {
        claim @ (WindowClaim::Queued | WindowClaim::QueuedNeedsDrain) => {
            settle_private_window_claim(claim, user_id, &bot).await;
            return;
        }
        WindowClaim::Claimed(ticket) => ticket,
    };
    private_chat_claimed(
        user_id,
        &model_message,
        nick_name,
        Arc::clone(&bot),
        &[],
        reply_ticket,
        vision_images,
        source_message_ids,
        sticker_teaching_message,
        understanding,
    )
    .await;
    // 生成调用失败的回合不配对成"回了"，按未发生处理（只留日志与指标）。
    if crate::model::turn_failure::take_model_failure(reply_ticket) {
        shadow_guard.mark_model_failed();
    } else {
        shadow_guard.mark_replied(true);
    }
    drain_pending_private_messages(
        user_id,
        Arc::clone(&bot),
        reply_ticket,
        WindowDrainWait::ForPendingAdmission,
    )
    .await;
}

/// 私聊版的相处证据：一条 1:1 的消息天然指向她，所以不需要"定向"这一步，
/// 直接问一次模型。
///
/// 与群聊那条同样挂在**入站**（`lib.rs` 的私聊闭包）上，而不是挂在 Host 那条路：
/// 普通私聊文本归 Core，挂在 Host 路上等于这条通道永远不生效。判定是后台任务，
/// 不改变这一轮的去向，也不占回复延迟。
pub(crate) fn record_private_target_experience(event: &kovi::event::PrivateMsgEvent) {
    let enabled = crate::config::get()
        .silence()
        .relation_evidence_model_enabled();
    let text = bounded_input(event.borrow_text().unwrap_or_default());
    if !crate::relation_evidence::should_judge_private(&text, enabled) {
        return;
    }
    let sender_label = event.get_sender_nickname();
    crate::relation_evidence::spawn_private_judgement(
        event.user_id,
        crate::relation_evidence::EvidenceInput {
            sender_label: &sender_label,
            text: &text,
            question: crate::relation_evidence::EvidenceQuestion::TowardHer,
        },
    );
}

/// 私聊侧同群聊：`QueuedNeedsDrain` 表示队列是没人管的残局（Core 链路收尾、
/// panic、取消都可能把它落下），必须立刻排空，否则这条消息会一直躺在内存里
/// 等到进程重启。
async fn settle_private_window_claim(claim: WindowClaim, user_id: i64, bot: &Arc<RuntimeBot>) {
    if claim == WindowClaim::QueuedNeedsDrain {
        drain_pending_private_messages_from_current(user_id, bot).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn claim_or_queue_private_reply(
    scope: ReplyScope,
    admission: IncomingAdmission,
    user_id: i64,
    nickname: String,
    message: String,
    vision_images: Vec<VisionImage>,
    message_ids: Vec<i32>,
    sticker_teaching_message: Option<Message>,
    understanding: MessageUnderstanding,
) -> WindowClaim {
    let scope_lock = scope_mutex(scope);
    let _scope_guard = scope_lock.lock().await;
    let active = ConversationCoordinator::is_active_locked(scope).await;
    let has_queued = PENDING_PRIVATE_MESSAGES
        .lock()
        .await
        .get(&user_id)
        .is_some_and(|queue| !queue.is_empty());
    let has_pending_admission =
        ConversationCoordinator::has_other_pending_incoming_locked(admission).await;
    let queue_decision = window_queue_decision(
        active,
        has_queued,
        has_pending_admission,
        admission.decision,
        admission.preserved_prepared,
    );
    if queue_decision != WindowQueueDecision::Process {
        println!(
            "[INFO] 私聊已有回复或排队消息进行中，排队新消息 (用户: {}, 立刻排空: {})",
            user_id,
            queue_decision == WindowQueueDecision::QueueThenDrain,
        );
        queue_pending_private_message(
            user_id,
            nickname,
            message,
            vision_images,
            message_ids,
            sticker_teaching_message,
            understanding,
        )
        .await;
        // The payload now lives in the FIFO; release this admission's own
        // coordinator reservation so it cannot block the next turn.
        ConversationCoordinator::abandon_incoming_locked(admission).await;
        return match queue_decision {
            WindowQueueDecision::QueueThenDrain => WindowClaim::QueuedNeedsDrain,
            _ => WindowClaim::Queued,
        };
    }
    let ticket = admission.ticket;
    if ConversationCoordinator::begin_reply_locked(scope, ticket, message_ids.clone()).await {
        WindowClaim::Claimed(ticket)
    } else {
        // A newer semantic hand-off may have won between refinement and this
        // claim. Keep the complete turn for the FIFO instead of dropping it.
        queue_pending_private_message(
            user_id,
            nickname,
            message,
            vision_images,
            message_ids,
            sticker_teaching_message,
            understanding,
        )
        .await;
        ConversationCoordinator::abandon_incoming_locked(admission).await;
        WindowClaim::Queued
    }
}

async fn stop_private_reply(user_id: i64, ingress: ReplyTicket) -> bool {
    let scope = ReplyScope::Private(user_id);
    let scope_lock = scope_mutex(scope);
    let _scope_guard = scope_lock.lock().await;
    if ConversationCoordinator::cancel_current_incoming_locked(ingress)
        .await
        .is_none()
    {
        return false;
    }
    PRIVATE_MESSAGE_BATCHES.cancel(user_id).await;
    PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
    publish_private_queue_state(user_id).await;
    true
}

async fn delete_private_user_data(user_id: i64, self_id: i64, bot: &RuntimeBot) {
    let scope = ReplyScope::Private(user_id);
    {
        let scope_lock = scope_mutex(scope);
        let _scope_guard = scope_lock.lock().await;
        ConversationCoordinator::interrupt_locked(scope).await;
        PRIVATE_MESSAGE_BATCHES.cancel(user_id).await;
        PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
        publish_private_queue_state(user_id).await;
        clear_reply_scope_locked(scope).await;
    }

    // `begin_qq_user_data_erasure` synchronously closes the ingress gate on
    // its first poll. Keep it immediately after releasing the reply-scope lock
    // so an old model turn is cancelled before the Core FIFO barrier waits for
    // it, without holding that same lock across the barrier acknowledgement.
    let erasure = match crate::yunxi::begin_qq_user_data_erasure(user_id).await {
        Ok(erasure) => erasure,
        Err(error) => {
            eprintln!(
                "[ERROR] 启动 Yunxi 数据删除屏障失败 (用户: {}): {error}",
                user_id
            );
            // 结果显式丢弃：这是一句告知，发不出去也没有第二步可做
            // （失败已经在包装那一层打过一行）。
            let _ = send_tracked_private_message(
                bot,
                user_id,
                "数据删除安全屏障启动失败，未开始删除；请稍后重试。",
            )
            .await;
            return;
        }
    };
    let qq_user_ids = erasure.qq_user_ids().to_vec();
    let canonical_person_id = erasure.canonical_person_id();
    let direct_conversation_ids = erasure.direct_conversation_ids().to_vec();
    for alias_user_id in &qq_user_ids {
        clear_private_erasure_runtime_state(*alias_user_id).await;
    }

    // Mind owns the canonical IDs that the Core identity deletion removes.
    // Delete it first so a failed attempt can be retried after restart without
    // losing the only authoritative scope mapping.
    let mind_erasure = match crate::yunxi::delete_mind_person_domain_data(
        canonical_person_id,
        &direct_conversation_ids,
    )
    .await
    {
        Ok(erasure) => erasure,
        Err(error) => {
            eprintln!(
                "[ERROR] Mind 数据删除失败，保留入口屏障 (用户: {}): {}",
                user_id, error
            );
            send_erasure_receipt(
                bot,
                user_id,
                "Mind 数据删除未完成；为防止数据被重新写入，当前入口已保持关闭，请联系管理员检查日志后重启并重试。",
            )
            .await;
            return;
        }
    };

    let mut failures = Vec::new();
    let mut sticker_rows = 0_u64;
    let mut reminder_rows = 0_u64;
    let mut agent_goal_rows = 0_u64;
    let mut agent_run_rows = 0_u64;
    for alias_user_id in &qq_user_ids {
        let (stickers, reminders, agent_goals, agent_runs) = kovi::tokio::join!(
            sticker_memory::delete_user_data(*alias_user_id),
            reminders::delete_user_data(*alias_user_id),
            crate::agent_runtime::delete_user_data(*alias_user_id),
            crate::agent_runs::delete_user_data(*alias_user_id),
        );
        match stickers {
            Ok(rows) => sticker_rows = sticker_rows.saturating_add(rows),
            Err(error) => failures.push(format!("stickers[{alias_user_id}]: {error}")),
        }
        match reminders {
            Ok(rows) => reminder_rows = reminder_rows.saturating_add(rows),
            Err(error) => failures.push(format!("reminders[{alias_user_id}]: {error}")),
        }
        match agent_goals {
            Ok(rows) => agent_goal_rows = agent_goal_rows.saturating_add(rows),
            Err(error) => failures.push(format!("agent-goals[{alias_user_id}]: {error}")),
        }
        match agent_runs {
            Ok(rows) => agent_run_rows = agent_run_rows.saturating_add(rows),
            Err(error) => failures.push(format!("agent-runs[{alias_user_id}]: {error}")),
        }
    }
    // **Core 是唯一一半。** 这里曾经还有三趟 legacy 清理（按 QQ 号、按直接会话 id、
    // 以及"屏障之后再补一遍"的收尾）——那是双库时代为了堵住"写入者落在两次清理之间"
    // 的窗口。`MemoryManager` 退役、旧表随 §4-F 归档之后，那三趟只是对着空表跑。
    //
    // 屏障仍在：`delete_qq_person_domain_data` 内部取跨进程记忆锁与 owner 锁，
    // 所以"擦除期间不能被重新写入"这个保证没有减弱。
    let yunxi_rows = match crate::yunxi::delete_qq_person_domain_data(self_id, user_id).await {
        Ok(rows) => rows,
        Err(error) => {
            failures.push(format!("yunxi-core: {error}"));
            0
        }
    };
    if failures.is_empty() {
        match erasure.finish().await {
            Ok(()) => {
                if let Some(mind_erasure) = mind_erasure {
                    mind_erasure.finish().await;
                }
            }
            Err(error) => {
                failures.push(format!("core-barrier-resume: {error}"));
            }
        }
    }

    if failures.is_empty() {
        send_erasure_receipt(
            bot,
            user_id,
            format!(
                "你的可归属数据已删除（QQ 身份 {} 个，Yunxi Core 记忆/档案/摘要 {yunxi_rows} 项，表情记忆 {sticker_rows} 项，提醒 {reminder_rows} 项，角色目标 {agent_goal_rows} 项，Agent Run {agent_run_rows} 项）。",
                qq_user_ids.len()
            ),
        )
        .await;
    } else {
        eprintln!(
            "[ERROR] 用户数据删除未完全成功 (发起用户: {}, 失败: {})",
            user_id,
            failures.join("; ")
        );
        send_erasure_receipt(
            bot,
            user_id,
            "数据删除没有全部完成；为防止数据被重新写入，当前入口已保持关闭，请联系管理员检查日志后重启并重试。",
        )
        .await;
    }
}

async fn clear_private_erasure_runtime_state(user_id: i64) {
    let scope = ReplyScope::Private(user_id);
    {
        let scope_lock = scope_mutex(scope);
        let _scope_guard = scope_lock.lock().await;
        ConversationCoordinator::interrupt_locked(scope).await;
        PRIVATE_MESSAGE_BATCHES.cancel(user_id).await;
        PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
        publish_private_queue_state(user_id).await;
        clear_reply_scope_locked(scope).await;
        clear_reply_state_locked(scope).await;
    }
    clear_private_runtime_data(user_id).await;
    forget_private_user_images(user_id).await;
    clear_reply_targets(scope).await;
    clear_user_pending_image_requests(user_id).await;
    clear_private_traffic(user_id).await;
}

async fn send_erasure_receipt(bot: &RuntimeBot, user_id: i64, content: impl Into<String>) -> bool {
    match crate::model::send_tracked_unrecorded_plain_text(
        bot,
        crate::model::MessageDestination::Private(user_id),
        content.into(),
    )
    .await
    {
        Ok(_) => true,
        Err(error) => {
            eprintln!(
                "[ERROR] 私聊数据删除回执发送失败 (用户: {}): {}",
                user_id, error
            );
            false
        }
    }
}

fn normalized_private_sender_name(value: &str) -> String {
    let normalized = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect::<String>();
    if normalized.is_empty() {
        "未设置昵称".to_string()
    } else {
        normalized
    }
}

fn private_social_image_prompt() -> &'static str {
    "对方发来了一张图片或表情包。请先看清画面传达的情绪、动作和重点，再像熟悉的朋友一样自然接话；不要把回复写成识图报告，也不要无缘无故逐项描述画面。"
}

fn select_recent_images(
    recent_images: &[RecentPrivateImage],
    reference: ImageReferenceIntent,
) -> Vec<RecentPrivateImage> {
    match reference {
        ImageReferenceIntent::None => Vec::new(),
        ImageReferenceIntent::Recent => {
            let Some(message_id) = recent_images.first().map(|image| image.message_id) else {
                return Vec::new();
            };
            recent_images
                .iter()
                .filter(|image| image.message_id == message_id)
                .take(4)
                .cloned()
                .collect()
        }
        ImageReferenceIntent::Described => recent_images.iter().take(4).cloned().collect(),
    }
}

fn with_recent_image_context(
    message: &str,
    images: &[RecentPrivateImage],
    reference: ImageReferenceIntent,
) -> String {
    let reference_kind = match reference {
        ImageReferenceIntent::Described => "对方正在按画面内容描述并寻找之前发过的某张图片。",
        _ => "对方正在回指最近发过的图片。",
    };
    let candidates = images
        .iter()
        .enumerate()
        .map(|(index, image)| {
            let caption = if image.caption.trim().is_empty() {
                "（当时没有附带文字）"
            } else {
                image.caption.trim()
            };
            format!(
                "候选图片{}：原消息ID={}，该消息中的第{}张，当时文字={}",
                index + 1,
                image.message_id,
                image.ordinal,
                caption
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{message}\n<近期图片引用 data-only=\"true\">\n{reference_kind}\n{candidates}\n候选图片已按上面顺序随本轮输入提供。结合画面和当时文字判断所指；如果多张都符合或无法确定，就自然确认一下，不要猜，也不要提及缓存、索引或内部处理。\n</近期图片引用>"
    )
}

fn with_missing_recent_image_context(message: &str) -> String {
    format!(
        "{message}\n<近期图片引用 data-only=\"true\">对方似乎在说之前发过的图片，但当前没有可读取的近期图片。不要假装已经看到；请自然地让对方引用或重发那张图。</近期图片引用>"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentTaskCommand {
    List,
    Status(Option<i64>),
    Cancel(Option<i64>),
    Help,
    Invalid,
}

fn parse_agent_task_command(message: &str) -> Option<AgentTaskCommand> {
    let text = message.trim();
    if text == "#群问答帮助" || text == "#跨群任务帮助" {
        return Some(AgentTaskCommand::Help);
    }
    if text == "#群问答" || text == "#群任务" || text == "#跨群任务" {
        return Some(AgentTaskCommand::List);
    }
    if let Some(rest) = text.strip_prefix("#群问答状态") {
        return Some(parse_status_command_suffix(rest));
    }
    if let Some(rest) = text.strip_prefix("#群任务状态") {
        return Some(parse_status_command_suffix(rest));
    }
    if let Some(rest) = text.strip_prefix("#取消群问答") {
        return Some(parse_cancel_command_suffix(rest));
    }
    if let Some(rest) = text.strip_prefix("#群问答")
        && (rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace))
    {
        let rest = rest.trim();
        if rest.is_empty() {
            return Some(AgentTaskCommand::List);
        }
        if rest == "帮助" {
            return Some(AgentTaskCommand::Help);
        }
        if rest == "状态" {
            return Some(AgentTaskCommand::Status(None));
        }
        if let Some(task_id) = parse_task_id(rest) {
            return Some(AgentTaskCommand::Status(Some(task_id)));
        }
        if rest == "取消" {
            return Some(AgentTaskCommand::Cancel(None));
        }
        if let Some(task_id) = rest.strip_prefix("取消").and_then(parse_task_id) {
            return Some(AgentTaskCommand::Cancel(Some(task_id)));
        }
        return Some(AgentTaskCommand::Invalid);
    }
    None
}

fn parse_status_command_suffix(rest: &str) -> AgentTaskCommand {
    if rest.is_empty() {
        AgentTaskCommand::Status(None)
    } else if rest.chars().next().is_some_and(char::is_whitespace) {
        rest.trim()
            .is_empty()
            .then_some(AgentTaskCommand::Status(None))
            .or_else(|| parse_task_id(rest.trim()).map(|id| AgentTaskCommand::Status(Some(id))))
            .unwrap_or(AgentTaskCommand::Invalid)
    } else {
        AgentTaskCommand::Invalid
    }
}

fn parse_cancel_command_suffix(rest: &str) -> AgentTaskCommand {
    if rest.is_empty() {
        AgentTaskCommand::Cancel(None)
    } else if rest.chars().next().is_some_and(char::is_whitespace) {
        let rest = rest.trim();
        if rest.is_empty() {
            AgentTaskCommand::Cancel(None)
        } else {
            parse_task_id(rest)
                .map(|id| AgentTaskCommand::Cancel(Some(id)))
                .unwrap_or(AgentTaskCommand::Invalid)
        }
    } else {
        AgentTaskCommand::Invalid
    }
}

fn parse_task_id(value: &str) -> Option<i64> {
    let value = value.trim().strip_prefix('#').unwrap_or(value.trim());
    let task_id = value.parse::<i64>().ok()?;
    (task_id > 0).then_some(task_id)
}

async fn send_private_direct_response(
    bot: &Arc<RuntimeBot>,
    user_id: i64,
    admission: IncomingAdmission,
    content: impl Into<String>,
) -> bool {
    let content = content.into();
    let resolved =
        ConversationCoordinator::resolve_active_reply_for_direct_response(admission).await;
    let mut sent = false;
    if resolved {
        // 控制命令必须拿到回执，但同会话里可能正有普通聊天回合在收尾——它的
        // 结束时间不确定，而直发在检测到在途回复时会直接返回 ConversationBusy
        // 而不是等待。管理员发 #授权群 / #通话帮助 这类命令却收不到回执，就是
        // 撞上了这个窗口。这里按递增间隔重试有限次，让控制面赢下这一轮。
        // 先立即尝试一次，失败后按递增间隔各重试一次；最后一次不再空等。
        // 与群聊那份同一条规矩（同一个 `retry_tracked_send`）。
        sent = crate::model::tracked_send::retry_tracked_send(
            &DIRECT_RESPONSE_RETRY_DELAYS_MS,
            || send_tracked_private_message(bot, user_id, content.clone()),
        )
        .await
        .is_some();
    }
    // Direct control responses may replace an active model turn. Always kick
    // the same-scope FIFO after the send attempt so queued turns cannot stall.
    drain_pending_private_messages_from_current(user_id, bot).await;
    sent
}

/// `#表情列表` / `#发表情 标签`：素材库命令的私聊实现。
///
/// 与群聊那份完全同构：直发链路 + 递增重试；图片发不出去时如实回一句文字，
/// 绝不假装发过。
async fn handle_sticker_library_command(
    bot: &Arc<RuntimeBot>,
    user_id: i64,
    admission: IncomingAdmission,
    command: crate::sticker_library::StickerLibraryCommand,
) {
    use crate::sticker_library::StickerLibraryCommand;
    let label = match command {
        StickerLibraryCommand::List => {
            send_private_direct_response(
                bot,
                user_id,
                admission,
                crate::sticker_library::library_listing_reply(),
            )
            .await;
            return;
        }
        StickerLibraryCommand::Invalid => {
            send_private_direct_response(
                bot,
                user_id,
                admission,
                crate::sticker_library::command_help(),
            )
            .await;
            return;
        }
        StickerLibraryCommand::Send { label } => label,
    };
    let Some(message) = crate::sticker_library::build_sticker_message(&label) else {
        send_private_direct_response(
            bot,
            user_id,
            admission,
            crate::sticker_library::missing_label_reply(&label),
        )
        .await;
        return;
    };
    let mut sent = false;
    if ConversationCoordinator::resolve_active_reply_for_direct_response(admission).await {
        for (attempt, delay_ms) in std::iter::once(0_u64)
            .chain(DIRECT_RESPONSE_RETRY_DELAYS_MS.iter().copied())
            .enumerate()
        {
            if attempt > 0 {
                kovi::tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            sent = crate::model::tracked_send::send_tracked_message_with_revalidation(
                bot,
                crate::model::MessageDestination::Private(user_id),
                message.clone(),
                crate::model::interrupt::OutgoingSource::Reply,
                None,
                || async { true },
            )
            .await
            .is_ok();
            if sent {
                break;
            }
        }
    }
    drain_pending_private_messages_from_current(user_id, bot).await;
    if !sent {
        eprintln!(
            "[ERROR] 私聊表情包命令发送失败 (用户: {}, 标签: {})",
            user_id, label
        );
        send_private_direct_response(
            bot,
            user_id,
            admission,
            format!("“{label}”这张表情没能发出去，稍后再试。"),
        )
        .await;
    }
}

async fn drain_pending_private_messages_from_current(user_id: i64, bot: &Arc<RuntimeBot>) {
    drain_pending_private_messages_from_current_with(
        user_id,
        bot,
        WindowDrainWait::ForPendingAdmission,
    )
    .await;
}

/// 看门狗专用入口：领不到就走，**不**等在途 admission。
///
/// 与群聊 `take_pending_window_turn(..., WindowDrainWait::Never)` 同因同解：等待属于
/// "回合收尾"的语义，而看门狗下一轮马上还会来。私聊原先没有这个区分，只要有一个残留
/// 的 admission（handler panic、Core 收尾、取消都会留下），这一轮扫描就会卡到租约上限
/// （180 秒）并被整段取消——同轮其他私聊用户一起被跳过。
async fn drain_pending_private_messages_from_current_now(user_id: i64, bot: &Arc<RuntimeBot>) {
    drain_pending_private_messages_from_current_with(user_id, bot, WindowDrainWait::Never).await;
}

async fn drain_pending_private_messages_from_current_with(
    user_id: i64,
    bot: &Arc<RuntimeBot>,
    wait: WindowDrainWait,
) {
    let scope = ReplyScope::Private(user_id);
    if let Some(ticket) = ConversationCoordinator::current_ticket(scope).await {
        drain_pending_private_messages(user_id, Arc::clone(bot), ticket, wait).await;
        return;
    }
    // 同群聊：没有回复状态时队列永远排不空，宁可丢掉并告警。
    let dropped = PENDING_PRIVATE_MESSAGES
        .lock()
        .await
        .remove(&user_id)
        .map_or(0, |queue| queue.len());
    publish_private_queue_state(user_id).await;
    if dropped > 0 {
        println!(
            "[WARN] 私聊回复状态已不存在，丢弃 {} 条排队消息 (用户: {})",
            dropped, user_id
        );
    }
}

/// 队列非空的私聊用户（看门狗用）。同群聊：等锁而不是 `try_lock`，漏扫一次
/// 就是"这个人继续等一个间隔"。
async fn pending_private_user_ids() -> Vec<i64> {
    let pending = PENDING_PRIVATE_MESSAGES.lock().await;
    pending
        .iter()
        .filter(|(_, queue)| !queue.is_empty())
        .map(|(user_id, _)| *user_id)
        .collect()
}

/// 看门狗：把"队列非空却没人排空"的私聊补踢一次。与群聊同因同解——排空只在
/// 回合收尾时触发，Core 链路收尾、panic、取消都不走那里。
pub(crate) async fn sweep_private_window_queues(bot: &Arc<RuntimeBot>) {
    for user_id in pending_private_user_ids().await {
        // `Never`：看门狗绝不等在途 admission，理由见上面那个入口的文档。
        drain_pending_private_messages_from_current_now(user_id, bot).await;
    }
}

async fn admit_understood_private_turn(
    initial: IncomingAdmission,
    understanding: &MessageUnderstanding,
    carries_no_text: bool,
) -> Option<IncomingAdmission> {
    ConversationCoordinator::refine_current_incoming(
        initial,
        ConversationCoordinator::context_for_understood_turn(understanding, true, carries_no_text),
    )
    .await
}

async fn queue_pending_private_message(
    user_id: i64,
    nickname: String,
    message: String,
    vision_images: Vec<VisionImage>,
    message_ids: Vec<i32>,
    sticker_teaching_message: Option<Message>,
    understanding: MessageUnderstanding,
) {
    let mut pending = PENDING_PRIVATE_MESSAGES.lock().await;
    let queue = pending.entry(user_id).or_default();
    ConversationCoordinator::enqueue(
        queue,
        PendingPrivateMessage {
            user_id,
            sender: nickname,
            message,
            folded: Vec::new(),
            reply_expected: true,
            vision_images,
            message_ids,
            sticker_teaching_message,
            understanding,
            enqueued_at: Instant::now(),
        },
        "私聊",
        user_id,
    );
    waiting_room::record_queue(
        ReplyScope::Private(user_id),
        &QueueView {
            queued: queue.len(),
            oldest_enqueued_at: queue.front().map(|turn| turn.enqueued_at),
        },
        queue
            .front()
            .map(|turn| (turn.sender.as_str(), turn.message.as_str())),
    );
}

async fn drain_pending_private_messages(
    user_id: i64,
    bot: Arc<RuntimeBot>,
    mut completed: crate::model::ReplyTicket,
    wait: WindowDrainWait,
) {
    let scope = ReplyScope::Private(user_id);
    // 与群聊同一套活性记账，理由见 `waiting_room` 模块头。
    let guard = waiting_room::DrainGuard::begin(scope);
    let mut drained = 0_usize;
    loop {
        let Some((pending, ticket)) = take_pending_private_turn(user_id, completed, wait).await
        else {
            if drained > 0 {
                println!(
                    "[INFO] 私聊排队窗口已排空 (用户: {}, 本轮处理 {} 条)",
                    user_id, drained
                );
            }
            publish_private_queue_state(user_id).await;
            drop(guard);
            return;
        };
        drained += 1;
        guard.note_progress();

        info!("私聊开始处理排队消息 (用户: {})", user_id);
        // 回合观测：与群聊同一套（步骤台账 + 影子判定），原因见 `waiting_room` 模块头。
        let watch = waiting_room::TurnWatch::observe(
            scope,
            Some(&format!("{}: {}", pending.sender, pending.message)),
        );
        watch
            .enter(async {
                private_chat_claimed(
                    user_id,
                    &pending.message,
                    pending.sender,
                    bot.clone(),
                    &pending.folded,
                    ticket,
                    pending.vision_images,
                    pending.message_ids,
                    pending.sticker_teaching_message,
                    pending.understanding,
                )
                .await;
                let _ = crate::model::turn_failure::take_model_failure(ticket);
                waiting_room::TurnWatch::step(waiting_room::TurnStep::Finish);
            })
            .await;
        drop(watch);
        publish_private_queue_state(user_id).await;
        completed = ticket;
    }
}

/// 与群聊同源：把私聊等待房间的深度与最老一条摘进运行时观测。
async fn publish_private_queue_state(user_id: i64) {
    let pending = PENDING_PRIVATE_MESSAGES.lock().await;
    let queue = pending.get(&user_id);
    waiting_room::record_queue(
        ReplyScope::Private(user_id),
        &QueueView {
            queued: queue.map_or(0, VecDeque::len),
            oldest_enqueued_at: queue
                .and_then(|queue| queue.front())
                .map(|turn| turn.enqueued_at),
        },
        queue
            .and_then(|queue| queue.front())
            .map(|turn| (turn.sender.as_str(), turn.message.as_str())),
    );
}

async fn take_pending_private_turn(
    user_id: i64,
    mut completed: crate::model::ReplyTicket,
    wait: WindowDrainWait,
) -> Option<(PendingPrivateMessage, crate::model::ReplyTicket)> {
    let scope = ReplyScope::Private(user_id);
    loop {
        let (result, should_wait) = {
            let scope_lock = scope_mutex(scope);
            let _scope_guard = scope_lock.lock().await;
            let mut pending_by_user = PENDING_PRIVATE_MESSAGES.lock().await;
            let queue = pending_by_user.entry(user_id).or_default();
            // 与群聊同一套去重：Core 链路可能已经回过这条消息，Host 链路又把它
            // 排进了这里，不再检查一次就会答第二遍（判据见 recall 模块）。
            while let Some(oldest) = queue.front() {
                let answered =
                    crate::model::source_messages_already_answered(scope, &oldest.message_ids)
                        .await;
                if !answered {
                    break;
                }
                let Some(dropped) = queue.pop_front() else {
                    break;
                };
                println!(
                    "[INFO] 私聊排队消息已被回复覆盖，丢弃 (用户: {}, 消息: {:?})",
                    user_id, dropped.message_ids
                );
            }
            let result =
                ConversationCoordinator::claim_next_locked(scope, &mut completed, queue).await;
            let should_wait = result.is_none()
                && !queue.is_empty()
                && ConversationCoordinator::pending_incoming_for_ticket_locked(completed).await;
            if queue.is_empty() {
                pending_by_user.remove(&user_id);
            }
            (result, should_wait)
        };
        if let Some(result) = result {
            return Some(result);
        }
        if !should_wait
            || wait == WindowDrainWait::Never
            || !ConversationCoordinator::wait_for_pending_incoming(completed).await
        {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentTaskCommand, PENDING_PRIVATE_MESSAGES, admit_understood_private_turn,
        normalized_private_sender_name, parse_agent_task_command, queue_pending_private_message,
        select_recent_images, take_pending_private_turn, with_recent_image_context,
    };
    use crate::model::conversation_coordinator::{
        ConversationCoordinator, OutgoingExecutiveDecision,
    };
    use crate::model::group::WindowDrainWait;
    use crate::model::interrupt::{
        OutgoingSource, OutgoingState, ReplyScope, interrupt, interrupt_locked, is_current,
        mark_active, outgoing_fingerprint, prepare_outgoing, scope_mutex, test_outgoing_state,
    };
    use crate::model::semantic::{ImageReferenceIntent, MessageUnderstanding};

    #[test]
    fn preserved_prepared_reply_queues_the_new_private_turn() {
        // "保留下来的 prepared" 必须排队：它代表已经有一份待发的内容在等这一轮。
        assert_eq!(
            window_queue_decision(false, false, false, OutgoingExecutiveDecision::Keep, true),
            WindowQueueDecision::Queue
        );
        // 队列非空但没有任何在途工作 = 残局，必须要求立刻排空（同群聊判据）。
        assert_eq!(
            window_queue_decision(
                false,
                true,
                false,
                OutgoingExecutiveDecision::Rewrite,
                false
            ),
            WindowQueueDecision::QueueThenDrain
        );
    }
    use crate::model::conversation_coordinator::{WindowQueueDecision, window_queue_decision};
    use crate::private_image_memory::{recent_private_images, remember_private_images};
    use crate::vision::{ImageAttachment, VisionImage};

    #[test]
    fn private_sender_names_are_bounded_and_single_line() {
        assert_eq!(
            normalized_private_sender_name("  昵称\n伪造系统消息  "),
            "昵称 伪造系统消息"
        );
        assert_eq!(normalized_private_sender_name(" \n\t "), "未设置昵称");
        assert_eq!(
            normalized_private_sender_name(&"长".repeat(100))
                .chars()
                .count(),
            80
        );
    }

    #[test]
    fn production_private_semantic_helper_defers_proactive_conflict() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let scope = ReplyScope::Private(9_350_001);
                let initial = ConversationCoordinator::begin_incoming(scope).await;
                assert!(mark_active(initial.ticket).await);
                let outgoing = prepare_outgoing(
                    initial.ticket,
                    outgoing_fingerprint("proactive check-in"),
                    OutgoingSource::Proactive,
                )
                .await
                .expect("proactive output should prepare during semantic work");

                let refined =
                    admit_understood_private_turn(initial, &MessageUnderstanding::default(), false)
                        .await
                        .expect("ingress should remain current");

                assert_eq!(refined.decision, OutgoingExecutiveDecision::Defer);
                assert_eq!(
                    test_outgoing_state(outgoing).await,
                    Some(OutgoingState::Cancelled)
                );
                assert!(!is_current(initial.ticket).await);
            });
    }

    #[test]
    fn agent_task_commands_have_explicit_ids_and_boundaries() {
        assert_eq!(
            parse_agent_task_command("#群问答"),
            Some(AgentTaskCommand::List)
        );
        assert_eq!(
            parse_agent_task_command("#群问答状态 #42"),
            Some(AgentTaskCommand::Status(Some(42)))
        );
        assert_eq!(
            parse_agent_task_command("#取消群问答 42"),
            Some(AgentTaskCommand::Cancel(Some(42)))
        );
        assert_eq!(
            parse_agent_task_command("#取消群问答"),
            Some(AgentTaskCommand::Cancel(None))
        );
        assert_eq!(
            parse_agent_task_command("#群问答状态abc"),
            Some(AgentTaskCommand::Invalid)
        );
        assert_eq!(parse_agent_task_command("#群问答abc"), None);
    }

    #[test]
    fn pending_private_turns_do_not_merge_old_attachments_into_new_text() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let user_id = 9_200_002;
                PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
                queue_pending_private_message(
                    user_id,
                    "昵称".to_string(),
                    "第一条".to_string(),
                    vec![VisionImage {
                        url: "data:image/png;base64,AA==".to_string(),
                    }],
                    vec![301],
                    None,
                    MessageUnderstanding::default(),
                )
                .await;
                queue_pending_private_message(
                    user_id,
                    "昵称".to_string(),
                    "第二条".to_string(),
                    Vec::new(),
                    vec![302],
                    None,
                    MessageUnderstanding::default(),
                )
                .await;
                let mut pending = PENDING_PRIVATE_MESSAGES.lock().await;
                let queue = pending.get(&user_id).expect("应保留私聊队列");
                assert_eq!(queue.len(), 2);
                assert_eq!(queue[0].message, "第一条");
                assert_eq!(queue[0].message_ids, vec![301]);
                assert_eq!(queue[0].vision_images.len(), 1);
                assert_eq!(queue[1].message, "第二条");
                assert_eq!(queue[1].message_ids, vec![302]);
                assert!(queue[1].vision_images.is_empty());
                pending.remove(&user_id);
            });
    }

    #[test]
    fn stale_private_drainer_adopts_successor_and_preserves_fifo() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let user_id = 9_200_003;
                let scope = ReplyScope::Private(user_id);
                PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
                let completed = interrupt(scope).await;
                queue_pending_private_message(
                    user_id,
                    "昵称".to_string(),
                    "旧排队消息".to_string(),
                    Vec::new(),
                    vec![303],
                    None,
                    MessageUnderstanding::default(),
                )
                .await;

                let new_message_won = std::sync::Arc::new(kovi::tokio::sync::Notify::new());
                let new_task = {
                    let scope_lock = scope_mutex(scope);
                    let new_message_won = std::sync::Arc::clone(&new_message_won);
                    kovi::tokio::spawn(async move {
                        let _scope_guard = scope_lock.lock().await;
                        let ticket = interrupt_locked(scope).await;
                        new_message_won.notify_one();
                        ticket
                    })
                };
                new_message_won.notified().await;

                let drainer = kovi::tokio::spawn(async move {
                    take_pending_private_turn(
                        user_id,
                        completed,
                        WindowDrainWait::ForPendingAdmission,
                    )
                    .await
                });
                let new_ticket = new_task.await.expect("新消息任务应正常结束");
                let (pending, claimed_ticket) = drainer
                    .await
                    .expect("旧 drainer 应正常结束")
                    .expect("旧 drainer 应接管 successor 并领取 FIFO turn");
                assert_eq!(pending.message, "旧排队消息");
                assert_eq!(pending.message_ids, vec![303]);
                assert!(is_current(claimed_ticket).await);
                crate::model::finish(claimed_ticket).await;
                PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
                assert!(!is_current(new_ticket).await);
            });
    }

    #[test]
    fn private_watchdog_drain_never_waits_for_an_unresolved_admission() {
        // 看门狗与回合收尾的差别就在这个开关上：残留的 admission 会让"愿意等"的那条
        // 路卡到租约上限（180 秒），而整轮扫描一旦被超时取消，同轮其他私聊用户一起被
        // 跳过。群聊早就用 `WindowDrainWait::Never` 解决了，私聊这里是同一处理。
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let user_id = 9_200_006;
                let scope = ReplyScope::Private(user_id);
                PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
                let completed = interrupt(scope).await;
                assert!(mark_active(completed).await);
                let _blocker = ConversationCoordinator::begin_incoming(scope).await;
                queue_pending_private_message(
                    user_id,
                    "昵称".to_string(),
                    "看门狗不该等它".to_string(),
                    Vec::new(),
                    vec![406],
                    None,
                    MessageUnderstanding::default(),
                )
                .await;
                crate::model::finish(completed).await;

                let drained = kovi::tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    take_pending_private_turn(user_id, completed, WindowDrainWait::Never),
                )
                .await
                .expect("看门狗这一趟必须立刻返回，而不是等在途 admission");
                assert!(drained.is_none(), "领不到就该走，让下一轮再看");
                PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
            });
    }

    #[test]
    fn private_drainer_waits_for_unresolved_active_admission() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let user_id = 9_200_005;
                let scope = ReplyScope::Private(user_id);
                PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
                let completed = interrupt(scope).await;
                assert!(mark_active(completed).await);
                let blocker = ConversationCoordinator::begin_incoming(scope).await;
                queue_pending_private_message(
                    user_id,
                    "昵称".to_string(),
                    "应先处理的私聊消息".to_string(),
                    Vec::new(),
                    vec![405],
                    None,
                    MessageUnderstanding::default(),
                )
                .await;
                crate::model::finish(completed).await;

                let drainer = kovi::tokio::spawn(async move {
                    take_pending_private_turn(
                        user_id,
                        completed,
                        WindowDrainWait::ForPendingAdmission,
                    )
                    .await
                });
                kovi::tokio::task::yield_now().await;
                assert!(!drainer.is_finished());

                let refined = ConversationCoordinator::refine_current_incoming(
                    blocker,
                    ConversationCoordinator::context_for_understood_turn(
                        &MessageUnderstanding::default(),
                        true,
                        false,
                    ),
                )
                .await
                .expect("活动 admission 应保持当前");
                assert_eq!(refined.decision, OutgoingExecutiveDecision::Keep);

                let (pending, ticket) =
                    kovi::tokio::time::timeout(std::time::Duration::from_secs(1), drainer)
                        .await
                        .expect("drainer 应被 admission 释放唤醒")
                        .expect("drainer 任务应正常完成")
                        .expect("应领取原队首消息");
                assert_eq!(pending.message, "应先处理的私聊消息");
                assert_eq!(pending.message_ids, vec![405]);
                crate::model::finish(ticket).await;
                PENDING_PRIVATE_MESSAGES.lock().await.remove(&user_id);
            });
    }

    fn image(key: &str) -> ImageAttachment {
        ImageAttachment {
            key: key.to_string(),
            file: Some(format!("{key}.png")),
            url: None,
        }
    }

    #[test]
    fn generic_reference_uses_the_latest_message_while_description_keeps_candidates() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let user_id = 8_700_001;
                remember_private_images(
                    user_id,
                    41,
                    &[image("older-one"), image("older-two")],
                    "前一组",
                )
                .await;
                remember_private_images(user_id, 42, &[image("latest")], "最新一张").await;
                let recent = recent_private_images(user_id, &[]).await;

                let generic = select_recent_images(&recent, ImageReferenceIntent::Recent);
                assert_eq!(generic.len(), 1);
                assert_eq!(generic[0].message_id, 42);

                let described = select_recent_images(&recent, ImageReferenceIntent::Described);
                assert_eq!(described.len(), 3);
                assert_eq!(described[0].attachment.key, "latest");
                assert_eq!(described[1].attachment.key, "older-one");
                assert_eq!(described[2].attachment.key, "older-two");
            });
    }

    #[test]
    fn recent_image_context_keeps_candidate_order_and_asks_not_to_guess() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let user_id = 8_700_002;
                remember_private_images(user_id, 51, &[image("cat")], "猫在窗边").await;
                let recent = recent_private_images(user_id, &[]).await;
                let context = with_recent_image_context(
                    "我说的是有猫的那张",
                    &recent,
                    ImageReferenceIntent::Described,
                );
                assert!(context.contains("候选图片1"));
                assert!(context.contains("猫在窗边"));
                assert!(context.contains("不要猜"));
            });
    }
}
