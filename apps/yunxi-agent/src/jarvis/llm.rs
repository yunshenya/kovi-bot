// SPDX-License-Identifier: GPL-3.0-only
//! 贾维斯 Layer 2 大模型思考适配层：
//! - 优先读取 `JARVIS_LLM_URL` / `JARVIS_LLM_API_KEY` / `JARVIS_LLM_MODEL`；
//! - 未显式配置时自动只读尝试复用同目录 `bot.conf.override.toml` 或 `bot.conf.toml` 的 `[server_config]`；
//! - 无可用 Key 或离线模式下自动降级为确定性中文贾维斯兜底回复（不崩溃、方便离线验证）。

use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::time::Duration;
use yunxi_contracts::identity::SpaceId;
use yunxi_runtime::continuous::{ExternalAction, SituationCard, ThoughtProposal, TriggerReason};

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

/// 针对单次 Layer 2 深思调用 OpenAI 兼容端点，失败或离线时优雅回退。
pub async fn generate_jarvis_reply(
    client: &reqwest::Client,
    cfg: &LlmConfig,
    space_id: &SpaceId,
    card: &SituationCard,
    reason: &TriggerReason,
    world_brief: &str,
    user_or_event_text: &str,
) -> (ThoughtProposal, bool) {
    if let (Some(url), Some(api_key)) = (&cfg.chat_url, &cfg.api_key)
        && !api_key.is_empty()
    {
        let system_prompt = "你是芸汐，运行在主人服务器上的常驻个人助理（类似贾维斯），性格温柔机灵、务实干练、回复简洁自然。你会直接结合服务器实况与极简情境卡汇报重点，不废话、不编造未观测到的数据。";
        let user_prompt = format!(
            "【触发原因】{reason:?}\n【当前服务器实况】\n{world_brief}\n【情境卡】\n{}\n【最新输入/事件】\n{user_or_event_text}\n\n请用自然简短的中文直接回复主人（1-4句即可）。",
            card.text
        );
        let body = json!({
            "model": cfg.model_name,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ],
            "max_tokens": 320,
            "temperature": 0.5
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
        {
            return (
                ThoughtProposal {
                    internal: vec![],
                    external: ExternalAction::Say {
                        space_id: space_id.clone(),
                        text: content.to_string(),
                        reply_to: None,
                    },
                },
                true,
            );
        }
    }

    // 离线/降级模式：清晰汇报当前世界状态与指令响应。
    let fallback_text = match reason {
        TriggerReason::GoalDue(_) => {
            format!(
                "主人，有个后台事件需要你留意：{user_or_event_text}。（当前实况：{world_brief}）"
            )
        }
        _ => {
            let trimmed = user_or_event_text.trim();
            if trimmed.contains("状态") || trimmed.contains("服务器") || trimmed.contains("健康")
            {
                format!(
                    "收到，主机实况已核对：{world_brief}。目前持续值守中，有异常我会第一时间提醒你。"
                )
            } else {
                format!(
                    "收到主人消息「{trimmed}」。当前服务器实况：{world_brief}。（离线兜底模式；配置 JARVIS_LLM_API_KEY 或 bot.conf.toml 即可接通主大模型）"
                )
            }
        }
    };
    (
        ThoughtProposal {
            internal: vec![],
            external: ExternalAction::Say {
                space_id: space_id.clone(),
                text: fallback_text,
                reply_to: None,
            },
        },
        false,
    )
}
