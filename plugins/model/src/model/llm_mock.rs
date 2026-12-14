//! Surf 端到端测试共用的进程级模型替身。纯文本响应使用空的工具调用列表。

use serde_json::Value;
use std::sync::{LazyLock, Mutex};

/// 替身返回的一次完整载荷：正文 + provider 出的原生工具调用。
pub(crate) struct MockPayload {
    pub(crate) content: String,
    pub(crate) tool_calls: Vec<crate::host::llm::wire::NativeToolCall>,
}

type PayloadResponder = Box<dyn Fn(&Value) -> MockPayload + Send + Sync + 'static>;

static PAYLOAD_RESPONDER: LazyLock<Mutex<Option<PayloadResponder>>> =
    LazyLock::new(|| Mutex::new(None));

/// 使用替身的测试互斥，避免覆盖另一个测试的响应。
static SERIAL: LazyLock<kovi::tokio::sync::Mutex<()>> =
    LazyLock::new(|| kovi::tokio::sync::Mutex::new(()));

/// 在 `body` 运行期间使用指定的模型响应。
pub(crate) async fn with_mock_payload_model<F, T>(
    label: &str,
    responder: impl Fn(&Value) -> MockPayload + Send + Sync + 'static,
    body: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    let _serial = SERIAL.lock().await;
    {
        let mut slot = PAYLOAD_RESPONDER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            slot.is_none(),
            "上一个模型替身没拆干净（{label}）——替身必须成对装卸"
        );
        *slot = Some(Box::new(responder));
    }
    let result = body.await;
    {
        let mut slot = PAYLOAD_RESPONDER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = None;
    }
    result
}

/// 当前是否装了替身。用于"替身在场时不必要求 API 密钥"——请求根本不出网。
pub(crate) fn is_installed() -> bool {
    PAYLOAD_RESPONDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_some()
}

/// 取一次"带工具调用"的替身载荷；没装就返回 `None`。
pub(crate) fn take_payload_response(request_body: &Value) -> Option<MockPayload> {
    let slot = PAYLOAD_RESPONDER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    slot.as_ref().map(|responder| responder(request_body))
}
