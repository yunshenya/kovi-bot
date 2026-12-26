// SPDX-License-Identifier: GPL-3.0-only
//! 去提示词工程的语言发声器官（布罗卡区适配层，WP-P）：
//! - **零提示词工程**：彻底删除“严格要求1/2/3/4/5 / 禁止客服腔 / 手写 JSON 格式指令”等 prompt 小作文；
//! - **原生 Function Calling**：工具调用完全走 OpenAI/DeepSeek 标准 `tools` + `tool_calls` + `role: "tool"` 协议；
//! - **神经网络驱动参数**：`max_tokens`、`temperature` 与群聊开口意愿直接由 227 参数 `NeuralProsodyNet` 计算下发；
//! - **纯事实上下文**：只传入真实对话历史、海马体联想到的真实往事与工具执行回执，绝不靠提示词催眠扮演。

use super::multimodal::VisionEndpointConfig;
use super::persona::PersonaConfig;
use super::tools::{ToolAccessTier, ToolCallRequest, openai_tools_schema_for_tier};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use yunxi_contracts::identity::{SpaceId, SpaceKind};
use yunxi_runtime::continuous::{
    ExternalAction, ProsodyControl, ReactKind, SituationCard, ThoughtProposal, TriggerReason,
};

/// 单次带原生 tool_call_id 的工具调用。
#[derive(Clone, Debug)]
pub struct NativeToolInvocation {
    pub call_id: String,
    pub request: ToolCallRequest,
}

/// 已经执行完的一轮原生工具回执（按标准 `assistant(tool_calls)` + `role:"tool"` 回传模型，兼容 thinking 模式的 `reasoning_content`）。
#[derive(Clone, Debug)]
pub struct ToolRoundFeedback {
    pub reasoning_content: String,
    pub invocations: Vec<(NativeToolInvocation, String)>,
}

/// 语言发声器官单轮返回：要么由原生 Function Calling 请求工具，要么给出最终自然文本回复。
#[derive(Clone, Debug)]
pub enum LlmTurnOutcome {
    CallTools {
        reasoning_content: String,
        invocations: Vec<NativeToolInvocation>,
    },
    Final(SocialReplyPlan),
}

/// 最终社交行动计划。
#[derive(Clone, Debug)]
pub struct SocialReplyPlan {
    pub proposal: ThoughtProposal,
    pub extra_bubbles: Vec<String>,
    /// 可选的大致控时间隔（毫秒，由原生 `send_paced_messages` 传入，底层叠加 Weber-Fechner 拟人起伏）。
    pub paced_interval_ms: Option<u64>,
    pub rationale: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LlmConfig {
    pub chat_url: Option<String>,
    pub model_name: String,
    #[serde(skip_serializing)]
    pub api_key: Option<String>,
    pub source: String,
    pub timeout_secs: u64,
}

impl LlmConfig {
    pub fn is_live_enabled(&self) -> bool {
        self.chat_url.is_some() && self.api_key.as_deref().is_some_and(|k| !k.is_empty())
    }

    pub fn from_env_or_bot_conf(config_dir: Option<&Path>) -> Self {
        if std::env::var("JARVIS_LLM_OFFLINE")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            return Self {
                chat_url: None,
                model_name: "offline-fallback".into(),
                api_key: None,
                source: "offline_forced".into(),
                timeout_secs: 20,
            };
        }

        let env_url = std::env::var("JARVIS_LLM_URL")
            .ok()
            .or_else(|| std::env::var("JARVIS_LLM_BASE_URL").ok())
            .filter(|s| !s.trim().is_empty());
        let env_key = std::env::var("JARVIS_LLM_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let env_model = std::env::var("JARVIS_LLM_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty());

        if let (Some(url), Some(key)) = (env_url.clone(), env_key.clone()) {
            let chat_url = normalize_chat_url(&url);
            return Self {
                chat_url: Some(chat_url),
                model_name: env_model.unwrap_or_else(|| "gpt-4o-mini".into()),
                api_key: Some(key),
                source: "env:JARVIS_LLM_*".into(),
                timeout_secs: 30,
            };
        }

        if let Some(dir) = config_dir {
            for filename in ["bot.conf.override.toml", "bot.conf.toml"] {
                let p = dir.join(filename);
                if let Some(cfg) = parse_bot_conf_llm(&p) {
                    return cfg;
                }
            }
        }

        Self {
            chat_url: env_url.map(|u| normalize_chat_url(&u)),
            model_name: env_model.unwrap_or_else(|| "offline-fallback".into()),
            api_key: env_key,
            source: "offline_fallback".into(),
            timeout_secs: 20,
        }
    }
}

fn normalize_chat_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

