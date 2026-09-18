//! `delivery` 的旧路径转口。
//!
//! v2 把作为与投递收成一个模块（[`crate::act`]）；代码已经搬到 [`crate::act::delivery`]，
//! 这个模块只保留旧路径 `crate::delivery::*` 可用。
//!
//! 注意：这里的名字与 [`crate::act::delivery`] 是**同一批**条目，不是副本。

pub use crate::act::delivery::*;
