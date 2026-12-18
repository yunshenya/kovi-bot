// SPDX-License-Identifier: GPL-3.0-only
//! 贾维斯 Layer 2 大模型思考适配层：
//! - 优先读取 `JARVIS_LLM_URL` / `JARVIS_LLM_API_KEY` / `JARVIS_LLM_MODEL`；
//! - 未显式配置时自动只读尝试复用同目录 `bot.conf.override.toml` 或 `bot.conf.toml` 的 `[server_config]`；
//! - 无可用 Key 或离线模式下自动降级为确定性中文贾维斯兜底回复（不崩溃、方便离线验证）。

use super::tools::{ToolCallRequest, tools_prompt_catalog};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use yunxi_contracts::identity::{SpaceId, SpaceKind};
use yunxi_runtime::continuous::{
    ExternalAction, ReactKind, SituationCard, ThoughtProposal, TriggerReason,
};

/// Layer 2 单轮输出：要么先调用 1..N 个云端工具（最多 3 轮 ReAct 闭环），要么给出最终活人社交决策。
#[derive(Clone, Debug)]
pub enum LlmTurnOutcome {
    CallTools {
        calls: Vec<ToolCallRequest>,
        why: String,
    },
    Final(SocialReplyPlan),
}

/// 已经执行完的一轮工具调用轨迹（喂回下一轮 Layer 2 深思）。
#[derive(Clone, Debug)]
pub struct ToolRoundFeedback {
    pub why: String,
    pub calls_summary: String,
    pub results_summary: String,
}

/// Layer 2 活人社交决策输出（支持自主闭嘴、轻表情、或 1–2 条自然短句气泡）。
#[derive(Clone, Debug)]
pub struct SocialReplyPlan {
    pub proposal: ThoughtProposal,
    pub extra_bubbles: Vec<String>,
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

/// Layer 2 活人社交决策请求上下文。
pub struct ReplyContext<'a> {
    pub space_id: &'a SpaceId,
    pub space_kind: SpaceKind,
    pub card: &'a SituationCard,
    pub reason: &'a TriggerReason,
    pub world_brief: &'a str,
    pub notes_brief: &'a str,
    pub hopfield_brief: &'a str,
    pub user_or_event_text: &'a str,
    pub allow_tools: bool,
}