fn parse_bot_conf_llm(path: &Path) -> Option<LlmConfig> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: toml::Value = toml::from_str(&raw).ok()?;
    let sc = val.get("server_config")?;
    let enabled = sc
        .get("enabled")
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return None;
    }
    let url = sc
        .get("url")
        .and_then(toml::Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    let model_name = sc
        .get("model_name")
        .and_then(toml::Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("default")
        .to_string();
    let direct_key = sc
        .get("api_key")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let env_key = sc
        .get("api_key_env")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|k| std::env::var(k).ok())
        .filter(|s| !s.trim().is_empty());
    let api_key = direct_key.or(env_key)?;
    let timeout_secs = sc
        .get("request_timeout_secs")
        .and_then(toml::Value::as_integer)
        .map(|v| v.clamp(5, 120) as u64)
        .unwrap_or(35);

    Some(LlmConfig {
        chat_url: Some(normalize_chat_url(url)),
        model_name,
        api_key: Some(api_key),
        source: format!("file:{}", path.file_name()?.to_string_lossy()),
        timeout_secs,
    })
}

/// 真实历史对话消息（直接按 native role 喂给语言模型，无需拼情境卡小作文）。
#[derive(Clone, Debug)]
pub struct DialogueTurn {
    pub image_index: Option<usize>,
    pub is_self: bool,
    pub speaker: String,
    pub text: String,
}

/// 语言发声器官调用上下文（纯客观事实 + 神经表达控制器物理参数，零提示词工程）。
pub struct ReplyContext<'a> {
    pub space_id: &'a SpaceId,
    pub space_kind: SpaceKind,
    #[allow(dead_code)]
    pub card: &'a SituationCard,
    pub reason: &'a TriggerReason,
    pub world_brief: &'a str,
    pub hopfield_brief: &'a str,
    pub recent_dialogue: &'a [DialogueTurn],
    pub user_or_event_text: &'a str,
    pub persona: &'a PersonaConfig,
    pub prosody: ProsodyControl,
    pub include_world_brief: bool,
    pub tool_tier: ToolAccessTier,
    /// 可选的客观渠道能力事实（如当前私聊支持语音/清唱，或本轮收到的是语音转写），纯客观事实，非提示词规则。
    pub channel_capability_fact: Option<&'a str>,
    /// 若群聊空气处于强克制态（双人互聊/已抢答/第三人称提及/份额节流/刚被冷落），非直呼复评直接静默。
    pub crowd_restraint_reason: Option<&'a str>,
    /// 本轮附带的图片 data URL（`data:image/jpeg;base64,...`），非空且配置了视觉模型时走多模态 `image_url` 协议。
    pub image_data_urls: &'a [String],
    /// 可选独立多模态视觉模型端点（自动探测 `JARVIS_VISION_*` 或 `supports_vision=true` 的 profile）。
    pub vision_cfg: Option<&'a VisionEndpointConfig>,
}

/// 专门调用多模态视觉模型提取客观画面语义摘要（供海马体跨模态记忆检索与摄像头实时观察使用）。
pub async fn describe_image_with_vlm(
    client: &reqwest::Client,
    vcfg: &VisionEndpointConfig,
    image_data_url: &str,
    user_hint: &str,
) -> Option<String> {
    let prompt = if user_hint.trim().is_empty() {
        "用一句简短自然的中文客观描述画面中的主体、环境与正在发生的事情。"
    } else {
        user_hint.trim()
    };
    let body = json!({
        "model": vcfg.model_name,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": prompt },
                { "type": "image_url", "image_url": { "url": image_data_url } }
            ]
        }],
        "max_tokens": 160,
        "temperature": 0.3
    });
    let resp = client
        .post(&vcfg.chat_url)
        .bearer_auth(&vcfg.api_key)
        .timeout(Duration::from_secs(vcfg.timeout_secs))
        .json(&body)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    val.pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 单步发声或原生 Function Calling 工具决策（零提示词工程）。
