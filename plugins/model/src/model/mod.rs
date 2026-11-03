// 用量归属与 trace 已搬到 `host::llm::trace`；这里保留原名给 legacy 调用点。
// 供应商健康计数已搬到 `host::llm::health`；这里保留原名给 legacy 调用点。
pub(crate) use crate::host::llm::health as provider_health;
#[cfg(test)]
pub(crate) mod llm_mock;
pub(crate) mod send_guard;
pub(crate) mod utils;
