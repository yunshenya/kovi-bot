//! `channel` 的旧路径转口。
//!
//! v2 把适配器那一侧收成一个模块（[`crate::adapter`]）：宿主接缝（一个平台要实现的那个 trait）、其余两类同住。
//! 代码已经搬到 [`crate::adapter::channel`]；这个模块只保留旧路径 `crate::channel::*` 可用。
//!
//! 注意：这里的名字与 [`crate::adapter::channel`] 是**同一批**条目，不是副本。

pub use crate::adapter::channel::*;