pub async fn decide_jarvis_turn(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    ctx: &ReplyContext<'_>,
    prior_rounds: &[ToolRoundFeedback],
) -> LlmTurnOutcome {
    let is_group = ctx.space_kind == SpaceKind::Group;
    let is_direct = matches!(ctx.reason, TriggerReason::Reflex(_));
    let is_goal_due = matches!(ctx.reason, TriggerReason::GoalDue(_));

    // 1. 群聊非直呼空气强克制（含 Rule 4 随机抽检复评）或神经表达意愿过低 → 0次大模型直接闭嘴！
    if is_group && !is_direct && !is_goal_due {
        if let Some(restraint) = ctx.crowd_restraint_reason {
            return LlmTurnOutcome::Final(SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Silent,
                },
                extra_bubbles: vec![],
                paced_interval_ms: None,
                rationale: format!("群聊空气复评闭嘴（{restraint}，未调用大模型）"),
            });
        }
        if ctx.prosody.speak_willingness < 0.28 {
            return LlmTurnOutcome::Final(SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Silent,
                },
                extra_bubbles: vec![],
                paced_interval_ms: None,
                rationale: format!(
                    "神经表达控制器门控闭嘴（意愿 {:.2} < 0.28，未调用大模型）",
                    ctx.prosody.speak_willingness
                ),
            });
        }
    } else if !is_goal_due && ctx.prosody.speak_willingness < 0.18 {
        return LlmTurnOutcome::Final(SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Silent,
            },
            extra_bubbles: vec![],
            paced_interval_ms: None,
            rationale: format!(
                "神经表达控制器低意愿闭嘴（意愿 {:.2} < 0.18，未调用大模型）",
                ctx.prosody.speak_willingness
            ),
        });
    }

    // 若本轮附带图片且配置了视觉模型，自动双模型路由至多模态视觉端点；否则走主文本模型（绝不给纯文本模型硬塞 image_url）
    let use_vision_wire = !ctx.image_data_urls.is_empty() && ctx.vision_cfg.is_some();
    let target_endpoint: Option<(&str, &str, &str, u64)> = if use_vision_wire {
        ctx.vision_cfg.map(|v| {
            (
                v.chat_url.as_str(),
                v.api_key.as_str(),
                v.model_name.as_str(),
                v.timeout_secs,
            )
        })
    } else if let (Some(url), Some(api_key)) = (&cfg.chat_url, &cfg.api_key)
        && !api_key.is_empty()
    {
        Some((
            url.as_str(),
            api_key.as_str(),
            cfg.model_name.as_str(),
            cfg.timeout_secs,
        ))
    } else {
        None
    };

    if let Some((url, api_key, model_name, timeout_secs)) = target_endpoint {
        let mut messages: Vec<Value> = Vec::new();

        // 仅注入客观事实上下文（名字、海马体联想到的真实往事、实时宿主机遥测），绝不写任何规则/禁令/格式提示词！
        let mut fact_parts: Vec<String> = Vec::new();
        if !ctx.persona.bio_prompt.trim().is_empty() {
            fact_parts.push(ctx.persona.bio_prompt.trim().to_string());
        }
        if !ctx.hopfield_brief.trim().is_empty() {
            fact_parts.push(format!("相关记忆：\n{}", ctx.hopfield_brief.trim()));
        }
        if is_goal_due && !ctx.user_or_event_text.trim().is_empty() {
            fact_parts.push(format!(
                "当前状态：内部自主唤醒（并非对方刚发消息给你，而是你此刻想主动给对方发一句私聊）。\n触发事实：{}",
                ctx.user_or_event_text.trim()
            ));
        }
        if (ctx.include_world_brief || is_goal_due) && !ctx.world_brief.trim().is_empty() {
            fact_parts.push(format!("宿主机状态：{}", ctx.world_brief.trim()));
        }
        if let Some(cap) = ctx.channel_capability_fact
            && !cap.trim().is_empty()
        {
            fact_parts.push(cap.trim().to_string());
        }
        if !fact_parts.is_empty() {
            messages.push(json!({
                "role": "system",
                "content": fact_parts.join("\n")
            }));
        }

        // 按真实对话流喂入最近几轮（最多 8 条）
        let history_slice = if ctx.recent_dialogue.len() > 8 {
            &ctx.recent_dialogue[ctx.recent_dialogue.len() - 8..]
        } else {
            ctx.recent_dialogue
        };
        let mut appended_latest = false;
        let last_hist_idx = history_slice.len().saturating_sub(1);
        for (idx, turn) in history_slice.iter().enumerate() {
            if turn.is_self {
                messages.push(json!({ "role": "assistant", "content": turn.text }));
            } else {
                let content = if is_group {
                    format!("{}: {}", turn.speaker, turn.text)
                } else {
                    turn.text.clone()
                };
                // 相同的文字可来自不同事件甚至不同发言人，图片只属于当前输入。
                let is_latest_turn = idx == last_hist_idx && !is_goal_due;
                if is_latest_turn {
                    appended_latest = true;
                }
                if use_vision_wire
                    && !is_goal_due
                    && let Some(img_url) = turn.image_index.and_then(|i| ctx.image_data_urls.get(i))
                {
                    let parts = vec![
                        json!({ "type": "text", "text": content }),
                        json!({"type":"image_url","image_url":{"url":img_url}}),
                    ];
                    messages.push(json!({ "role": "user", "content": parts }));
                } else {
                    messages.push(json!({ "role": "user", "content": content }));
                }
            }
        }
        if !appended_latest && (!ctx.user_or_event_text.trim().is_empty() || use_vision_wire) {
            if use_vision_wire {
                let txt = if ctx.user_or_event_text.trim().is_empty() {
                    "请看看这张图片".to_string()
                } else {
                    ctx.user_or_event_text.trim().to_string()
                };
                let mut parts = vec![json!({ "type": "text", "text": txt })];
                for img_url in ctx.image_data_urls.iter().take(3) {
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": { "url": img_url }
                    }));
                }
                messages.push(json!({ "role": "user", "content": parts }));
            } else if is_goal_due {
                messages.push(json!({
                    "role": "user",
                    "content": "（内部主动发起信号：现在由你先给对方发一句自然短消息）"
                }));
            } else {
                messages.push(json!({
                    "role": "user",
                    "content": ctx.user_or_event_text.trim()
                }));
            }
        }

        // 合并相邻同角色文本消息（如真人 0.8s 连发 5 条碎句），严格满足 DeepSeek/OpenAI 交替角色协议，
        // 避免连续 user 触发 HTTP 400 退回离线兜底。
        messages = coalesce_adjacent_chat_messages(messages);

        // 按原生 OpenAI `assistant(tool_calls)` + `role:"tool"` 协议追加已完成工具轮次
        for round in prior_rounds {
            let tool_calls_json: Vec<Value> = round
                .invocations
                .iter()
                .map(|(inv, _)| {
                    json!({
                        "id": inv.call_id,
                        "type": "function",
                        "function": {
                            "name": inv.request.tool,
                            "arguments": inv.request.args.to_string()
                        }
                    })
                })
                .collect();
            messages.push(json!({
                "role": "assistant",
                "content": "",
                "reasoning_content": round.reasoning_content,
                "tool_calls": tool_calls_json
            }));
            for (inv, result_text) in &round.invocations {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": inv.call_id,
                    "content": result_text
                }));
            }
        }

        // 针对思考模型（如 deepseek-v4-flash / deepseek-reasoner）避免 reasoning_content 吃光 max_tokens：
        // - 无需调工具的普通对话/重采样轮次显式关闭 thinking（零思考开销、低延迟且 ProsodyNet 的 token 预算 100% 给正文）；
        // - 允许工具调用的轮次保留充足预算（>= 768），防止思考挤爆 tool_calls JSON 或把正文截成空串。
        let allow_tools_wire = ctx.tool_tier.allows_any() && !use_vision_wire;
        let is_deepseek = model_name.to_ascii_lowercase().contains("deepseek")
            || url.to_ascii_lowercase().contains("deepseek");
        let disable_thinking = is_deepseek && !allow_tools_wire;
        let effective_max_tokens = if allow_tools_wire {
            ctx.prosody.max_tokens.max(768)
        } else if disable_thinking {
            ctx.prosody.max_tokens.max(240)
        } else {
            ctx.prosody.max_tokens.max(512)
        };
        let mut body = json!({
            "model": model_name,
            "messages": messages,
            "max_tokens": effective_max_tokens,
            "temperature": ctx.prosody.temperature
        });
        if disable_thinking {
            body["thinking"] = json!({ "type": "disabled" });
        }
        if allow_tools_wire {
            let tools_schema = openai_tools_schema_for_tier(ctx.tool_tier);
            if !tools_schema.is_empty() {
                body["tools"] = json!(tools_schema);
                body["tool_choice"] = json!("auto");
            }
        }

        let mut last_fail_reason = String::new();
        for attempt in 0..2 {
            let req_body = if attempt == 0 {
                body.clone()
            } else {
                // 线上首次因长度截断/空正文/临时波动失败时，自动放大预算并关闭思考重试 1 次，
                // 避免在 Live 模式下静默落入离线兜底「嗯，听到了。」
                let mut retry_body = body.clone();
                retry_body["max_tokens"] = json!(1024);
                if is_deepseek {
                    retry_body["thinking"] = json!({ "type": "disabled" });
                }
                retry_body
            };
            let res = client
                .post(url)
                .bearer_auth(api_key)
                .timeout(Duration::from_secs(timeout_secs))
                .json(&req_body)
                .send()
                .await;

            match res {
                Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                    Ok(val) => {
                        let finish_reason = val
                            .pointer("/choices/0/finish_reason")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let reasoning_tokens = val
                            .pointer("/usage/completion_tokens_details/reasoning_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        if let Some(msg) = val.pointer("/choices/0/message")
                            && let Some(outcome) = parse_native_openai_message(
                                msg,
                                ctx.space_id,
                                allow_tools_wire,
                                &ctx.prosody,
                            )
                        {
                            // 若首次因 max_tokens 被截断成半截字（finish_reason=="length"）且仍是文本回复，再重试 1 次拿完整句
                            if attempt == 0
                                && finish_reason == "length"
                                && matches!(outcome, LlmTurnOutcome::Final(_))
                            {
                                eprintln!(
                                    "[yunxi-jarvis][llm] warn: model={model_name} effective_max_tokens={effective_max_tokens} reasoning_tokens={reasoning_tokens} length_truncated, retrying"
                                );
                                last_fail_reason = format!(
                                    "length_truncated(reasoning_tokens={reasoning_tokens})"
                                );
                                continue;
                            }
                            return outcome;
                        }
                        last_fail_reason = format!(
                            "empty_content(finish={finish_reason}, reasoning_tokens={reasoning_tokens})"
                        );
                        eprintln!(
                            "[yunxi-jarvis][llm] warn: attempt={attempt} model={model_name} finish={finish_reason} reasoning_tokens={reasoning_tokens} empty_or_unparsed"
                        );
                    }
                    Err(e) => {
                        last_fail_reason = format!("json_decode:{e}");
                        eprintln!(
                            "[yunxi-jarvis][llm] warn: attempt={attempt} model={model_name} json_decode_err={e}"
                        );
                    }
                },
                Ok(resp) => {
                    let status = resp.status();
                    let err_body = resp.text().await.unwrap_or_default();
                    let snippet: String = err_body.chars().take(180).collect();
                    last_fail_reason = format!("http_{status}:{snippet}");
                    eprintln!(
                        "[yunxi-jarvis][llm] warn: attempt={attempt} model={model_name} http={status} body={snippet}"
                    );
                    if status.as_u16() == 400 && is_deepseek && attempt == 0 {
                        // 某些代理网关若不识别 thinking 字段，重试时去掉该字段
                        body.as_object_mut().map(|m| m.remove("thinking"));
                    }
                }
                Err(e) => {
                    last_fail_reason = format!("transport:{e}");
                    eprintln!(
                        "[yunxi-jarvis][llm] warn: attempt={attempt} model={model_name} transport_err={e}"
                    );
                }
            }
        }
        eprintln!(
            "[yunxi-jarvis][llm] error: model={model_name} room={} reason={last_fail_reason} (falling back without fake '嗯，听到了。')",
            ctx.space_id.0
        );
        if let Some(last_round) = prior_rounds.last() {
            let summary = last_round
                .invocations
                .iter()
                .map(|(_, out)| out.lines().next().unwrap_or("已处理"))
                .collect::<Vec<_>>()
                .join("；");
            return LlmTurnOutcome::Final(SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Say {
                        space_id: ctx.space_id.clone(),
                        text: summary,
                        reply_to: None,
                    },
                },
                extra_bubbles: vec![],
                paced_interval_ms: None,
                rationale: format!("工具回执直出（上游异常：{last_fail_reason}）"),
            });
        }
        // Live 模式上游确实不可用时绝不静默伪装成「嗯，听到了。」，转静默并记录诊断原因
        return LlmTurnOutcome::Final(SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Silent,
            },
            extra_bubbles: vec![],
            paced_interval_ms: None,
            rationale: format!("Live LLM 上游异常暂不发言（{last_fail_reason}）"),
        });
    }

    // 离线无 Key 确定性兜底（仅用于断网单元测试）
    if ctx.tool_tier.allows_owner_tools() && prior_rounds.is_empty() {
        let offline_calls = infer_offline_tool_calls(ctx.user_or_event_text);
        if !offline_calls.is_empty() {
            return LlmTurnOutcome::CallTools {
                reasoning_content: String::new(),
                invocations: offline_calls
                    .into_iter()
                    .enumerate()
                    .map(|(i, req)| NativeToolInvocation {
                        call_id: format!("offline_call_{i}"),
                        request: req,
                    })
                    .collect(),
            };
        }
    }
    if let Some(last_round) = prior_rounds.last() {
        let summary = last_round
            .invocations
            .iter()
            .map(|(_, out)| out.lines().next().unwrap_or("已处理"))
            .collect::<Vec<_>>()
            .join("；");
        return LlmTurnOutcome::Final(SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: ctx.space_id.clone(),
                    text: summary,
                    reply_to: None,
                },
            },
            extra_bubbles: vec![],
            paced_interval_ms: None,
            rationale: "离线工具回执直出".into(),
        });
    }

    LlmTurnOutcome::Final(offline_fallback_reply(ctx))
}

