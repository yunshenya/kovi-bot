//! `working_memory` 的旧路径转口。
//!
//! v2 把认知状态层收成一个模块（[`crate::state`]）：情绪、关系、注意、负载、按会话的工作状态、
//! 按任务的工作记忆、她的钟与唯一的状态写入口。代码已经搬到 [`crate::state::working_memory`]；
//! 这个模块只保留旧路径 `crate::working_memory::*` 可用。收尾（P9）时再决定是否把调用点改成新路径。
//!
//! 注意：这里的名字与 [`crate::state::working_memory`] 是**同一批**条目，不是副本。

pub use crate::state::working_memory::*;
