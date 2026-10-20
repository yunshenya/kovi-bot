//! 模型调用边界。

use super::interrupt::ReplyTicket;
use super::memory_query::{
    interruptible_model_call_with_native_tools,
    interruptible_model_call_with_native_tools_and_plain_style,
    interruptible_model_call_with_plain_style_context,
    interruptible_model_call_with_plain_style_context_allow_empty,
    interruptible_model_call_without_reply_guidance, params_model_with_tool_access,
};
use super::reply::ReplyTurn;
use super::thinking::ThinkingReporter;
use super::tool_access::ToolExecutionContext;
use super::utils::{BotMemory, ModelPayload};
use crate::vision::VisionImage;
use serde_json::Value;
use std::sync::Arc;

/// 所有需要工具访问的主回复都经过这个网关，便于统一超时、计量和审计。
pub(crate) struct ModelGateway;

/// 一次与回合解耦的模型调用的两种收场。
pub(crate) enum DetachedOutcome {
    /// 模型给出了正文（可能仍认不出协议词，那是调用方的事）。
    Answer(BotMemory),
    /// 模型服务报错。正文是内部错误信封，不是她的判断。
    ModelError(BotMemory),
}

impl ModelGateway {
    /// Complete a tightly scoped protocol repair without appending the style
    /// guidance used by normal chat replies.
    pub(crate) async fn complete_without_tools_or_reply_guidance(
        messages: &mut [BotMemory],
        reply_ticket: ReplyTicket,
        max_output_tokens: Option<u32>,
        vision_images: &[VisionImage],
        progress: Option<Arc<ThinkingReporter>>,
    ) -> Option<BotMemory> {
        interruptible_model_call_without_reply_guidance(
            messages,
            reply_ticket,
            max_output_tokens,
            vision_images,
            progress,
        )
        .await
    }

    /// **与回合解耦的一次调用**：没有 `ReplyTicket`，所以它既不会打断任何一轮，
    /// 也不会被任何一轮打断。
    ///
    /// 给"旁路读数"用——第 3 步的 shadow 提问要在**被门挡下的回合**上问一句
    /// "你会不会开口"，而那些回合根本没有 ticket（模型从未被叫起来）。
    ///
    /// 代价说清楚：**它不参与中断语义**，所以调用方必须自己保证这条读数的结果
    /// 只被记录、不被投递。当前唯一调用方是 shadow（见 `yunxi::decision_shadow_ask`）。
    pub(crate) async fn complete_detached(
        messages: &mut [BotMemory],
        max_output_tokens: u32,
    ) -> Option<BotMemory> {
        match Self::complete_detached_outcome(messages, max_output_tokens).await {
            DetachedOutcome::Answer(response) => Some(response),
            DetachedOutcome::ModelError(_) => None,
        }
    }

    /// 与 [`Self::complete_detached`] 同一次调用，但把模型报错和正常正文分开。
    ///
    /// `complete_detached` 把报错收成 `None`，调用方分不清「传输没给出正文」和
    /// 「模型服务报错」。shadow 提问要后一种单独记账，并在报错期间停止消耗限额。
    pub(crate) async fn complete_detached_outcome(
        messages: &mut [BotMemory],
        max_output_tokens: u32,
    ) -> DetachedOutcome {
        // 旁路调用也记一份前缀读数（键是常量：它的"上一轮"就是上一次同类调用）。
        // 为什么值得记：这类调用**比会话轮多得多**（线上实测 13 分钟 9 次 vs 会话轮个位数），
        // 而它们每轮重拼提示词——能不能吃到前缀直接决定账单，而这条线此前完全没有读数。
        super::prompt_prefix::record_prompt_prefix(
            super::prompt_prefix::AUXILIARY_PROMPT_KEY,
            messages,
            false,
        );
        // **温度 0**（`..._at_probe_temperature`）：这条读数量的是"她的判断"，
        // 不是"模型这一次掷出什么"。真机实测 0.7 上问五遍，6 个上下文里 4 个会翻（§9.85）。
        let response = super::utils::params_model_without_reply_guidance_at_probe_temperature(
            messages,
            Some(max_output_tokens),
            &[],
            None,
            None,
        )
        .await;
        if super::utils::is_model_error_response(&response.content) {
            DetachedOutcome::ModelError(response)
        } else {
            DetachedOutcome::Answer(response)
        }
    }