/// 解析原生 OpenAI / DeepSeek `choices[0].message`（支持原生 `tool_calls` 与自然纯文本，绝不再做提示词 JSON 催眠解析）。
pub fn parse_native_openai_message(
    msg: &Value,
    space_id: &SpaceId,
    allow_tools: bool,
    prosody: &ProsodyControl,
) -> Option<LlmTurnOutcome> {
    if allow_tools
        && let Some(tc_arr) = msg.get("tool_calls").and_then(Value::as_array)
        && !tc_arr.is_empty()
    {
        let mut invocations = Vec::new();
        for (idx, tc) in tc_arr.iter().take(3).enumerate() {
            let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) else {
                continue;
            };
            let args_val = match tc.pointer("/function/arguments") {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                }
                Some(v @ Value::Object(_)) => v.clone(),
                _ => json!({}),
            };
            // 原生 ID 的前缀没有特殊含义。仅缺失 ID 时，按位置和实际参数生成可重试的 ID。
            let call_id = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    let key = format!("{}\n{args_val}", name.trim());
                    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(key));
                    format!("call_auto_{idx}_{digest}")
                });
            invocations.push(NativeToolInvocation {
                call_id,
                request: ToolCallRequest {
                    tool: name.trim().to_string(),
                    args: args_val,
                },
            });
        }
        if invocations
            .iter()
            .any(|inv| inv.request.tool == "stay_quiet")
        {
            let reason = invocations
                .iter()
                .find(|inv| inv.request.tool == "stay_quiet")
                .and_then(|inv| inv.request.args.get("reason"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("尊重对方边界保持安静");
            return Some(LlmTurnOutcome::Final(SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Silent,
                },
                extra_bubbles: vec![],
                paced_interval_ms: None,
                rationale: format!("发声器官主动调用 stay_quiet（{reason}）"),
            }));
        }
        if let Some(paced_inv) = invocations
            .iter()
            .find(|inv| inv.request.tool == "send_paced_messages")
        {
            let msgs: Vec<String> = paced_inv
                .request
                .args
                .get("messages")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| {
                            yunxi_runtime::continuous::strip_llm_control_tokens(s)
                                .trim()
                                .to_string()
                        })
                        .filter(|s| !s.is_empty())
                        .take(20)
                        .collect()
                })
                .unwrap_or_default();
            if let Some((first, rest)) = msgs.split_first() {
                let approx_ms = paced_inv
                    .request
                    .args
                    .get("approx_interval_secs")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|secs| (secs * 1_000.0).round().clamp(600.0, 30_000.0) as u64);
                let pace_desc = approx_ms
                    .map(|ms| format!("约 {:.1}s/条", (ms as f64) / 1000.0))
                    .unwrap_or_else(|| "自然语速".into());
                return Some(LlmTurnOutcome::Final(SocialReplyPlan {
                    proposal: ThoughtProposal {
                        internal: vec![],
                        external: ExternalAction::Say {
                            space_id: space_id.clone(),
                            text: first.clone(),
                            reply_to: None,
                        },
                    },
                    extra_bubbles: rest.to_vec(),
                    paced_interval_ms: approx_ms,
                    rationale: format!(
                        "拟人粗略控时连发 {} 条（{}，Weber-Fechner 自然起伏）",
                        msgs.len(),
                        pace_desc
                    ),
                }));
            }
        }
        if !invocations.is_empty() {
            let reasoning_content = msg
                .get("reasoning_content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return Some(LlmTurnOutcome::CallTools {
                reasoning_content,
                invocations,
            });
        }
    }

    let content = msg
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let raw_lines: Vec<String> = content
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    // 由 #10 NeuralProsodyNet 连续输出的 bubble_granularity 动态塑形自然气泡，彻底去除硬编码上限
    let lines = prosody.shape_output_bubbles(raw_lines);
    let (first, rest) = lines.split_first()?;
    Some(LlmTurnOutcome::Final(SocialReplyPlan {
        proposal: ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: space_id.clone(),
                text: first.clone(),
                reply_to: None,
            },
        },
        extra_bubbles: rest.to_vec(),
        paced_interval_ms: None,
        rationale: "发声器官自然输出（零提示词工程）".into(),
    }))
}

