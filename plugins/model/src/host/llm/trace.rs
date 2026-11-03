//! 模型调用的用途标签。
//!
//! 每条模型调用属于哪条管线，用 task-local 传播，调用方不必层层透传参数；
//! 网关日志把它带在 `purpose=` 上，`journalctl | grep purpose=...` 就能回答
//! "这条管线到底跑没跑"。

kovi::tokio::task_local! {
    /// 当前异步任务正在做的那件事的名字，供模型调用打标签。
    static LLM_PURPOSE: &'static str;
}

/// 没打标签的调用。日志里单列，提醒补 [`with_purpose`]。
pub(crate) const UNLABELED: &str = "unlabeled";

/// 给一段异步流程打上用途标签；期间发生的模型调用都归到这个名字下。
pub(crate) async fn with_purpose<F, T>(purpose: &'static str, future: F) -> T
where
    F: std::future::Future<Output = T>,
{
    LLM_PURPOSE.scope(purpose, future).await
}

/// 当前用途标签；没设过就记成 [`UNLABELED`]——它本身就是"这里漏了打标签"的信号。
pub(crate) fn current_purpose() -> &'static str {
    LLM_PURPOSE
        .try_with(|purpose| *purpose)
        .unwrap_or(UNLABELED)
}
