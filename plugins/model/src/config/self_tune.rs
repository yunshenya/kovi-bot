//! 模型可以提议修改的配置键。
//!
//! 白名单写死在这里，缺省拒绝。不读运行时配置来扩大范围：模型改不了这张表。
//! 只收布尔和整数（或 `null` 表示从覆盖文件里删掉该键）。文本一律拒绝，
//! 这样提示词、密钥、命令行塞不进来。

use serde_json::Value;
use std::collections::BTreeMap;

/// 一次提案最多几个键。再多就该走管理端，而不是让模型改一整段。
pub(crate) const MAX_CHANGES: usize = 8;

/// 确认码本身的有效期不在白名单里，模型不能把自己的确认窗拉长。
pub(crate) const PROPOSAL_TTL_SECS: u64 = 10 * 60;

struct TuneKey {
    path: &'static str,
    kind: TuneKind,
}

enum TuneKind {
    Bool,
    Int { min: u64, max: u64 },
}

/// 窄域调参。分段注释只为了读这张表；匹配按完整路径，不按前缀放行。
const KEYS: &[TuneKey] = &[
    // 回复节奏
    TuneKey {
        path: "reply_pacing.enabled",
        kind: TuneKind::Bool,
    },
    TuneKey {
        path: "reply_pacing.read_ms",
        kind: TuneKind::Int {
            min: 0,
            max: 30_000,
        },
    },
    TuneKey {
        path: "reply_pacing.read_ms_per_100_chars",
        kind: TuneKind::Int {
            min: 0,
            max: 10_000,
        },
    },
    TuneKey {
        path: "reply_pacing.type_ms_per_char",
        kind: TuneKind::Int { min: 0, max: 1_000 },
    },
    TuneKey {
        path: "reply_pacing.min_ms",
        kind: TuneKind::Int {
            min: 1,
            max: 30_000,
        },
    },
    TuneKey {
        path: "reply_pacing.max_ms",
        kind: TuneKind::Int {
            min: 1,
            max: 30_000,
        },
    },
    TuneKey {
        path: "reply_pacing.input_status",
        kind: TuneKind::Bool,
    },
    TuneKey {
        path: "reply_pacing.input_status_refresh_ms",
        kind: TuneKind::Int {
            min: 500,
            max: 10_000,
        },
    },
    // 入站合并的节奏和长度
    TuneKey {
        path: "message_batch.enabled",
        kind: TuneKind::Bool,
    },
    TuneKey {
        path: "message_batch.complete_delay_ms",
        kind: TuneKind::Int {
            min: 1,
            max: 60_000,
        },
    },
    TuneKey {
        path: "message_batch.normal_delay_ms",
        kind: TuneKind::Int {
            min: 1,
            max: 60_000,
        },
    },
    TuneKey {
        path: "message_batch.incomplete_delay_ms",
        kind: TuneKind::Int {
            min: 1,
            max: 60_000,
        },
    },
    TuneKey {
        path: "message_batch.max_wait_ms",
        kind: TuneKind::Int {
            min: 1,
            max: 60_000,
        },
    },
    TuneKey {
        path: "message_batch.max_parts",
        kind: TuneKind::Int { min: 2, max: 20 },
    },
    TuneKey {
        path: "message_batch.max_chars",
        kind: TuneKind::Int {
            min: 50,
            max: 5_000,
        },
    },
    // 短画像预算。人格和场景提示词不在这里。
    TuneKey {
        path: "prompt.portrait_enabled",
        kind: TuneKind::Bool,
    },
    TuneKey {
        path: "prompt.portrait_max_requirement_lines",
        kind: TuneKind::Int {
            min: 1,
            max: yunxi_core::MAX_PERSON_PROFILE_FACTS as u64,
        },
    },
    TuneKey {
        path: "prompt.portrait_max_line_chars",
        kind: TuneKind::Int { min: 16, max: 200 },
    },
    TuneKey {
        path: "prompt.portrait_max_chars",
        kind: TuneKind::Int {
            min: 16,
            max: 2_000,
        },
    },
    // 高风险 QQ 动作的单次同意窗。确认码自己的 TTL 不是这些键。
    TuneKey {
        path: "consent.group_message_ttl_secs",
        kind: TuneKind::Int {
            min: 30,
            max: 3_600,
        },
    },
    TuneKey {
        path: "consent.private_message_ttl_secs",
        kind: TuneKind::Int {
            min: 30,
            max: 3_600,
        },
    },
    TuneKey {
        path: "consent.call_ttl_secs",
        kind: TuneKind::Int {
            min: 30,
            max: 3_600,
        },
    },
    // 心情句子进提示词之前的闸
    TuneKey {
        path: "mood.baseline_min_confidence",
        kind: TuneKind::Int { min: 0, max: 100 },
    },
    TuneKey {
        path: "mood.injection_gates_enabled",
        kind: TuneKind::Bool,
    },
    TuneKey {
        path: "mood.injection_min_confidence",
        kind: TuneKind::Int { min: 0, max: 100 },
    },
    TuneKey {
        path: "mood.injection_min_intensity_delta",
        kind: TuneKind::Int { min: 1, max: 100 },
    },
    TuneKey {
        path: "mood.injection_min_dimension_delta",
        kind: TuneKind::Int { min: 1, max: 100 },
    },
    TuneKey {
        path: "mood.injection_daily_cap",
        kind: TuneKind::Int { min: 1, max: 48 },
    },
    // 回复长度
    TuneKey {
        path: "qq_voice.max_chars",
        kind: TuneKind::Int { min: 1, max: 300 },
    },
    TuneKey {
        path: "qq_call.max_reply_chars",
        kind: TuneKind::Int { min: 1, max: 500 },
    },
    TuneKey {
        path: "group_interjection.group_max_output_tokens",
        kind: TuneKind::Int { min: 16, max: 400 },
    },
    TuneKey {
        path: "group_interjection.interjection_max_output_tokens",
        kind: TuneKind::Int { min: 16, max: 400 },
    },
];