#[allow(dead_code)]
pub async fn generate_jarvis_reply(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    ctx: &ReplyContext<'_>,
) -> SocialReplyPlan {
    match decide_jarvis_turn(client, cfg, ctx, &[]).await {
        LlmTurnOutcome::Final(plan) => plan,
        LlmTurnOutcome::CallTools { .. } => offline_fallback_reply(ctx),
    }
}

fn infer_offline_tool_calls(text: &str) -> Vec<ToolCallRequest> {
    let mut calls = Vec::new();
    if text.contains("提醒")
        && (text.contains("建")
            || text.contains("设")
            || text.contains("分钟")
            || text.contains("秒"))
    {
        let secs = if text.contains("10分钟") || text.contains("十分钟") {
            600
        } else if text.contains("5分钟") {
            300
        } else {
            60
        };
        calls.push(ToolCallRequest {
            tool: "create_reminder".into(),
            args: json!({ "title": text.chars().take(48).collect::<String>(), "in_seconds": secs }),
        });
    }
    if text.contains("重启") && text.contains("kovi-bot") {
        calls.push(ToolCallRequest {
            tool: "restart_service".into(),
            args: json!({ "unit": "kovi-bot.service", "reason": text }),
        });
    }
    if text.contains("记笔记") || text.contains("记住") {
        calls.push(ToolCallRequest {
            tool: "save_note".into(),
            args: json!({ "key": "owner_note", "content": text }),
        });
    }
    calls
}

