//! `event` 的旧路径转口。
//!
//! v2 把知觉与注意收成一个模块（[`crate::perception`]），代码已经搬到
//! [`crate::perception::event`]；这个模块只保留旧路径 `crate::attention::*` 可用。
//!
//! 注意：这里的名字与 [`crate::perception::attention`] 是**同一批**条目，不是副本。

pub use crate::perception::attention::*;