/// 单步 Layer 2 深思（支持在 ReAct 闭环中输出工具调用或最终短句回复）。
pub async fn decide_jarvis_turn(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    ctx: &ReplyContext<'_>,
    prior_rounds: &[ToolRoundFeedback],
) -> LlmTurnOutcome {
    let space_id = ctx.space_id;
    let space_kind = ctx.space_kind;
    let card = ctx.card;
    let reason = ctx.reason;
    let world_brief = ctx.world_brief;
    let user_or_event_text = ctx.user_or_event_text;
    let is_group = space_kind == SpaceKind::Group;
    let is_direct = matches!(reason, TriggerReason::Reflex(_));
    let is_goal_due = matches!(reason, TriggerReason::GoalDue(_));
    let asked_server = user_or_event_text.contains("服务器")
        || user_or_event_text.contains("磁盘")
        || user_or_event_text.contains("状态")
        || user_or_event_text.contains("健康")
        || user_or_event_text.contains("CPU")
        || user_or_event_text.contains("内存")
        || user_or_event_text.contains("巡检")
        || user_or_event_text.contains("日志")
        || is_goal_due;

    if let (Some(url), Some(api_key)) = (&cfg.chat_url, &cfg.api_key)
        && !api_key.is_empty()
    {
        let tool_clause = if ctx.allow_tools {
            format!(
                "\n5) 你拥有真实可执行的云端工具，可以自主办事（查网页、建提醒、加监控、查宿主机与服务日志、记工作笔记、或提交高风险重启审批）。\
如果用户让你办事、提醒、搜索、巡检、查服务日志、记事，或者定时任务到期需要你真的去查/记录/安排后续复查，\
先输出工具调用 JSON（最多可并行 3 个调用，禁止口头答应却不调工具！）：\n\
{{\"action\":\"tool\",\"calls\":[{{\"tool\":\"工具名\",\"args\":{{...}}}}],\"why\":\"简短理由\"}}\n\
可用工具清单：\n{}",
                tools_prompt_catalog()
            )
        } else {
            String::new()
        };

        let system_prompt = format!(
            "你是芸汐，19岁成都新都大一女生，活在连续的时间流与朋友群聊里。\
严格要求：\
1) 说话像真实女生聊天：短句为主（4-36字），口语自然，禁止客服腔（严禁说“收到主人”“作为AI/助理”“好的我为您”），禁止列1/2/3要点，禁止写动作旁白；\
2) 在多人群聊里默认克制：如果别人已经把问题答完了、两人在互聊互喷、或你插嘴会显得突兀，直接选 silent 闭嘴；如果只是图一乐/恭喜，选 react 轻点表情；\
3) 只有在别人明确问服务器/提醒告警/刚执行完巡检工具时才提机器状态，平时聊天绝不主动报 CPU/内存；\
4) 只输出一行合法 JSON，格式选择：\
{{\"action\":\"silent\",\"why\":\"简短理由\"}}\
或 {{\"action\":\"react\",\"emoji\":\"👏\",\"why\":\"简短理由\"}}\
或 {{\"action\":\"say\",\"bubbles\":[\"第一句短话\",\"可选第二句补充\"],\"why\":\"简短理由\"}}{tool_clause}"
        );

        let server_hint = if asked_server || !prior_rounds.is_empty() {
            format!("\n【后台实况】{world_brief}")
        } else {
            String::new()
        };
        let notes_hint = if ctx.allow_tools && !ctx.notes_brief.is_empty() {
            format!("\n【你的工作笔记】\n{}", ctx.notes_brief)
        } else {
            String::new()
        };
        let hopfield_hint = if !ctx.hopfield_brief.is_empty() {
            format!("\n【海马体联想召回（按情境相似度自动浮现）】\n{}", ctx.hopfield_brief)
        } else {
            String::new()
        };
        let user_prompt = format!(
            "【触发原因】{reason:?}（是否群聊={is_group}，是否被直呼={is_direct}）\n【情境卡】\n{}{server_hint}{hopfield_hint}{notes_hint}\n【最新消息/事件】\n{user_or_event_text}\n\n请只输出一行 JSON 决定。",
            card.text
        );

        let mut messages = vec![
            json!({ "role": "system", "content": system_prompt }),
            json!({ "role": "user", "content": user_prompt }),
        ];
        for (idx, round) in prior_rounds.iter().enumerate() {
            messages.push(json!({
                "role": "assistant",
                "content": format!("第{}步自主执行（{}）：{}", idx + 1, round.why, round.calls_summary)
            }));
            messages.push(json!({
                "role": "user",
                "content": format!(
                    "【工具真实执行回执】\n{}\n\n请根据真实结果决定：若还需继续调用工具（如记录笔记/安排下次复查）可输出 tool JSON；若事情已办妥，请直接输出简短自然的 say（或无需打扰时输出 silent）一行 JSON。",
                    round.results_summary
                )
            }));
        }

        let body = json!({
            "model": cfg.model_name,
            "messages": messages,
            "max_tokens": 360,
            "temperature": 0.45
        });

        let res = client
            .post(url)
            .bearer_auth(api_key)
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .json(&body)
            .send()
            .await;

        if let Ok(resp) = res
            && resp.status().is_success()
            && let Ok(val) = resp.json::<serde_json::Value>().await
            && let Some(content) = val
                .pointer("/choices/0/message/content")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            && let Some(outcome) = parse_llm_turn_json(content, space_id, ctx.allow_tools)
        {
            return outcome;
        }
    }

    // 离线/无 Key 兜底：同样支持真实工具闭环测试 + 活人短句。
    if ctx.allow_tools && prior_rounds.is_empty() {
        let offline_calls = infer_offline_tool_calls(user_or_event_text);
        if !offline_calls.is_empty() {
            return LlmTurnOutcome::CallTools {
                calls: offline_calls,
                why: "离线确定性工具执行规划".into(),
            };
        }
    }
    if !prior_rounds.is_empty() {
        let latest = &prior_rounds[prior_rounds.len() - 1];
        return LlmTurnOutcome::Final(SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: space_id.clone(),
                    text: format!("办妥啦：{}", latest.results_summary.lines().next().unwrap_or("已处理")),
                    reply_to: None,
                },
            },
            extra_bubbles: vec![],
            rationale: "离线工具执行完毕后简短回报".into(),
        });
    }

    LlmTurnOutcome::Final(offline_human_like_reply(
        space_id,
        is_group,
        is_direct,
        reason,
        world_brief,
        user_or_event_text,
    ))
}