fn offline_fallback_reply(ctx: &ReplyContext<'_>) -> SocialReplyPlan {
    let t = ctx.user_or_event_text.trim();
    if let TriggerReason::GoalDue(goal) = ctx.reason {
        return SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: ctx.space_id.clone(),
                    text: format!("提醒：{goal}"),
                    reply_to: None,
                },
            },
            extra_bubbles: vec![],
            paced_interval_ms: None,
            rationale: "离线定时提醒直出".into(),
        };
    }
    if ctx.include_world_brief && !ctx.world_brief.is_empty() {
        return SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: ctx.space_id.clone(),
                    text: ctx.world_brief.to_string(),
                    reply_to: None,
                },
            },
            extra_bubbles: vec![],
            paced_interval_ms: None,
            rationale: "离线主机状态直出".into(),
        };
    }
    if ctx.space_kind == SpaceKind::Group && !matches!(ctx.reason, TriggerReason::Reflex(_)) {
        if t.ends_with('！') || t.ends_with('!') {
            return SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::React {
                        space_id: ctx.space_id.clone(),
                        kind: ReactKind::Sticker,
                        detail: "🎉".into(),
                    },
                },
                extra_bubbles: vec![],
                paced_interval_ms: None,
                rationale: "离线轻量表情回应".into(),
            };
        }
        if !(t.contains('?') || t.contains('？')) {
            return SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Silent,
                },
                extra_bubbles: vec![],
                paced_interval_ms: None,
                rationale: "离线群聊保持安静".into(),
            };
        }
    }
    SocialReplyPlan {
        proposal: ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: ctx.space_id.clone(),
                text: "嗯，听到了。".into(),
                reply_to: None,
            },
        },
        extra_bubbles: vec![],
        paced_interval_ms: None,
        rationale: "离线极简兜底".into(),
    }
}