    /// Complete a visible plain-text turn with host-owned persona/state
    /// context, without exposing the legacy reply/action envelope.
    pub(crate) async fn complete_without_tools_with_plain_style_context(
        messages: &mut [BotMemory],
        reply_ticket: ReplyTicket,
        max_output_tokens: Option<u32>,
        vision_images: &[VisionImage],
        progress: Option<Arc<ThinkingReporter>>,
    ) -> Option<BotMemory> {
        interruptible_model_call_with_plain_style_context(
            messages,
            reply_ticket,
            max_output_tokens,
            vision_images,
            progress,
        )
        .await
    }

    pub(crate) async fn complete_without_tools_with_plain_style_context_allow_empty(
        messages: &mut [BotMemory],
        reply_ticket: ReplyTicket,
        max_output_tokens: Option<u32>,
        vision_images: &[VisionImage],
        progress: Option<Arc<ThinkingReporter>>,
    ) -> Option<BotMemory> {
        interruptible_model_call_with_plain_style_context_allow_empty(
            messages,
            reply_ticket,
            max_output_tokens,
            vision_images,
            progress,
        )
        .await
    }

    /// 主回复：正文 + 模型通过 `reply_action` 工具提交的结构化动作。
    ///
    /// 返回 [`ReplyTurn`] 而不是裸文本，是因为结构化动作只能在工具参数里，不能再从
    /// 正文里解析（AGENTS.md 第 7 条）。调用方拿到的正文语义与以前一致。
    pub(crate) async fn complete(
        messages: &mut [BotMemory],
        tool_context: ToolExecutionContext,
        reply_ticket: ReplyTicket,
        max_output_tokens: Option<u32>,
        vision_images: &[VisionImage],
        progress: Option<Arc<ThinkingReporter>>,
    ) -> ReplyTurn {
        params_model_with_tool_access(
            messages,
            tool_context,
            reply_ticket,
            max_output_tokens,
            vision_images,
            progress,
        )
        .await
    }

    /// 原生 function-calling + 普通可见回合的语气上下文。
    ///
    /// 用于"普通回复回合也要能调一个小工具"的场景（目前是 `sticker.list`）：调用方不必
    /// 为了拿工具而放弃 `generate_plain_style_context` 那份语气参考。
    pub(crate) async fn complete_with_native_tools_and_plain_style(
        messages: &mut [BotMemory],
        extra_wire: &[Value],
        tool_specs: &[Value],
        reply_ticket: ReplyTicket,
        max_output_tokens: Option<u32>,
        vision_images: &[VisionImage],
        progress: Option<Arc<ThinkingReporter>>,
    ) -> Option<ModelPayload> {
        interruptible_model_call_with_native_tools_and_plain_style(
            messages,
            extra_wire,
            tool_specs,
            reply_ticket,
            max_output_tokens,
            vision_images,
            progress,
        )
        .await
    }

    /// 原生 function-calling：一次可中断的模型请求，带工具声明与宿主累积的
    /// wire 历史，返回结构化载荷。模型通过 provider 的 tool_calls 通道提出
    /// 工具调用，而不是在正文里写文本协议。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn complete_with_native_tools(
        messages: &mut [BotMemory],
        extra_wire: &[Value],
        tool_specs: &[Value],
        reply_ticket: ReplyTicket,
        max_output_tokens: Option<u32>,
        vision_images: &[VisionImage],
        progress: Option<Arc<ThinkingReporter>>,
    ) -> Option<ModelPayload> {
        interruptible_model_call_with_native_tools(
            messages,
            extra_wire,
            tool_specs,
            reply_ticket,
            max_output_tokens,
            vision_images,
            progress,
        )
        .await
    }
}
