//! `ports` 的旧路径转口。
//!
//! v2 把适配器那一侧收成一个模块（[`crate::adapter`]）：持久化接口（Core 需要外部提供什么）、其余两类同住。
//! 代码已经搬到 [`crate::adapter::ports`]；这个模块只保留旧路径 `crate::ports::*` 可用。
//!
//! 注意：这里的名字与 [`crate::adapter::ports`] 是**同一批**条目，不是副本。

pub use crate::adapter::ports::*;