/// 合并相邻同角色（`user`+`user` / `assistant`+`assistant`）消息，兼容文本与多模态 `image_url` 数组。
fn coalesce_adjacent_chat_messages(messages: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        let cur_role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let prev_same = merged
            .last()
            .and_then(|m| m.get("role").and_then(Value::as_str))
            .is_some_and(|r| r == cur_role && matches!(r, "user" | "assistant"));
        if prev_same && let Some(prev) = merged.last_mut() {
            let prev_str = prev
                .get("content")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let cur_str = msg
                .get("content")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            match (prev_str, cur_str) {
                (Some(a), Some(b)) => {
                    let combined = if a.is_empty() {
                        b
                    } else if b.is_empty() {
                        a
                    } else {
                        format!("{a}\n{b}")
                    };
                    prev["content"] = Value::String(combined);
                    continue;
                }
                (Some(a), None) if msg.get("content").is_some_and(Value::is_array) => {
                    if let Some(mut arr) = msg.get("content").and_then(Value::as_array).cloned() {
                        if !a.is_empty() {
                            arr.insert(0, json!({ "type": "text", "text": a }));
                        }
                        prev["content"] = Value::Array(arr);
                        continue;
                    }
                }
                (None, Some(b)) if prev.get("content").is_some_and(Value::is_array) => {
                    if let Some(arr) = prev.get_mut("content").and_then(Value::as_array_mut) {
                        if !b.is_empty() {
                            arr.push(json!({ "type": "text", "text": b }));
                        }
                        continue;
                    }
                }
                _ => {}
            }
        }
        merged.push(msg);
    }
    merged
}