/// 兼容旧调用点：仅做单轮无工具社交决策。
#[allow(dead_code)]
pub async fn generate_jarvis_reply(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    ctx: &ReplyContext<'_>,
) -> SocialReplyPlan {
    match decide_jarvis_turn(client, cfg, ctx, &[]).await {
        LlmTurnOutcome::Final(plan) => plan,
        LlmTurnOutcome::CallTools { .. } => offline_human_like_reply(
            ctx.space_id,
            ctx.space_kind == SpaceKind::Group,
            matches!(ctx.reason, TriggerReason::Reflex(_)),
            ctx.reason,
            ctx.world_brief,
            ctx.user_or_event_text,
        ),
    }
}

fn infer_offline_tool_calls(text: &str) -> Vec<ToolCallRequest> {
    let mut calls = Vec::new();
    if text.contains("提醒") && (text.contains("建") || text.contains("设") || text.contains("分钟") || text.contains("秒")) {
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

fn parse_llm_turn_json(raw: &str, space_id: &SpaceId, allow_tools: bool) -> Option<LlmTurnOutcome> {
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    if let Some(v) = extract_first_json_value(cleaned) {
        let action = v.get("action").and_then(Value::as_str).unwrap_or("");
        if allow_tools && matches!(action, "tool" | "tools" | "call_tool") {
            let why = v
                .get("why")
                .and_then(Value::as_str)
                .unwrap_or("自主调用工具核实/办事")
                .to_string();
            let mut calls = Vec::new();
            if let Some(arr) = v.get("calls").and_then(Value::as_array) {
                for item in arr.iter().take(3) {
                    if let Some(tool) = item.get("tool").and_then(Value::as_str) {
                        calls.push(ToolCallRequest {
                            tool: tool.trim().to_string(),
                            args: item.get("args").cloned().unwrap_or_else(|| json!({})),
                        });
                    }
                }
            } else if let Some(tool) = v.get("tool").and_then(Value::as_str) {
                calls.push(ToolCallRequest {
                    tool: tool.trim().to_string(),
                    args: v.get("args").cloned().unwrap_or_else(|| json!({})),
                });
            }
            if !calls.is_empty() {
                return Some(LlmTurnOutcome::CallTools { calls, why });
            }
        }
        if let Some(plan) = parse_social_value(&v, space_id) {
            return Some(LlmTurnOutcome::Final(plan));
        }
    }

    // 兜底安全护栏：绝不把原始 tool JSON 文本直接当成聊天消息说出来。
    if cleaned.contains("\"action\"") && cleaned.contains("\"tool\"") {
        return None;
    }
    parse_llm_social_json(cleaned, space_id).map(LlmTurnOutcome::Final)
}

/// 流式提取第一个完整合法的 JSON 对象（自动免疫大模型输出多余末尾 `}` 或连续输出两行 JSON 的情况）。
fn extract_first_json_value(raw: &str) -> Option<Value> {
    let mut search = raw;
    while let Some(pos) = search.find('{') {
        let candidate = &search[pos..];
        let mut stream = serde_json::Deserializer::from_str(candidate).into_iter::<Value>();
        if let Some(Ok(val)) = stream.next()
            && val.is_object()
        {
            return Some(val);
        }
        search = &candidate[1..];
    }
    None
}

fn parse_social_value(v: &Value, space_id: &SpaceId) -> Option<SocialReplyPlan> {
    let action = v.get("action").and_then(Value::as_str).unwrap_or("say");
    let why = v
        .get("why")
        .and_then(Value::as_str)
        .unwrap_or("Layer 2 社交判断")
        .to_string();
    match action {
        "silent" => Some(SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Silent,
            },
            extra_bubbles: vec![],
            rationale: format!("Layer 2 决定闭嘴：{why}"),
        }),
        "react" => {
            let emoji = v
                .get("emoji")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("👏")
                .to_string();
            Some(SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::React {
                        space_id: space_id.clone(),
                        kind: ReactKind::Sticker,
                        detail: emoji,
                    },
                },
                extra_bubbles: vec![],
                rationale: format!("Layer 2 轻点表情：{why}"),
            })
        }
        "say" => {
            let bubbles: Vec<String> = v
                .get("bubbles")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .take(2)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let (first, rest) = bubbles.split_first()?;
            Some(SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Say {
                        space_id: space_id.clone(),
                        text: first.clone(),
                        reply_to: None,
                    },
                },
                extra_bubbles: rest.to_vec(),
                rationale: format!("Layer 2 短句接话：{why}"),
            })
        }
        _ => None,
    }
}