/// 宿主执行面。即使将来有人把它们写进 [`KEYS`]，这里仍然拒绝。
const HOST_EXECUTION_PREFIXES: &[&str] = &["world_sensors.sensors", "tools.mcp_servers"];

#[cfg(test)]
pub(crate) fn paths() -> impl Iterator<Item = &'static str> {
    KEYS.iter().map(|key| key.path)
}

/// 把模型给的键值收成白名单里的规范值。任一键不合法，整份提案都不收。
pub(crate) fn normalize(
    changes: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, String> {
    if changes.is_empty() {
        return Err("没有要修改的字段".to_string());
    }
    if changes.len() > MAX_CHANGES {
        return Err(format!("一次最多改 {MAX_CHANGES} 个键"));
    }
    let mut normalized = BTreeMap::new();
    for (key, value) in changes {
        if is_host_execution(key) {
            return Err(format!("`{key}` 会在宿主上执行命令，不能自调，也没有写入"));
        }
        let Some(spec) = KEYS.iter().find(|spec| spec.path == key) else {
            return Err(format!("`{key}` 不在自调白名单里，不能提议，也没有写入"));
        };
        normalized.insert(key.clone(), canonicalize(spec, value)?);
    }
    Ok(normalized)
}

fn is_host_execution(key: &str) -> bool {
    HOST_EXECUTION_PREFIXES.iter().any(|prefix| {
        key == *prefix
            || key.starts_with(&format!("{prefix}."))
            || key.starts_with(&format!("{prefix}["))
    })
}

fn canonicalize(spec: &TuneKey, value: &Value) -> Result<Value, String> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    match spec.kind {
        TuneKind::Bool => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| format!("`{}` 只接受布尔或 null，不能写入文本或其他类型", spec.path)),
        TuneKind::Int { min, max } => {
            let number = integer_value(value).ok_or_else(|| {
                format!("`{}` 只接受整数或 null，不能写入文本或其他类型", spec.path)
            })?;
            if !(min..=max).contains(&number) {
                return Err(format!(
                    "`{}` 必须在 {min} 到 {max} 之间（收到 {number}）",
                    spec.path
                ));
            }
            Ok(Value::from(number))
        }
    }
}

fn integer_value(value: &Value) -> Option<u64> {
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    if let Some(number) = value.as_i64()
        && number >= 0
    {
        return u64::try_from(number).ok();
    }
    let float = value.as_f64()?;
    if !float.is_finite() || float < 0.0 || float.fract() != 0.0 {
        return None;
    }
    Some(float as u64)
}

#[cfg(test)]
mod tests {
    use super::{normalize, paths};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    fn one(key: &str, value: Value) -> BTreeMap<String, Value> {
        let mut changes = BTreeMap::new();
        changes.insert(key.to_string(), value);
        changes
    }

    #[test]
    fn prompt_secrets_and_host_execution_are_not_tunable() {
        for key in [
            "prompt.system_prompt",
            "prompt.private_prompt",
            "prompt.persona",
            "server_config.api_key",
            "server_config.url",
            "admin.token",
            "tools.mcp_servers",
            "tools.mcp_servers.0.command",
            "world_sensors.sensors",
            "world_sensors.sensors.0.command",
            "bot.conf.toml",
            "bot.conf.override.toml",
        ] {
            let error = normalize(&one(key, json!("nope"))).expect_err(key);
            assert!(
                error.contains("没有写入"),
                "{key} 应被拒绝且说明没写入: {error}"
            );
        }
        let listed: Vec<&str> = paths().collect();
        for path in &listed {
            for fragment in [
                "system_prompt",
                "private_prompt",
                "persona",
                "api_key",
                "secret",
                "mcp",
                "sensor",
                "access_list",
                "access_token",
                ".token",
            ] {
                assert!(
                    !path.contains(fragment),
                    "白名单不该出现高危片段 {fragment}：{path}"
                );
            }
            if path.starts_with("prompt.") {
                assert!(
                    path.starts_with("prompt.portrait_"),
                    "prompt 段只允许短画像预算: {path}"
                );
            }
        }
        assert!(listed.contains(&"reply_pacing.max_ms"));
        assert!(listed.contains(&"consent.call_ttl_secs"));
        assert!(listed.contains(&"mood.injection_gates_enabled"));
        assert!(listed.contains(&"prompt.portrait_max_chars"));
    }

    #[test]
    fn integers_are_canonical_and_text_is_rejected() {
        let normalized = normalize(&one("reply_pacing.max_ms", json!(8000.0))).expect("整数");
        assert_eq!(normalized["reply_pacing.max_ms"], json!(8000));
        let error = normalize(&one("reply_pacing.max_ms", json!("8000"))).expect_err("文本");
        assert!(error.contains("不能写入文本"), "{error}");
        let error = normalize(&one("mood.injection_gates_enabled", json!(1))).expect_err("布尔");
        assert!(error.contains("布尔"), "{error}");
    }

    #[test]
    fn one_rejected_key_drops_the_whole_proposal() {
        let mut changes = BTreeMap::new();
        changes.insert("reply_pacing.max_ms".to_string(), json!(8000));
        changes.insert("prompt.persona".to_string(), json!("换一个人"));
        let error = normalize(&changes).expect_err("混进提示词必须整份拒绝");
        assert!(error.contains("prompt.persona"), "{error}");
    }
}
