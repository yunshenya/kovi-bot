//! Short structured judgments that used to be keyword tables.
//!
//! Timeouts and parse failures return [`Default`] (neutral). They never fall
//! back to a phrase list.

use super::semantic::{crosses_reply_or_tool_protocol, internal_judgement_json};
use super::utils::{BotMemory, Roles, params_model_without_reply_guidance};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::time::Duration;

const SHORT_JUDGMENT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_JUDGMENT_TOKENS: u32 = 80;

async fn classify_json<T: Default + DeserializeOwned>(
    purpose: &'static str,
    system: &str,
    user: &str,
) -> T {
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: system.to_string(),
        },
        BotMemory {
            role: Roles::User,
            content: user.to_string(),
        },
    ];
    let result = kovi::tokio::time::timeout(
        SHORT_JUDGMENT_TIMEOUT,
        super::llm_trace::with_purpose(
            purpose,
            params_model_without_reply_guidance(
                &mut messages,
                Some(MAX_JUDGMENT_TOKENS),
                &[],
                None,
                None,
            ),
        ),
    )
    .await;
    let Ok(response) = result else {
        return T::default();
    };
    if crosses_reply_or_tool_protocol(&response.content) {
        return T::default();
    }
    let Some(json) = internal_judgement_json(&response.content) else {
        return T::default();
    };
    serde_json::from_str(json).unwrap_or_default()
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub(crate) struct CallUtteranceJudgment {
    pub(crate) hangup: bool,
    pub(crate) monologue: bool,
}

pub(crate) async fn classify_call_utterance(utterance: &str) -> CallUtteranceJudgment {
    let text = utterance.trim();
    if text.is_empty() {
        return CallUtteranceJudgment::default();
    }
    classify_json(
        "call_utterance",
        "你只判断通话里对方这句话的意图，输出一个 JSON 对象，不要解释。\
拿不准就全部 false。\n\
{\"hangup\":false,\"monologue\":false}\n\
hangup：对方现在要结束这通电话。转述、假设、\"挂念\"这类不是。\n\
monologue：对方要你一直说、不要停。平常的\"讲呀\"不算。",
        &format!("对方说：{text}"),
    )
    .await
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
struct OutboundMetaJudgment {
    meta_narration: bool,
    turn_abstention: bool,
}

/// 出站正文是不是在念内部判断（元叙述 / 宣布本轮不说话）。
///
/// 超时中性 = 当普通回复发（不回退词表）。协议标记仍由 leak_scan 结构扫描拦截。
pub(crate) async fn outbound_is_meta_or_abstention(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let judged: OutboundMetaJudgment = classify_json(
        "outbound_meta",
        "你只判断芸汐即将发出的正文是不是内部决策漏出来了，输出 JSON，不要解释。\
拿不准就全部 false。\n\
{\"meta_narration\":false,\"turn_abstention\":false}\n\
meta_narration：在评论这一轮该不该接、有没有点名、要不要插话。正常聊天是 false。\n\
turn_abstention：整句只是在宣布保持沉默/留空/不接话，没有对任何人说话。",
        &format!("待发正文：{text}"),
    )
    .await;
    judged.meta_narration || judged.turn_abstention
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
struct PolicyJudgment {
    person_specific: bool,
    sensitive_attribute: bool,
}

/// 全局立场/主动提问是否涉及具体人或敏感属性。
///
/// 号码/证件形态走结构检查（连续 11 位数字，或 17 位数字 + X），不经模型。
/// 含义（政治、指向具体人）走分类器：模型拿不准按提示词偏拒绝；超时/解析失败
/// 中性放行，**不**回退词表。
pub(crate) async fn policy_rejects_global_state(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return Some("内容为空".to_string());
    }
    if yunxi_core::contains_structural_account_id(value) {
        return Some("含账号/号码形态".to_string());
    }
    let judged: PolicyJudgment = classify_json(
        "global_state_policy",
        "你只判断这段话能不能沉淀成芸汐对世界的看法（不是对某个具体人）。输出 JSON。\
拿不准就 true（偏拒绝）。\n\
{\"person_specific\":false,\"sensitive_attribute\":false}\n\
person_specific：在说某个具体的人（你/他/用户某某）。\n\
sensitive_attribute：政治、宗教、性取向、疾病诊断等敏感属性。",
        value,
    )
    .await;
    if judged.person_specific {
        return Some("指向具体人".to_string());
    }
    if judged.sensitive_attribute {
        return Some("含敏感属性".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_call_utterance_is_neutral() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let judged = classify_call_utterance("").await;
            assert!(!judged.hangup);
            assert!(!judged.monologue);
        });
    }

    #[test]
    fn call_utterance_reads_the_gateway_not_keywords() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let hangup = crate::model::llm_mock::with_mock_model(
                "call-hangup",
                |_| r#"{"hangup":true,"monologue":false}"#.to_string(),
                async { classify_call_utterance("随便说点不含挂断词的话").await },
            )
            .await;
            assert!(hangup.hangup);
            assert!(!hangup.monologue);

            let off = crate::model::llm_mock::with_mock_model(
                "call-hangup-off",
                |_| r#"{"hangup":false,"monologue":false}"#.to_string(),
                async { classify_call_utterance("先挂了吧不聊了").await },
            )
            .await;
            assert!(!off.hangup);
        });
    }

    #[test]
    fn outbound_meta_timeout_or_prose_is_neutral() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let judged = crate::model::llm_mock::with_mock_model(
                "outbound-prose",
                |_| "不是 JSON".to_string(),
                async { outbound_is_meta_or_abstention("留空。").await },
            )
            .await;
            assert!(!judged, "parse failure must not fall back to keywords");
        });
    }

    #[test]
    fn outbound_meta_reads_the_gateway_not_keywords() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let flagged = crate::model::llm_mock::with_mock_model(
                "outbound-meta-on",
                |_| r#"{"meta_narration":false,"turn_abstention":true}"#.to_string(),
                async { outbound_is_meta_or_abstention("随便一句不含弃权词").await },
            )
            .await;
            assert!(flagged);

            let off = crate::model::llm_mock::with_mock_model(
                "outbound-meta-off",
                |_| r#"{"meta_narration":false,"turn_abstention":false}"#.to_string(),
                async { outbound_is_meta_or_abstention("留空。").await },
            )
            .await;
            assert!(!off);
        });
    }

    #[test]
    fn structural_account_id_rejects_without_a_model() {
        let executor = kovi::tokio::runtime::Runtime::new().expect("test runtime");
        executor.block_on(async {
            let reason = policy_rejects_global_state("手机 13812345678").await;
            assert_eq!(reason.as_deref(), Some("含账号/号码形态"));
        });
    }
}
