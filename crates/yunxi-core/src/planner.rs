//! 规划器的旧路径转口。
//!
//! v2 把规划并进执行层（`executive → decision / plan / arbiter`），代码已经搬到
//! [`crate::executive::plan`]。这个模块只保留旧路径 `crate::planner::*` 与
//! `yunxi_core::planner::*` 可用——宿主 `plugins/model` 与仓内多处还在用它们。
//! 收尾（P9）时再决定是否把这些调用点改成新路径并删掉这个转口。
//!
//! 注意：这里的名字与 [`crate::executive::plan`] 是**同一批**条目，不是副本。

pub use crate::executive::plan::*;