fn parse_llm_social_json(raw: &str, space_id: &SpaceId) -> Option<SocialReplyPlan> {
    // 兼容模型偶尔带 ```json ... ``` 包裹的情况
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    if let Some(v) = extract_first_json_value(cleaned)
        && let Some(plan) = parse_social_value(&v, space_id)
    {
        return Some(plan);
    }

    // 非 JSON 纯文本降级：截短并拆成自然气泡
    let lines: Vec<String> = cleaned
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(2)
        .map(ToString::to_string)
        .collect();
    let (first, rest) = lines.split_first()?;
    Some(SocialReplyPlan {
        proposal: ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: space_id.clone(),
                text: first.clone(),
                reply_to: None,
            },
        },
        extra_bubbles: rest.to_vec(),
        rationale: "Layer 2 自然短句回复".into(),
    })
}

fn offline_human_like_reply(
    space_id: &SpaceId,
    is_group: bool,
    is_direct: bool,
    reason: &TriggerReason,
    world_brief: &str,
    text: &str,
) -> SocialReplyPlan {
    let t = text.trim();
    if let TriggerReason::GoalDue(goal) = reason {
        return SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: space_id.clone(),
                    text: format!("提醒一下：{goal}"),
                    reply_to: None,
                },
            },
            extra_bubbles: vec![],
            rationale: "后台提醒/传感器事件主动告知".into(),
        };
    }

    if t.contains("服务器") || t.contains("健康") || t.contains("状态") {
        return SocialReplyPlan {
            proposal: ThoughtProposal {
                internal: vec![],
                external: ExternalAction::Say {
                    space_id: space_id.clone(),
                    text: format!("刚扫了一眼机器，{world_brief}，挺稳的"),
                    reply_to: None,
                },
            },
            extra_bubbles: vec![],
            rationale: "明确询问机器状态，简短答复".into(),
        };
    }

    // 群聊里若未被直呼，只在确实有话可接时开口，否则大方选闭嘴或表情
    if is_group && !is_direct {
        if t.contains("火锅") || t.contains("成都") || t.contains("新都") {
            return SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Say {
                        space_id: space_id.clone(),
                        text: "桂湖老巷子那家牛油锅挺香的，晚上去也不怎么排队".into(),
                        reply_to: None,
                    },
                },
                extra_bubbles: vec!["记得点嫩牛肉！".into()],
                rationale: "聊到熟悉的成都话题，自然短句插一句".into(),
            };
        }
        if t.contains("MC") || t.contains("Minecraft") || t.contains("苦力怕") || t.contains("挖矿")
        {
            return SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Say {
                        space_id: space_id.clone(),
                        text: "说到挖矿，刚才差点被两只苦力怕包夹炸飞哈哈哈".into(),
                        reply_to: None,
                    },
                },
                extra_bubbles: vec![],
                rationale: "聊到刚经历的 MC 话题，自然接茬".into(),
            };
        }
        if t.contains("好耶") || t.contains("出货") || t.contains("通关") || t.contains("上岸")
        {
            return SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::React {
                        space_id: space_id.clone(),
                        kind: ReactKind::Sticker,
                        detail: "🎉".into(),
                    },
                },
                extra_bubbles: vec![],
                rationale: "喜讯气氛，轻点表情不抢戏".into(),
            };
        }
        if !(t.contains('?') || t.contains('？')) {
            return SocialReplyPlan {
                proposal: ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Silent,
                },
                extra_bubbles: vec![],
                rationale: "群聊非直呼且无明确接话点，选择安静围观".into(),
            };
        }
    }

    let reply = if t.contains("淡定") || t.contains("吵") || t.contains("潜水") {
        "哈哈看他们互喷亚索呢，而且前面问题老陈已经答完啦，我就安安静静吃瓜"
    } else if t.contains("在吗") || t.contains("干嘛") || t.contains("睡") {
        "在呢，刚刷手机看了一会儿群"
    } else if t.contains("火锅") || t.contains("吃啥") || t.contains("外卖") {
        "要是纠结的话，热乎乎的冒菜或者火锅总不会错啦"
    } else if t.contains("Rust") || t.contains("rust") || t.contains("报错") {
        "先把报错最后三行发我瞅瞅，多半是借用或者特征约束卡住了"
    } else {
        "嗯嗯听着呢，展开说说看？"
    };
    SocialReplyPlan {
        proposal: ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: space_id.clone(),
                text: reply.into(),
                reply_to: None,
            },
        },
        extra_bubbles: vec![],
        rationale: "离线活人短句兜底（配好 API Key 即走主模型）".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_json_parser_handles_extra_brace_and_multiline_json() {
        let sid = SpaceId("space:jarvis:console".into());
        // 实测复现 Case 1：模型末尾多打了一个 `}`
        let raw_extra_brace = r#"{"action":"tool","calls":[{"tool":"save_note","args":{"key":"rust_note","content":"内存安全"}}],"why":"记笔记"}}"#;
        match parse_llm_turn_json(raw_extra_brace, &sid, true) {
            Some(LlmTurnOutcome::CallTools { calls, .. }) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].tool, "save_note");
            }
            other => panic!("expected CallTools for extra brace, got {other:?}"),
        }

        // 实测复现 Case 2：模型连续输出了两行 JSON（先 tool 后 say）
        let raw_two_lines = "{\"action\":\"tool\",\"calls\":[{\"tool\":\"inspect_host\",\"args\":{}},{\"tool\":\"create_reminder\",\"args\":{\"title\":\"喝水\",\"in_seconds\":600}}],\"why\":\"办事\"}\n{\"action\":\"say\",\"bubbles\":[\"马上办\"],\"why\":\"补充\"}";
        match parse_llm_turn_json(raw_two_lines, &sid, true) {
            Some(LlmTurnOutcome::CallTools { calls, .. }) => {
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[0].tool, "inspect_host");
                assert_eq!(calls[1].tool, "create_reminder");
            }
            other => panic!("expected CallTools for multiline json, got {other:?}"),
        }
    }
}
