// SPDX-License-Identifier: GPL-3.0-only
//! 深记忆蒸馏：把一段聊天窗口交给模型，走原生工具调用取回事实与表达卡。
//!
//! 这一层只负责“调模型 + 解包”；校验、去重、写库都在 `surf::deep_memory`
//! 与 `surf::pg::memory_deep`。模型不返回合法工具调用就放弃这一轮，不做文本
//! 猜测——半解析出来的事实比没有事实更糟。

use kovi::serde_json::json;
use surf::agent::ProviderUsage;
use surf::deep_memory::{
    DistillOutput, DistillWindow, ValidatedDistill, distill_system_prompt, distill_user_prompt,
    submit_tool_spec, validate,
};
use tracing::{debug, warn};

use crate::host::llm::{complete_chat_strict, is_model_error_response, with_purpose};

const DISTILL_PURPOSE: &str = "surf_memory_distill";
const DISTILL_MAX_TOKENS: u32 = 2048;

/// 一次蒸馏的产物：校验后的事实 + 这次调用自报的用量。
pub(crate) struct DistillExtract {
    pub(crate) validated: ValidatedDistill,
    pub(crate) usage: Option<ProviderUsage>,
    pub(crate) model: String,
}

/// 跑一次蒸馏。返回 `None` 表示模型没有给出可用的工具调用。
pub(crate) async fn extract(window: &DistillWindow) -> Option<DistillExtract> {
    let tool = submit_tool_spec();
    let mut messages = vec![
        json!({"role": "system", "content": distill_system_prompt()}),
        json!({"role": "user", "content": distill_user_prompt(window)}),
    ];
    for attempt in 0..2 {
        let payload = with_purpose(
            DISTILL_PURPOSE,
            complete_chat_strict(
                messages.clone(),
                std::slice::from_ref(&tool),
                Some(DISTILL_MAX_TOKENS),
            ),
        )
        .await;
        if let Some(call) = payload
            .tool_calls
            .iter()
            .find(|call| call.name == "submit_memory" || call.name.ends_with("submit_memory"))
        {
            // 直接按业务结构解析原文。即使上游提供了修补后的对象，也不能推进检查点。
            match serde_json::from_str::<DistillOutput>(&call.raw_arguments) {
                Ok(output) => {
                    let validated = validate(&output, window);
                    if !validated.rejected.is_empty() {
                        warn!(
                            "surf 深记忆蒸馏丢弃 {} 条无效条目（会话 {}）",
                            validated.rejected.len(),
                            window.scope_key
                        );
                    }
                    let usage = payload.usage.map(|usage| ProviderUsage {
                        prompt_tokens: usage.prompt_tokens as f64,
                        completion_tokens: usage.completion_tokens as f64,
                        cached_tokens: usage.cached_tokens.unwrap_or(0) as f64,
                    });
                    return Some(DistillExtract {
                        validated,
                        usage,
                        model: crate::config::get()
                            .server_config()
                            .model_name()
                            .to_string(),
                    });
                }
                Err(error) => {
                    warn!(
                        "surf 深记忆工具参数不是预期结构（第 {} 次）: {error}",
                        attempt + 1
                    );
                }
            }
        } else if is_model_error_response(&payload.content) {
            // 这次调用**本身**失败了（供应商终态拒绝如 402/401/403，或被熔断挡下），
            // 与「模型回话了但没按约定调工具」是两件事：
            //   - 后者是模型行为问题，值得提醒一次再看；
            //   - 前者重试同一个终态错误也不会变，而且上游（host::llm::health）已经
            //     按故障段报过一次了，这里再报就是把那条结论淹掉。
            // 混在一起记会让 402 余额耗尽看起来像「模型不听话」：2026-11-26 那次
            // 就是这样被记了一千六百多条假警告，排查方向直接跑偏。
            debug!(
                "surf 深记忆蒸馏未发起：模型调用失败（第 {} 次），本轮放弃",
                attempt + 1
            );
            return None;
        } else if !payload.content.trim().is_empty() {
            warn!(
                "surf 深记忆第 {} 次没有调用 submit_memory，改走提醒重试",
                attempt + 1
            );
        }
        messages.push(json!({
            "role": "user",
            "content": "必须调用 submit_memory 工具提交结果；没有新增时 facts 与 styles 传空数组。不要输出自然语言。"
        }));
    }
    warn!(
        "surf 深记忆连续两次没有可用工具调用，跳过本轮（会话 {}）",
        window.scope_key
    );
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use surf::deep_memory::WindowMessage;

    use super::{DistillWindow, extract};
    use crate::host::llm::wire::MODEL_FAILURE_RESPONSE_PREFIX;
    use crate::model::llm_mock::{MockPayload, with_mock_payload_model};

    struct Restore(crate::config::ModelConfig);

    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = crate::config::install(self.0.clone());
        }
    }

    fn window() -> DistillWindow {
        DistillWindow {
            scope_key: "group:1".to_owned(),
            messages: (0..3)
                .map(|index| WindowMessage {
                    seq: i64::from(index) + 1,
                    message_id: format!("m{index}"),
                    sender: "甲".to_owned(),
                    user_id: "10001".to_owned(),
                    text: "随便聊一句".to_owned(),
                    is_self: false,
                    at: 1_700_000_000_000.0 + f64::from(index),
                })
                .collect(),
            existing: Vec::new(),
        }
    }

    fn install_test_config() {
        let source = "[server_config]\nmodel_name = \"deepseek-flash\"\nrequires_auth = false\nenabled = true\nwire_api = \"chat_completions\"\n";
        let config = crate::config::validate_candidate(source).expect("候选配置应合法");
        crate::config::install(config).expect("应安装测试配置");
    }

    #[test]
    fn incomplete_memory_submissions_never_produce_a_checkpoint() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        let runtime = kovi::tokio::runtime::Runtime::new().unwrap();
        install_test_config();
        for (raw, valid) in [
            ("{}", false),
            (r#"{"styles":[],"summary":""}"#, false),
            (r#"{"facts":[],"summary":""}"#, false),
            (r#"{"facts":[],"styles":[]}"#, false),
            (r#"{"facts":[],"styles":[],"summary":"""#, false),
            (r#"{"facts":[],"styles":[],"summary":""}"#, true),
        ] {
            let result = runtime.block_on(with_mock_payload_model(
                "memory submission",
                move |_| MockPayload {
                    content: String::new(),
                    tool_calls: vec![crate::host::llm::wire::NativeToolCall {
                        name: "submit_memory".into(),
                        id: "submit".into(),
                        // 模拟传输层补全过的对象，原文仍然可能不完整。
                        arguments: serde_json::from_str(raw)
                            .unwrap_or_else(|_| serde_json::from_str(&format!("{raw}}}")).unwrap()),
                        raw_arguments: raw.into(),
                    }],
                },
                async { extract(&window()).await },
            ));
            assert_eq!(result.is_some(), valid, "{raw}");
        }
    }

    /// 终态失败（402 余额不足 / 熔断挡下）时只调一次模型，绝不把同一个终态错误再试一遍。
    ///
    /// 变异验证：把 `is_model_error_response` 那个分支拿掉，终态信封的正文非空，旧写法
    /// 会把它当成"模型没调工具"再提醒一次 —— 模型因此被调两次，这条就红。
    /// 402 期间每条蒸馏请求都这样白跑一遍，正是生产日志里一千六百多条假警告的来源。
    #[test]
    fn terminal_failure_is_not_retried_as_a_missing_tool_call() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let outcome = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async move {
                install_test_config();
                with_mock_payload_model(
                    "deep memory terminal failure",
                    move |_| {
                        counter.fetch_add(1, Ordering::SeqCst);
                        MockPayload {
                            content: format!(
                                "{MODEL_FAILURE_RESPONSE_PREFIX}模型请求返回 HTTP 402 Payment Required: insufficient_balance_error"
                            ),
                            tool_calls: Vec::new(),
                        }
                    },
                    async { extract(&window()).await },
                )
                .await
            });
        assert!(outcome.is_none(), "调用失败的一轮应当放弃，不产出蒸馏结果");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "终态失败不该再重试第二次：同一个 402 重试一次也还是 402"
        );
    }

    /// 对照组：模型正常回话、只是没按约定调工具时，仍要提醒一次再看（原有行为不能丢）。
    #[test]
    fn plain_text_reply_still_gets_one_reminder() {
        let _lock = crate::config::config_test_lock();
        let _restore = Restore(crate::config::get());
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let outcome = kovi::tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(async move {
                install_test_config();
                with_mock_payload_model(
                    "deep memory plain text",
                    move |_| {
                        counter.fetch_add(1, Ordering::SeqCst);
                        MockPayload {
                            content: "我先看看这些消息，暂时没有值得记的。".to_owned(),
                            tool_calls: Vec::new(),
                        }
                    },
                    async { extract(&window()).await },
                )
                .await
            });
        assert!(outcome.is_none(), "两次都没调工具应当放弃这一轮");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "模型没遵守工具约定时才值得再提醒一次"
        );
    }
}
