//! `open_loop` 的旧路径转口。
//!
//! v2 把目标与未结之事归进动机与目标层（[`crate::motivation`]），代码已经搬到
//! [`crate::motivation::open_loop`]。这个模块只保留旧路径 `crate::open_loop::*` 可用；
//! 收尾（P9）时再决定是否把调用点改成新路径并删掉这个转口。
//!
//! 注意：这里的名字与 [`crate::motivation::open_loop`] 是**同一批**条目，不是副本。

pub use crate::motivation::open_loop::*;