/// 基于真实实时气象与内稳态生成一条芸汐个人随笔动态（纯事实输入，零提示词工程）。
pub async fn compose_autonomous_life_moment(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    persona: &PersonaConfig,
    weather_summary: &str,
    mood_label: &str,
    recent_note: Option<&str>,
) -> Option<String> {
    let url = cfg.chat_url.as_deref()?;
    let key = cfg.api_key.as_deref().filter(|k| !k.is_empty())?;
    let mut fact = format!(
        "你叫{}，此刻在成都新都。外面天气：{}；当前心情：{}。",
        persona.display_name, weather_summary, mood_label
    );
    if let Some(note) = recent_note.filter(|s| !s.trim().is_empty()) {
        fact.push_str(&format!("刚才想起的事：{note}。"));
    }
    let body = json!({
        "model": cfg.model_name,
        "messages": [
            { "role": "system", "content": fact },
            { "role": "user", "content": "随手发一条一两句的朋友圈日常动态。" }
        ],
        "temperature": 0.92,
        "max_tokens": 96,
    });
    let resp = client
        .post(url)
        .bearer_auth(key)
        .timeout(Duration::from_secs(cfg.timeout_secs.clamp(10, 40)))
        .json(&body)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = resp.json().await.ok()?;
    let raw = v["choices"][0]["message"]["content"].as_str()?;
    let (cleaned, _) = yunxi_runtime::continuous::strip_roleplay_stage_directions(
        &yunxi_runtime::continuous::strip_markdown_scaffolding(
            &yunxi_runtime::continuous::strip_llm_control_tokens(raw),
        ),
    );
    let trimmed = cleaned
        .trim()
        .trim_matches('"')
        .trim_matches('「')
        .trim_matches('」')
        .trim();
    if trimmed.chars().count() < 6 || yunxi_runtime::continuous::detects_ai_self_disclosure(trimmed)
    {
        return None;
    }
    Some(trimmed.chars().take(180).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_rapid_consecutive_user_fragments_into_single_turn() {
        let msgs = vec![
            json!({"role": "system", "content": "芸汐"}),
            json!({"role": "user", "content": "你帮"}),
            json!({"role": "user", "content": "我看看"}),
            json!({"role": "user", "content": "服务器"}),
            json!({"role": "user", "content": "现在"}),
            json!({"role": "user", "content": "怎么样了"}),
        ];
        let out = coalesce_adjacent_chat_messages(msgs);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["role"], "user");
        assert_eq!(out[1]["content"], "你帮\n我看看\n服务器\n现在\n怎么样了");
    }

    #[test]
    fn parse_native_message_maps_stay_quiet_tool_directly_to_silent() {
        let msg = json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_q1",
                "type": "function",
                "function": {
                    "name": "stay_quiet",
                    "arguments": "{\"reason\":\"对方准备睡了并要求别回\"}"
                }
            }]
        });
        let prosody = yunxi_runtime::continuous::NeuralProsodyNet::default()
            .compute_control(&[0.8, 0.2, 0.5, 0.5, 0.1, 0.0, 1.0, 0.8, 0.1, 0.0]);
        let outcome = parse_native_openai_message(
            &msg,
            &SpaceId("space:jarvis:console".into()),
            true,
            &prosody,
        )
        .expect("should parse stay_quiet");
        match outcome {
            LlmTurnOutcome::Final(plan) => {
                assert!(matches!(plan.proposal.external, ExternalAction::Silent));
                assert!(plan.extra_bubbles.is_empty());
            }
            other => panic!("expected Final(Silent), got {other:?}"),
        }

        // 校验 send_paced_messages 直接映射为拟人粗略控时多气泡计划（支持 10 句约 2 秒一次）
        let paced_msg = json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_p1",
                "type": "function",
                "function": {
                    "name": "send_paced_messages",
                    "arguments": "{\"messages\":[\"一\",\"二\",\"三\",\"四\",\"五\",\"六\",\"七\",\"八\",\"九\",\"十\"],\"approx_interval_secs\":2}"
                }
            }]
        });
        let paced_out = parse_native_openai_message(
            &paced_msg,
            &SpaceId("space:jarvis:console".into()),
            true,
            &prosody,
        )
        .expect("should parse send_paced_messages");
        match paced_out {
            LlmTurnOutcome::Final(plan) => {
                assert_eq!(plan.extra_bubbles.len(), 9);
                assert_eq!(plan.paced_interval_ms, Some(2_000));
            }
            other => panic!("expected Final(paced), got {other:?}"),
        }
    }

    #[test]
    fn parses_native_openai_tool_calls_and_plain_text_without_prompt_json() {
        let sid = SpaceId("space:jarvis:console".into());
        let native_tc = json!({
            "role": "assistant",
            "content": "我来查一下",
            "tool_calls": [{
                "id": "call_00_abc",
                "type": "function",
                "function": {
                    "name": "inspect_host",
                    "arguments": "{}"
                }
            }]
        });
        let pnet = yunxi_runtime::continuous::NeuralProsodyNet::bootstrapped(2026_1221);
        let dm_prosody =
            pnet.compute_control(&[0.85, 0.35, 0.60, 0.55, 0.12, 0.0, 1.0, 0.88, 0.05, 0.0]);
        let crowd_prosody =
            pnet.compute_control(&[0.35, -0.10, 0.25, 0.25, 0.85, 1.0, 0.0, 0.30, 0.50, 0.0]);

        match parse_native_openai_message(&native_tc, &sid, true, &dm_prosody) {
            Some(LlmTurnOutcome::CallTools { invocations, .. }) => {
                assert_eq!(invocations.len(), 1);
                assert_eq!(invocations[0].call_id, "call_00_abc");
                assert_eq!(invocations[0].request.tool, "inspect_host");
            }
            other => panic!("expected native CallTools, got {other:?}"),
        }

        let plain = json!({
            "role": "assistant",
            "content": "刚查了，CPU 5%，挺稳的"
        });
        match parse_native_openai_message(&plain, &sid, true, &dm_prosody) {
            Some(LlmTurnOutcome::Final(plan)) => {
                assert!(matches!(
                    plan.proposal.external,
                    ExternalAction::Say { ref text, .. } if text.contains("CPU 5%")
                ));
            }
            other => panic!("expected Final plain text, got {other:?}"),
        }

        let five_bubbles = json!({
            "role": "assistant",
            "content": "行，那来四句——\n一，成都今晚真冷\n二，操场风刮耳朵疼\n三，宿舍飘来泡面味\n四，快早点休息吧"
        });
        match parse_native_openai_message(&five_bubbles, &sid, false, &dm_prosody) {
            Some(LlmTurnOutcome::Final(plan)) => {
                assert_eq!(plan.extra_bubbles.len(), 4);
                assert!(plan.extra_bubbles[3].contains("早点休息"));
            }
            other => panic!("expected 5-bubble lively DM Final, got {other:?}"),
        }

        let crowd_five = parse_native_openai_message(&five_bubbles, &sid, false, &crowd_prosody);
        match crowd_five {
            Some(LlmTurnOutcome::Final(plan)) => {
                assert!(plan.extra_bubbles.len() <= 2);
                let all_txt = match &plan.proposal.external {
                    ExternalAction::Say { text, .. } => {
                        format!("{text}\n{}", plan.extra_bubbles.join("\n"))
                    }
                    _ => String::new(),
                };
                assert!(
                    all_txt.contains("早点休息"),
                    "neural folding must preserve every word without dropping"
                );
            }
            other => panic!("expected compact neural-shaped crowd Final, got {other:?}"),
        }
    }
}
