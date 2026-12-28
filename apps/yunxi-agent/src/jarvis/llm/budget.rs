// SPDX-License-Identifier: GPL-3.0-only
//! 工具权限约束可执行的动作，生成预算约束本次 HTTP，两者独立决定。
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Budget {
    pub thinking: Option<bool>,
    pub max_tokens: u32,
}

impl Budget {
    pub(super) fn for_turn(
        ctx: &ReplyContext<'_>,
        model: &str,
        url: &str,
        vision: bool,
        followup: bool,
    ) -> Self {
        let tools = ctx.tool_tier.allows_any() && !vision;
        let deepseek = model.to_ascii_lowercase().contains("deepseek")
            || reqwest::Url::parse(url).ok().is_some_and(|u| {
                u.host_str()
                    .is_some_and(|host| host == "deepseek.com" || host.ends_with(".deepseek.com"))
            });
        let thinking = deepseek.then(|| {
            !vision
                && (followup
                    || matches!(ctx.reason, TriggerReason::GoalDue(_))
                    || needs_reasoning(ctx.user_or_event_text))
        });
        let floor = match thinking {
            Some(true) => 2048,
            _ if tools => 768,
            Some(false) => 240,
            None => 512,
        };
        Self {
            thinking,
            max_tokens: ctx.prosody.max_tokens.clamp(floor, 2048),
        }
    }

    pub(super) fn retry(self, failure: &str, followup: bool) -> Self {
        // 普通请求遇到不兼容的开关时只移除一次。混合工具续轮可退回直接总结回执。
        let thinking = match (self.thinking, failure) {
            (Some(true), "http_400") if followup => Some(false),
            (_, "http_400") => None,
            (Some(_), "truncated" | "empty" | "invalid_tools") => Some(false),
            (previous, _) => previous,
        };
        Self {
            thinking,
            max_tokens: self.max_tokens.max(1024),
        }
    }

    pub(super) fn apply(self, body: &mut Value) {
        body["max_tokens"] = json!(self.max_tokens);
        if let Some(enabled) = self.thinking {
            let mode = if enabled { "enabled" } else { "disabled" };
            body["thinking"] = json!({"type":mode});
        } else if let Some(obj) = body.as_object_mut() {
            obj.remove("thinking");
        }
    }
}

// 仅看本轮输入。旧聊天、系统背景长度及拥有哪种工具都不能让一句寒暄开启长推理。
fn needs_reasoning(text: &str) -> bool {
    let t = text.trim();
    let multiple_questions = t
        .split_inclusive(['?', '？'])
        .filter(|part| part.ends_with(['?', '？']) && part.chars().any(char::is_alphanumeric))
        .nth(1)
        .is_some();
    let analytical = "分析 对比 比较一下 优缺点 权衡 推理 论证 计算 证明 推导 分步 步骤 排查 原因 \
        解释为什么 设计方案 复杂度 先算"
        .split_ascii_whitespace()
        .any(|term| t.contains(term));
    let calculation = t.chars().any(char::is_numeric)
        && (t.contains(['+', '×', '÷', '=', '*', '^']) || t.contains("等于多少"));
    t.chars().nth(96).is_some()
        || multiple_questions
        || analytical
        || calculation
        || t.contains("```")
        || t.split_once('先')
            .is_some_and(|(_, rest)| rest.contains('再') && rest.contains(['，', ',', '；', ';']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_tracks_the_request_not_question_punctuation_or_a_bus_number() {
        for text in [
            "这个图",
            "你比较喜欢哪一种？请用一句话回答",
            "今天坐308路？",
            "在吗？？",
            "我先出门啦，明天见",
            "今天是2026-12-28。",
        ] {
            assert!(!needs_reasoning(text), "{text}");
        }
        for text in [
            "你怎么选？会怎么改？",
            "算一下 17×9",
            "分析一下原因",
            "先查库存，再给我一份清单",
            "请检查 ```rust\nlet n = 1;\n```",
            &"甲".repeat(97),
        ] {
            assert!(needs_reasoning(text), "{text}");
        }
    }

    #[test]
    fn native_calls_require_a_complete_bounded_batch_of_objects() {
        let net = yunxi_runtime::continuous::NeuralProsodyNet::init_seeded(17);
        let control = net.compute_control(&[0.0; 10]);
        let sid = SpaceId("fixture".into());
        let parse = |calls: Vec<Value>| {
            parse_native_openai_message(&json!({"tool_calls":calls}), &sid, true, &control)
        };
        let good = json!({"type":"function","function":{"name":"read_notes","arguments":{}}});
        assert!(matches!(
            parse(vec![good.clone()]),
            Some(LlmTurnOutcome::CallTools { .. })
        ));
        for bad in [
            json!({"function":{"name":"read_notes","arguments":"[1]"}}),
            json!({"function":{"name":"read_notes","arguments":"null"}}),
            json!({"function":{"name":"read_notes"}}),
            json!({"function":{"arguments":"{}"}}),
            json!({"function":{"name":" ", "arguments":"{}"}}),
            json!({"type":"other","function":{"name":"read_notes","arguments":"{}"}}),
        ] {
            assert!(parse(vec![good.clone(), bad]).is_none());
        }
        assert!(parse(vec![good; 4]).is_none());
    }
}
