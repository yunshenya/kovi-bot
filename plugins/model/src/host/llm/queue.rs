// SPDX-License-Identifier: GPL-3.0-only
//! 模型请求的并发闸门与排队深度。
//!
//! 只做计数与等待：并发上限、队列深度、给"旁路调用"用的余量判断。搬出
//! `model::utils` 是因为编排层（`gateway`）要用它，而它本身不碰任何回合状态。

use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use kovi::tokio::sync::Semaphore;

/// 复用连接池，并限制并发模型请求，避免高峰时把上游 API 和本机连接耗尽。
/// 流式响应"卡住"的判据：多少秒没有读到任何新数据就断掉重试。
///
/// 为什么需要：线上 2026-09-15 19:27 与 19:28 两次 `status=200 terminal=parse_error`
/// （`error decoding response body`）是上游接了请求、回了响应头，然后**一个字节都不再发**。
/// 当时只有"整个请求 60 秒"这一道闸（`server.request_timeout_secs`），于是白等满 60 秒才
/// 重试——而重试只花 1.0 秒就成功了。空闲判据把这段白等从 60 秒压到 20 秒。
///
/// 为什么是 20 秒：当天**成功**的调用里最长 11.9 秒（还是重试那一趟），只有两次超过 5 秒；
/// SSE 生成期间每个 delta 都是一次读取，正常不会出现 20 秒的静默。它同时管住首字节
/// （第一次 `chunk()` 就是同一个等待），所以不必再单设 TTFB 预算。
const MODEL_CONCURRENCY_LIMIT: usize = 4;
pub(crate) static MODEL_REQUEST_LIMIT: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MODEL_CONCURRENCY_LIMIT));
pub(crate) static MODEL_QUEUE_DEPTH: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn model_load_percent() -> u8 {
    let active = MODEL_CONCURRENCY_LIMIT.saturating_sub(MODEL_REQUEST_LIMIT.available_permits());
    let active_load = active.saturating_mul(100) / MODEL_CONCURRENCY_LIMIT;
    let queue_limit = crate::config::get().traffic().max_model_queue().max(1);
    let queue_load = MODEL_QUEUE_DEPTH
        .load(Ordering::Acquire)
        .saturating_mul(100)
        / queue_limit;
    active_load.max(queue_load).min(100) as u8
}

/// 没人排队、且占掉一个并发名额之后仍留着 `reserve` 个空名额。
/// 给"绝不能挤到真回复"的旁路调用用。
pub(crate) fn model_has_spare_capacity(reserve: usize) -> bool {
    MODEL_QUEUE_DEPTH.load(Ordering::Acquire) == 0
        && MODEL_REQUEST_LIMIT.available_permits() > reserve
}

pub(crate) struct ModelQueueGuard;

impl Drop for ModelQueueGuard {
    fn drop(&mut self) {
        MODEL_QUEUE_DEPTH.fetch_sub(1, Ordering::AcqRel);
    }
}
